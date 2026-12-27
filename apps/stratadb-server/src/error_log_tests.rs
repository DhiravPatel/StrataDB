//! What the server logs, and tells the client, for each class of error.

#![allow(clippy::unwrap_used)]

use std::sync::Mutex;

use super::*;

const SECRET: &str = "/data/tenants/acme/7.sseg";

const KINDS: [ErrorKind; 14] = [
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

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The result of `f` and the log lines (JSON, every level) it wrote.
fn logged<T>(f: impl FnOnce() -> T) -> (T, Vec<J>) {
    let out = Lines::default();
    let to = out.clone();
    let log = tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || to.clone())
        .finish();
    let r = tracing::subscriber::with_default(log, f);
    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    let lines = text.lines().map(|l| serde_json::from_str(l).unwrap());
    (r, lines.collect())
}

fn error(k: ErrorKind) -> Error {
    match k {
        ErrorKind::Corruption => Error::corruption(SECRET, "bad checksum"),
        ErrorKind::Io => Error::io(
            format!("reading {SECRET}"),
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        ),
        k => Error::new(k, SECRET),
    }
}

/// (status, content type, `Retry-After`, body)
fn sent(r: Response) -> (StatusCode, String, bool, Vec<u8>) {
    let (head, body) = r.into_parts();
    let bytes = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(axum::body::to_bytes(body, 1 << 20))
        .unwrap();
    (
        head.status,
        head.headers[header::CONTENT_TYPE].to_str().unwrap().into(),
        head.headers.contains_key(header::RETRY_AFTER),
        bytes.to_vec(),
    )
}

/// Every answer to a failed request: an error of the storage is logged once,
/// with what the client is not told; the others are the client's own and are
/// answered with their message, not logged.
#[test]
fn each_class_of_error_is_logged_once_or_not_at_all() {
    type Answer = fn(&Error) -> Response;
    let answers: [(&str, Answer); 3] = [
        ("json", error_response),
        ("otlp json", |e| otlp_error(e, false)),
        ("otlp protobuf", |e| otlp_error(e, true)),
    ];
    for k in KINDS {
        let e = error(k);
        let withheld = matches!(
            k,
            ErrorKind::Corruption | ErrorKind::Io | ErrorKind::Internal
        );
        for (name, answer) in answers {
            let (r, lines) = logged(|| answer(&e));
            let what = format!("{k} as {name}: {lines:?}");
            assert_eq!(lines.len(), usize::from(withheld), "{what}");
            if let [l] = &lines[..] {
                assert_eq!(l["level"], "ERROR", "{what}");
                assert_eq!(l["kind"], k.as_str(), "{what}");
                assert_eq!(l["detail"], e.to_string(), "{what}");
            }
            let (status, ctype, retry, body) = sent(r);
            let text = String::from_utf8_lossy(&body);
            // An exporter goes by the status alone (ADR-0073).
            let want = match name {
                "json" => status_of(k),
                _ => ingest_request::status(&e),
            };
            assert_eq!(status, want, "{what}");
            assert_eq!(retry, k.is_retryable(), "{what}");
            assert_eq!(
                !text.contains(SECRET),
                withheld || (name == "json" && k == ErrorKind::Indeterminate),
                "{what}: {text}"
            );
            if name == "otlp protobuf" {
                assert_eq!(ctype, "application/x-protobuf");
            } else {
                assert_eq!(ctype, "application/json");
                let v: J = serde_json::from_slice(&body).unwrap();
                let key = if name == "json" { "error" } else { "code" };
                assert!(!v[key].is_null() && v["message"].is_string(), "{v}");
            }
        }
    }
}

/// The error object alone (a stream that failed after rows were sent) logs
/// nothing: its caller does, once.
#[test]
fn building_an_error_object_logs_nothing() {
    for k in KINDS {
        let e = error(k);
        let (body, lines) = logged(|| error_body(&e));
        assert_eq!(body["error"], k.as_str());
        assert!(lines.is_empty(), "{k}: {lines:?}");
    }
}
