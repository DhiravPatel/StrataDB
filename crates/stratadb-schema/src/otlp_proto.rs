//! OTLP/HTTP **protobuf** support for logs, without code generation.
//!
//! `decode_export_request` parses an `ExportLogsServiceRequest` (official
//! opentelemetry-proto field numbers) into the OTLP/JSON shape consumed by
//! `otlp::map_export_request`, so both encodings share one mapping.
//! Unknown fields are skipped (forward compatibility); group wire types are
//! rejected; nesting depth and every length are bounded by the input.
//! Verified against binaries produced by `protoc --encode`
//! (tests/fixtures/otlp).

use std::rc::Rc;

use stratadb_common::{Error, Result, TenantId};

use crate::budget::{MemoryBudget, Meter, Unlimited};
use crate::otlp::{map_export_request, within, OtlpBatch};
use crate::tape::{Node, Tape};
use crate::validate::Limits;

const MAX_DEPTH: usize = 32;

fn bad(m: impl Into<String>) -> Error {
    Error::invalid_input(format!("invalid OTLP protobuf: {}", m.into()))
}

struct R<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> R<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, p: 0 }
    }
    fn done(&self) -> bool {
        self.p >= self.b.len()
    }
    fn varint(&mut self) -> Result<u64> {
        let mut v: u64 = 0;
        for i in 0..10 {
            let byte = *self.b.get(self.p).ok_or_else(|| bad("truncated varint"))?;
            self.p += 1;
            if i == 9 && byte > 1 {
                return Err(bad("varint overflow"));
            }
            v |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(bad("varint too long"))
    }
    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        let s = self
            .b
            .get(self.p..self.p + N)
            .ok_or_else(|| bad("truncated fixed field"))?;
        self.p += N;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = usize::try_from(self.varint()?).map_err(|_| bad("length overflow"))?;
        let end = self
            .p
            .checked_add(n)
            .filter(|e| *e <= self.b.len())
            .ok_or_else(|| bad("length exceeds message"))?;
        let s = &self.b[self.p..end];
        self.p = end;
        Ok(s)
    }
    fn string(&mut self) -> Result<&'a str> {
        std::str::from_utf8(self.bytes()?).map_err(|_| bad("string field is not UTF-8"))
    }
    /// Next (field number, wire type).
    fn key(&mut self) -> Result<(u64, u8)> {
        let k = self.varint()?;
        let wt = (k & 7) as u8;
        let field = k >> 3;
        if field == 0 {
            return Err(bad("field number 0"));
        }
        Ok((field, wt))
    }
    fn skip(&mut self, wt: u8) -> Result<()> {
        match wt {
            0 => self.varint().map(|_| ()),
            1 => self.fixed::<8>().map(|_| ()),
            2 => self.bytes().map(|_| ()),
            5 => self.fixed::<4>().map(|_| ()),
            _ => Err(bad(format!("unsupported wire type {wt}"))),
        }
    }
    /// Expect wire type `want` for a known field.
    fn expect(wt: u8, want: u8, what: &str) -> Result<()> {
        if wt == want {
            Ok(())
        } else {
            Err(bad(format!("{what}: wire type {wt}, expected {want}")))
        }
    }
}

fn hex(b: &[u8]) -> String {
    const T: &[u8; 16] = b"0123456789abcdef";
    b.iter()
        .flat_map(|x| [x >> 4, x & 15])
        .map(|n| char::from(T[usize::from(n)]))
        .collect()
}

fn any_value<'a>(b: &'a [u8], depth: usize, out: &mut Tape<'a>) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(bad("AnyValue nested too deeply"));
    }
    let mut r = R::new(b);
    let at = out.open()?;
    while !r.done() {
        let (f, wt) = r.key()?;
        if !(1..=7).contains(&f) {
            r.skip(wt)?;
            continue;
        }
        // oneof: the last value present wins (protobuf semantics).
        out.clear_open(at);
        match f {
            1 => {
                R::expect(wt, 2, "string_value")?;
                out.push_str("stringValue")?;
                out.push_str(r.string()?)?;
            }
            2 => {
                R::expect(wt, 0, "bool_value")?;
                out.push_str("boolValue")?;
                out.push(Node::Bool(r.varint()? != 0))?;
            }
            3 => {
                R::expect(wt, 0, "int_value")?;
                out.push_str("intValue")?;
                out.push(Node::Int(r.varint()? as i64))?;
            }
            4 => {
                R::expect(wt, 1, "double_value")?;
                out.push_str("doubleValue")?;
                // NaN/Inf: rejected by validation
                out.push(Node::Float(f64::from_le_bytes(r.fixed::<8>()?)))?;
            }
            5 => {
                R::expect(wt, 2, "array_value")?;
                out.push_str("arrayValue")?;
                values(r.bytes()?, depth + 1, out, any_value)?;
            }
            6 => {
                R::expect(wt, 2, "kvlist_value")?;
                out.push_str("kvlistValue")?;
                values(r.bytes()?, depth + 1, out, key_value)?;
            }
            _ => {
                R::expect(wt, 2, "bytes_value")?;
                out.push_str("bytesValue")?;
                out.push(Node::Bytes(r.bytes()?))?;
            }
        }
    }
    out.close_object(at);
    Ok(())
}

