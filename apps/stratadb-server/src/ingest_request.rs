//! What the ingest endpoints share between authentication and the commit
//! (ADR-0073): reading a request within the memory the ingest region grants,
//! and the answers to one that is refused.
//!
//! On these endpoints the status alone tells whether to send the same request
//! again: 408, 429 and 503 mean yes, and come with `Retry-After` and (in the
//! JSON error object) `"retryable": true`; anything else means no. Many clients,
//! the OpenTelemetry exporters among them, look at nothing but the status. So a
//! request that is over a limit by itself is answered 413 here, not 429 as a
//! query is. The table is in docs/api/ingestion.md; a test compares them.

use std::io::Read;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::{json, Value as J};
use stratadb_common::{time, Error, ErrorKind, Result, TenantId};
use stratadb_schema::{json as events_json, otlp, otlp_proto, Event};
use stratadb_storage::{Engine, IdempotencyKey, IngestBudget, Shortage};

use crate::ServerConfig;

/// Between two looks at a full region.
const PAUSE: Duration = Duration::from_millis(20);

/// Run `read`, which reserves what it allocates and keeps none of it when it
/// fails. While the region is full, it runs again as soon as there is room, for
/// as long as a write would stall; then its error is returned.
pub(crate) async fn within_ingest_memory<T>(
    engine: &Engine,
    mut read: impl FnMut(&mut IngestBudget) -> Result<T>,
) -> Result<(T, IngestBudget)> {
    let started = Instant::now();
    let mut last: Option<Shortage> = None;
    loop {
        let (short, e) = {
            let mut mem = engine.ingest_budget();
            match (read(&mut mem), mem.shortage()) {
                (Err(e), Some(s)) => (s.after(last.as_ref()), e),
                (r, _) => return r.map(|t| (t, mem)),
            }
        };
        loop {
            if started.elapsed() >= short.timeout() {
                short.give_up();
                return Err(e);
            }
            tokio::time::sleep(PAUSE).await;
            if short.is_over() {
                break;
            }
        }
        last = Some(short);
    }
}

/// What an ingest request holds, once it is read.
#[derive(Default)]
pub(crate) struct Mapped {
    pub events: Vec<Event>,
    pub rejected: usize,
    /// Rejected records for the response ([`read_json`]).
    pub errors: Vec<J>,
    /// Why the first record was rejected ([`read_otlp`]).
    pub first_error: Option<String>,
    pub idem: Option<IdempotencyKey>,
    /// When the body was decoded; mapping began then.
    pub decoded: Option<Instant>,
}

/// Read an NDJSON or JSON request into `out`. After an error only `decoded` is
/// left in there: the request may wait for memory then, and must not hold any
/// that is no longer reserved.
pub(crate) fn read_json(
    headers: &HeaderMap,
    body: &Bytes,
    tenant: &TenantId,
    cfg: &ServerConfig,
    mem: &mut IngestBudget,
    out: &mut Mapped,
) -> Result<()> {
    let r = map_json(headers, body, tenant, cfg, mem, out);
    if r.is_err() {
        *out = Mapped {
            decoded: out.decoded,
            ..Mapped::default()
        };
    }
    r
}

fn map_json(
    headers: &HeaderMap,
    body: &Bytes,
    tenant: &TenantId,
    cfg: &ServerConfig,
    mem: &mut IngestBudget,
    out: &mut Mapped,
) -> Result<()> {
    /// Rejected records described in the response (all are counted).
    const MAX_REPORTED_ERRORS: usize = 100;
    *out = Mapped::default();
    let raw = decode_body(headers, body, cfg.max_decompressed_bytes, mem)?;
    let text =
        std::str::from_utf8(&raw).map_err(|_| Error::invalid_input("request body is not UTF-8"))?;
    out.idem = crate::idempotency_key(headers, &raw)?;
    out.decoded = Some(Instant::now());
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let now = time::now_unix_nanos();
    let lim = &cfg.limits;
    let mut add = |r: Result<Event>| match r {
        Ok(ev) => {
            out.events.push(ev);
            Ok(())
        }
        // No record's error: the request did not get the memory.
        Err(e) if e.kind() == ErrorKind::ResourceExhausted => Err(e),
        Err(e) => {
            if out.errors.len() < MAX_REPORTED_ERRORS {
                let index = out.events.len() + out.rejected;
                out.errors.push(
                    json!({"index": index, "error": e.kind().as_str(), "message": e.to_string()}),
                );
            }
            out.rejected += 1;
            Ok(())
        }
    };
    if is_json {
        events_json::events_from_document_within(text, tenant, now, lim, mem)?
            .try_for_each(&mut add)?;
    } else {
        events_json::events_from_ndjson_within(text, tenant, now, lim, mem)
            .try_for_each(&mut add)?;
    }
    drop(raw);
    mem.hold_body(0)
}