/// `ArrayValue { repeated AnyValue values = 1; }` or
/// `KeyValueList { repeated KeyValue values = 1; }`
fn values<'a>(
    b: &'a [u8],
    depth: usize,
    out: &mut Tape<'a>,
    item: fn(&'a [u8], usize, &mut Tape<'a>) -> Result<()>,
) -> Result<()> {
    let mut r = R::new(b);
    let at = out.open()?;
    out.push_str("values")?;
    let list = out.open()?;
    while !r.done() {
        match r.key()? {
            (1, 2) => item(r.bytes()?, depth, out)?,
            (_, wt) => r.skip(wt)?,
        }
    }
    out.close_array(list);
    out.close_object(at);
    Ok(())
}

/// `KeyValue { string key = 1; AnyValue value = 2; }`
fn key_value<'a>(b: &'a [u8], depth: usize, out: &mut Tape<'a>) -> Result<()> {
    let mut r = R::new(b);
    let mut key = "";
    let at = out.open()?;
    while !r.done() {
        match r.key()? {
            (1, 2) => key = r.string()?,
            (2, 2) => {
                out.clear_open(at);
                out.push_str("value")?;
                any_value(r.bytes()?, depth + 1, out)?;
            }
            (_, wt) => r.skip(wt)?,
        }
    }
    out.push_str("key")?;
    out.push_str(key)?;
    out.close_object(at);
    Ok(())
}

/// Close the object at `at`, adding the key-values collected in `attrs`
/// (leaving it empty). Protobuf may interleave a repeated field with others,
/// so its items are collected apart.
fn close_with_attributes<'a>(out: &mut Tape<'a>, at: usize, attrs: &mut Tape<'a>) -> Result<()> {
    out.push_str("attributes")?;
    let list = out.open()?;
    out.append(attrs)?;
    out.close_array(list);
    out.close_object(at);
    Ok(())
}

fn log_record<'a>(b: &'a [u8], out: &mut Tape<'a>, attrs: &mut Tape<'a>) -> Result<()> {
    let mut r = R::new(b);
    let at = out.open()?;
    while !r.done() {
        let (f, wt) = r.key()?;
        match f {
            1 | 11 => {
                R::expect(wt, 1, "timestamp")?;
                out.push_str(if f == 1 {
                    "timeUnixNano"
                } else {
                    "observedTimeUnixNano"
                })?;
                out.push(Node::uint(u64::from_le_bytes(r.fixed::<8>()?)))?;
            }
            2 => {
                R::expect(wt, 0, "severity_number")?;
                out.push_str("severityNumber")?;
                out.push(Node::Int(i64::from(r.varint()? as i32)))?;
            }
            3 => {
                R::expect(wt, 2, "severity_text")?;
                out.push_str("severityText")?;
                out.push_str(r.string()?)?;
            }
            5 => {
                R::expect(wt, 2, "body")?;
                out.push_str("body")?;
                any_value(r.bytes()?, 1, out)?;
            }
            6 => {
                R::expect(wt, 2, "attributes")?;
                key_value(r.bytes()?, 1, attrs)?;
            }
            7 => {
                R::expect(wt, 0, "dropped_attributes_count")?;
                out.push_str("droppedAttributesCount")?;
                out.push(Node::uint(r.varint()?))?;
            }
            8 => {
                R::expect(wt, 5, "flags")?;
                out.push_str("flags")?;
                out.push(Node::Int(i64::from(u32::from_le_bytes(r.fixed::<4>()?))))?;
            }
            9 | 10 => {
                R::expect(wt, 2, "trace/span id")?;
                out.push_str(if f == 9 { "traceId" } else { "spanId" })?;
                out.push(Node::Str(hex(r.bytes()?).into()))?;
            }
            12 => {
                R::expect(wt, 2, "event_name")?;
                out.push_str("eventName")?;
                out.push_str(r.string()?)?;
            }
            _ => r.skip(wt)?,
        }
    }
    close_with_attributes(out, at, attrs)
}