/// [`read_json`] for an OTLP export request.
pub(crate) fn read_otlp(
    headers: &HeaderMap,
    body: &Bytes,
    proto: bool,
    tenant: &TenantId,
    cfg: &ServerConfig,
    mem: &mut IngestBudget,
    out: &mut Mapped,
) -> Result<()> {
    *out = Mapped::default();
    let raw = decode_body(headers, body, cfg.max_decompressed_bytes, mem)?;
    out.idem = crate::idempotency_key(headers, &raw)?;
    out.decoded = Some(Instant::now());
    let map = if proto {
        otlp_proto::events_from_protobuf_within
    } else {
        otlp::events_from_json_within
    };
    let batch = map(&raw, tenant, time::now_unix_nanos(), &cfg.limits, mem)?;
    drop(raw);
    mem.hold_body(0)?;
    out.events.reserve_exact(batch.records.len());
    for r in batch.records {
        match r {
            Ok(e) => out.events.push(e),
            Err(e) => {
                out.rejected += 1;
                out.first_error.get_or_insert_with(|| e.to_string());
            }
        }
    }
    Ok(())
}

/// The request body without its `Content-Encoding` (identity or gzip): at most
/// `max` bytes (decompression bombs), reserved in `mem` before they are
/// allocated.
fn decode_body(
    headers: &HeaderMap,
    body: &Bytes,
    max: usize,
    mem: &mut IngestBudget,
) -> Result<Bytes> {
    let enc = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("identity")
        .trim()
        .to_ascii_lowercase();
    mem.hold_body(body.len())?;
    match enc.as_str() {
        "identity" | "" => Ok(body.clone()),
        "gzip" => {
            let out = read_all(flate2::read::GzDecoder::new(&body[..]), max, |n| {
                mem.hold_body(body.len() + n)
            })?;
            Ok(out.into())
        }
        other => Err(Error::unsupported(format!(
            "Content-Encoding {other:?} is not supported (use gzip)"
        ))),
    }
}

/// Everything `r` has, at most `max` bytes. `hold` is asked for the size of the
/// buffer before it grows.
fn read_all(
    mut r: impl Read,
    max: usize,
    mut hold: impl FnMut(usize) -> Result<()>,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut len = 0;
    loop {
        if len == out.len() {
            // One byte more than allowed shows that there are too many.
            let size = (2 * len).clamp(64 << 10, max.saturating_add(1).max(64 << 10));
            if size <= len || len > max {
                break;
            }
            hold(size)?;
            out.reserve_exact(size - len);
            out.resize(size, 0);
        }
        match r.read(&mut out[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::invalid_input(format!("invalid gzip body: {e}"))),
        }
    }
    if len > max {
        // Not retryable: resending the same body cannot succeed.
        return Err(Error::invalid_input(format!(
            "decompressed body exceeds {max} bytes"
        )));
    }
    out.truncate(len);
    Ok(out)
}

/// Why a request was not committed.
#[derive(Debug)]
pub(crate) struct Refused {
    pub error: Error,
    /// When the same request can succeed, if that is known.
    pub retry_after: Option<Duration>,
}

impl From<Error> for Refused {
    fn from(error: Error) -> Self {
        Self {
            error,
            retry_after: None,
        }
    }
}

/// Status of a refused ingest request.
pub(crate) fn status(e: &Error) -> StatusCode {
    match e.kind() {
        // Over a limit by itself: smaller requests are the way out.
        ErrorKind::ResourceExhausted if !e.is_retryable() => StatusCode::PAYLOAD_TOO_LARGE,
        // The body came too slowly. Exporters do not repeat a 408.
        ErrorKind::Timeout => StatusCode::SERVICE_UNAVAILABLE,
        k => crate::status_of(k),
    }
}