fn scope_logs<'a>(b: &'a [u8], out: &mut Tape<'a>, attrs: &mut Tape<'a>) -> Result<()> {
    let mut r = R::new(b);
    let mut scope = Tape::new(&out.meter);
    let scope_at = scope.open()?;
    let at = out.open()?;
    out.push_str("logRecords")?;
    let records = out.open()?;
    while !r.done() {
        match r.key()? {
            (1, 2) => {
                let mut s = R::new(r.bytes()?);
                while !s.done() {
                    match s.key()? {
                        (1, 2) => {
                            scope.push_str("name")?;
                            scope.push_str(s.string()?)?;
                        }
                        (2, 2) => {
                            scope.push_str("version")?;
                            scope.push_str(s.string()?)?;
                        }
                        (3, 2) => key_value(s.bytes()?, 1, attrs)?,
                        (_, wt) => s.skip(wt)?,
                    }
                }
                close_with_attributes(&mut scope, scope_at, attrs)?;
            }
            (2, 2) => log_record(r.bytes()?, out, attrs)?,
            (_, wt) => r.skip(wt)?,
        }
    }
    out.close_array(records);
    out.push_str("scope")?;
    out.append(&mut scope)?;
    out.close_object(at);
    Ok(())
}

fn resource_logs<'a>(b: &'a [u8], out: &mut Tape<'a>, attrs: &mut Tape<'a>) -> Result<()> {
    let mut r = R::new(b);
    let mut resource = Tape::new(&out.meter);
    let at = out.open()?;
    out.push_str("scopeLogs")?;
    let scopes = out.open()?;
    while !r.done() {
        match r.key()? {
            (1, 2) => {
                let mut s = R::new(r.bytes()?);
                while !s.done() {
                    match s.key()? {
                        (1, 2) => key_value(s.bytes()?, 1, &mut resource)?,
                        (_, wt) => s.skip(wt)?,
                    }
                }
            }
            (2, 2) => scope_logs(r.bytes()?, out, attrs)?,
            (_, wt) => r.skip(wt)?,
        }
    }
    out.close_array(scopes);
    out.push_str("resource")?;
    let resource_at = out.open()?;
    close_with_attributes(out, resource_at, &mut resource)?;
    out.close_object(at);
    Ok(())
}

/// Decode `ExportLogsServiceRequest` into its OTLP/JSON shape.
fn decode_export_request<'a>(b: &'a [u8], meter: &Rc<Meter<'a>>) -> Result<Tape<'a>> {
    let mut r = R::new(b);
    let mut out = Tape::new(meter);
    let mut attrs = Tape::new(meter);
    let at = out.open()?;
    out.push_str("resourceLogs")?;
    let list = out.open()?;
    while !r.done() {
        match r.key()? {
            (1, 2) => resource_logs(r.bytes()?, &mut out, &mut attrs)?,
            (_, wt) => r.skip(wt)?,
        }
    }
    out.close_array(list);
    out.close_object(at);
    Ok(out)
}

/// Decode and map an `ExportLogsServiceRequest`: [`crate::otlp::events_from_json`]
/// for the protobuf encoding.
pub fn events_from_protobuf(
    body: &[u8],
    tenant: &TenantId,
    ingest_time: i64,
    lim: &Limits,
) -> Result<OtlpBatch> {
    events_from_protobuf_within(body, tenant, ingest_time, lim, &mut Unlimited)
}

/// [`events_from_protobuf`], its memory granted by `budget`.
pub fn events_from_protobuf_within(
    body: &[u8],
    tenant: &TenantId,
    ingest_time: i64,
    lim: &Limits,
    budget: &mut dyn MemoryBudget,
) -> Result<OtlpBatch> {
    within(budget, body.len(), |meter| {
        let mut t = decode_export_request(body, meter)?;
        map_export_request(&mut t, tenant, ingest_time, lim)
    })
}