/// Correct the status and `Retry-After` of the error response `r`.
pub(crate) fn finish(mut r: Response, e: &Error, retry_after: Option<Duration>) -> Response {
    *r.status_mut() = status(e);
    if let (true, Some(d)) = (e.is_retryable(), retry_after) {
        let secs = d.as_millis().div_ceil(1000).max(1);
        if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
            r.headers_mut().insert(header::RETRY_AFTER, v);
        }
    }
    r
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures
    use super::*;

    /// The rule of this module, for every error there can be.
    #[test]
    fn the_status_tells_whether_to_repeat() {
        let kinds = [
            ErrorKind::InvalidInput,
            ErrorKind::NotFound,
            ErrorKind::AlreadyExists,
            ErrorKind::Corruption,
            ErrorKind::Io,
            ErrorKind::ResourceExhausted,
            ErrorKind::Unavailable,
            ErrorKind::Indeterminate,
            ErrorKind::Unsupported,
            ErrorKind::PermissionDenied,
            ErrorKind::Unauthenticated,
            ErrorKind::Cancelled,
            ErrorKind::Timeout,
            ErrorKind::Internal,
        ];
        let errors = kinds.map(|k| Error::new(k, "x"));
        for e in errors.iter().chain([&Error::limit_exceeded("x")]) {
            let after = Some(Duration::from_millis(2500));
            for (after, secs) in [(None, "1"), (after, "3")] {
                let r = finish(crate::error_response(e), e, after);
                let repeated = matches!(r.status().as_u16(), 429 | 502 | 503 | 504);
                assert_eq!(repeated, e.is_retryable(), "{e}: {}", r.status());
                let header = r.headers().get(header::RETRY_AFTER);
                let header = header.map(|v| v.to_str().unwrap());
                assert_eq!(header, e.is_retryable().then_some(secs), "{e}");
            }
        }
    }

    /// A request that waits for memory holds none, neither reserved nor not:
    /// the events mapped before the refusal are gone.
    #[test]
    fn a_refused_attempt_leaves_no_events() {
        let dir = tempfile::tempdir().unwrap();
        let root = stratadb_common::memory::MemoryTracker::root("process", 0);
        let ingest = root.child("ingest", 8 << 20);
        let mut o = stratadb_storage::EngineOptions::new(dir.path());
        o.background = false;
        o.memory = Some(std::sync::Arc::clone(&ingest));
        let engine = Engine::open(o).unwrap();
        let _others =
            stratadb_common::memory::Reservation::new(&ingest, 4 << 20, Duration::ZERO).unwrap();
        let lines = Bytes::from("{\"a\":1}\n".repeat(4000));
        let array = Bytes::from(format!("[{}{{}}]", "{\"a\":1},".repeat(4000)));
        let mut json = HeaderMap::new();
        json.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let (tenant, cfg) = (TenantId::new("t").unwrap(), ServerConfig::default());
        for (headers, body) in [(HeaderMap::new(), lines), (json, array)] {
            let (mut mem, mut out) = (engine.ingest_budget(), Mapped::default());
            let e = read_json(&headers, &body, &tenant, &cfg, &mut mem, &mut out).unwrap_err();
            assert!(e.is_retryable() && mem.shortage().is_some(), "{e}");
            assert!(ingest.used() > 6 << 20, "it got some way");
            assert_eq!(out.events.capacity(), 0);
            assert!(out.decoded.is_some());
        }
    }

    #[test]
    fn the_buffer_is_held_before_it_grows() {
        let body = vec![7u8; 1_000_000];
        let mut held = Vec::new();
        let hold = |n: usize| {
            held.push(n);
            Ok(())
        };
        assert_eq!(read_all(&body[..], 1_000_000, hold).unwrap(), body);
        // Doubling, and room for the byte that would be too much.
        assert_eq!(held, [65_536, 131_072, 262_144, 524_288, 1_000_001]);
        let e = read_all(&body[..], 999_999, |_| Ok(())).unwrap_err();
        assert!(e.to_string().contains("exceeds 999999 bytes"), "{e}");
        assert_eq!(read_all(&body[..0], 0, |_| Ok(())).unwrap(), [0u8; 0]);
        assert!(read_all(&body[..1], 0, |_| Ok(())).is_err());
        // Refused: what was read is dropped, the refusal is the error.
        let refuse = |n| match n {
            131_072.. => Err(Error::limit_exceeded("no")),
            _ => Ok(()),
        };
        let e = read_all(&body[..], 1_000_000, refuse).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::ResourceExhausted);
    }
}