pub(crate) fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub(crate) fn put_bytes_field(out: &mut Vec<u8>, field: u64, b: &[u8]) {
    put_varint(out, (field << 3) | 2);
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// `ExportLogsServiceResponse` (empty when nothing was rejected).
pub fn encode_export_response(rejected: u64, error_message: &str) -> Vec<u8> {
    if rejected == 0 && error_message.is_empty() {
        return Vec::new();
    }
    let mut ps = Vec::new();
    if rejected != 0 {
        put_varint(&mut ps, 1 << 3);
        put_varint(&mut ps, rejected);
    }
    if !error_message.is_empty() {
        put_bytes_field(&mut ps, 2, error_message.as_bytes());
    }
    let mut out = Vec::new();
    put_bytes_field(&mut out, 1, &ps);
    out
}

/// `google.rpc.Status { int32 code = 1; string message = 2; }`
pub fn encode_status(code: i32, message: &str) -> Vec<u8> {
    let mut out = Vec::new();
    if code != 0 {
        put_varint(&mut out, 1 << 3);
        put_varint(&mut out, i64::from(code) as u64);
    }
    if !message.is_empty() {
        put_bytes_field(&mut out, 2, message.as_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Severity, Value};

    fn decode(b: &[u8]) -> Result<Tape<'_>> {
        decode_export_request(b, &Rc::new(Meter::unlimited()))
    }

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/../../tests/fixtures/otlp/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    /// `request.binpb` was produced by `protoc --encode` from `request.textproto`.
    #[test]
    fn decodes_protoc_generated_request() {
        let t = TenantId::new("acme").unwrap();
        let b = events_from_protobuf(
            &fixture("request.binpb"),
            &t,
            1_795_170_602_000_000_000,
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(b.records.len(), 2);
        let e = b.records[0].as_ref().unwrap();
        assert_eq!(e.event_time, 1_795_170_600_000_000_000);
        assert_eq!(e.service.as_deref(), Some("checkout"));
        assert_eq!(e.severity, Severity::Error);
        assert_eq!(e.severity_text.as_deref(), Some("ERROR"));
        assert_eq!(e.body, Some(Value::from("card declined")));
        assert_eq!(
            e.trace_id.as_deref(),
            Some("5b8efff798038103d269b633813fc60c")
        );
        assert_eq!(e.span_id.as_deref(), Some("eee19b7ec3c1b174"));
        assert_eq!(e.attributes["http.status_code"], Value::Int(402));
        assert_eq!(e.attributes["ratio"], Value::Float(0.25));
        assert_eq!(e.attributes["ok"], Value::Bool(false));
        assert_eq!(e.attributes["raw"], Value::Bytes(b"hello".to_vec()));
        assert_eq!(
            e.attributes["list"],
            Value::List(vec![Value::from("a"), Value::Int(-3)])
        );
        assert!(matches!(e.attributes["map"], Value::Map(_)));
        assert_eq!(e.attributes["otel.flags"], Value::Int(1));
        assert_eq!(
            e.attributes["otel.event_name"],
            Value::from("payment.failed")
        );
        assert_eq!(e.attributes["otel.scope.name"], Value::from("my.library"));
        assert_eq!(e.resource_attributes["host.cpu"], Value::Int(8));
        let e2 = b.records[1].as_ref().unwrap();
        assert_eq!(
            e2.event_time, 1_795_170_601_000_000_000,
            "observed time fallback"
        );
        assert_eq!(
            e2.severity,
            Severity::Warn,
            "severity from text when number is 0"
        );
    }

    /// `response_partial.binpb` was produced by `protoc --encode`.
    #[test]
    fn response_matches_protoc_encoding() {
        assert_eq!(
            encode_export_response(2, "bad traceId"),
            fixture("response_partial.binpb")
        );
        assert!(encode_export_response(0, "").is_empty());
    }

    #[test]
    fn rejects_malformed_input_without_panicking() {
        let good = fixture("request.binpb");
        for cut in 0..good.len() {
            let _ = decode(&good[..cut]);
        }
        assert!(decode(&[0x0b]).is_err(), "group wire type");
        assert!(decode(&[0x0a, 0x05, 0x01]).is_err(), "length beyond input");
        // Deeply nested arrays are bounded.
        let mut v: Vec<u8> = vec![];
        for _ in 0..100 {
            let mut outer = vec![0x2a]; // field 5 (array_value), len
            let mut arr = vec![0x0a]; // ArrayValue.values
            put_varint(&mut arr, v.len() as u64);
            arr.extend_from_slice(&v);
            put_varint(&mut outer, arr.len() as u64);
            outer.extend_from_slice(&arr);
            v = outer;
        }
        assert!(any_value(&v, 0, &mut Tape::default()).is_err());
        assert_eq!(hex(&[0x00, 0x9f, 0xa1]), "009fa1");
        // Unknown fields are skipped.
        let mut with_unknown = good.clone();
        with_unknown.extend_from_slice(&[0x98, 0x06, 0x07]); // field 99 varint
        assert!(decode(&with_unknown).is_ok());
    }
}
