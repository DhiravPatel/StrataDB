//! JSON / NDJSON payload mapping to canonical events (spec §6.4 unknown-field policy).
//!
//! Mapping (documented in docs/api/ingestion.md):
//! * `event_time` | `timestamp`: RFC 3339 string or integer Unix nanoseconds.
//!   Absent → ingest time.
//! * `service`, `trace_id`, `span_id`, `event_id`: strings. Hex IDs are lowercased.
//! * `severity` | `level`: string (normalized; original kept in `severity_text`
//!   if it is not the canonical spelling) or OTLP severity number.
//! * `body` | `message`: any JSON value.
//! * `attributes`: object; `resource` | `resource_attributes`: object.
//! * `ingest_time`, `schema_version`: reserved — rejected.
//! * `tenant_id` and every other top-level key: preserved in `attributes`
//!   (the payload can never set the canonical tenant).
//! * Supplying two aliases of the same field, or a top-level key that also
//!   appears inside `attributes`, is rejected rather than silently resolved.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use stratadb_common::time::parse_rfc3339;
use stratadb_common::{Error, Result, TenantId};

use crate::budget::{map_heap, push_item, MemoryBudget, Meter, Refused, EVENT_SLOT};
use crate::event::{Event, Severity};
use crate::tape::{MapBuilder, Node, Tape};
use crate::validate::{validate_event, Limits};
use crate::value::Value;

fn invalid(field: &str, why: impl std::fmt::Display) -> Error {
    Error::invalid_input(format!("field `{field}`: {why}"))
}

/// The value at `at` as a typed [`Value`], or `None` if it nests too deeply or
/// there is no memory for it ([`limited`]). Integers that fit in i64 become `Int`; larger non-negative
/// integers become `UInt`; other numbers `Float`.
fn value_at(t: &mut Tape<'_>, at: usize, depth: usize, lim: &Limits) -> Option<Value> {
    if depth > lim.max_depth {
        return None;
    }
    Some(match *t.node(at) {
        Node::Null => Value::Null,
        Node::Bool(b) => Value::Bool(b),
        Node::Int(i) => Value::Int(i),
        Node::UInt(u) => Value::UInt(u),
        Node::Float(f) => Value::Float(f),
        Node::Str(_) => Value::String(t.take_str(at).unwrap_or_default()),
        Node::Bytes(b) => Value::Bytes(b.to_vec()),
        Node::Array(_) => {
            let (mut items, mut i, end) = (Vec::new(), at + 1, t.after(at));
            while i < end {
                let v = value_at(t, i, depth + 1, lim)?;
                push_item(&mut items, v, &t.meter).ok()?;
                i = t.after(i);
            }
            Value::List(items)
        }
        Node::Object(_) => Value::Map(map_at(t, at, depth + 1, lim)?),
    })
}

/// The object at `at`, its values at nesting `depth`; `None` as in [`value_at`].
fn map_at(
    t: &mut Tape<'_>,
    at: usize,
    depth: usize,
    lim: &Limits,
) -> Option<BTreeMap<String, Value>> {
    let (mut k, end) = (at + 1, t.after(at));
    if k < end && depth > lim.max_depth {
        return None;
    }
    let mut m = MapBuilder::new((end - k) / 2);
    let expected = map_heap((end - k) / 2);
    t.meter.add(expected).ok()?;
    // Keys of values nested too deeply, unless a repeat of the key replaced them.
    let mut failed = BTreeSet::new();
    while k < end {
        let key = t.take_str(k).unwrap_or_default();
        if let Some(v) = value_at(t, k + 1, depth, lim) {
            if !failed.is_empty() {
                failed.remove(&key);
            }
            m.insert(key, v);
        } else if t.meter.refused() {
            return None;
        } else {
            failed.insert(key);
        }
        k = t.after(k + 1);
    }
    let m = failed.is_empty().then(|| m.finish())?;
    t.meter.sub(expected.saturating_sub(map_heap(m.len())));
    Some(m)
}

/// The error for a `None` of [`value_at`] and [`map_at`].
fn limited<T>(t: &Tape<'_>, v: Option<T>, lim: &Limits) -> Result<T> {
    v.ok_or_else(|| {
        if t.meter.refused() {
            return Refused.into();
        }
        invalid("attributes", format!("nesting exceeds {}", lim.max_depth))
    })
}

/// Position of the field given as `a` or `b`, which exclude each other.
fn alias(
    (a, at_a): (&str, Option<usize>),
    (b, at_b): (&str, Option<usize>),
) -> Result<Option<usize>> {
    if at_a.is_some() && at_b.is_some() {
        return Err(invalid(b, format!("conflicts with `{a}`; supply only one")));
    }
    Ok(at_a.or(at_b))
}

fn opt_string(t: &mut Tape<'_>, field: &str, at: Option<usize>) -> Result<Option<String>> {
    match at.map(|at| (at, t.node(at))) {
        None | Some((_, Node::Null)) => Ok(None),
        Some((at, Node::Str(_))) => Ok(t.take_str(at)),
        Some(_) => Err(invalid(field, "must be a string")),
    }
}

/// `opt_string` for hex IDs.
fn opt_id(t: &mut Tape<'_>, field: &str, at: Option<usize>) -> Result<Option<String>> {
    let mut id = opt_string(t, field, at)?;
    if let Some(id) = &mut id {
        id.make_ascii_lowercase();
    }
    Ok(id)
}

fn opt_map(
    t: &mut Tape<'_>,
    field: &str,
    at: Option<usize>,
    lim: &Limits,
) -> Result<BTreeMap<String, Value>> {
    match at.map(|at| (at, t.node(at))) {
        None | Some((_, Node::Null)) => Ok(BTreeMap::new()),
        Some((at, Node::Object(_))) => {
            let m = map_at(t, at, 1, lim);
            limited(t, m, lim)
        }
        Some(_) => Err(invalid(field, "must be an object")),
    }
}

/// Positions of an event's top-level values; a repeated key's last one.
#[derive(Default)]
struct Fields {
    event_time: Option<usize>,
    timestamp: Option<usize>,
    service: Option<usize>,
    severity: Option<usize>,
    level: Option<usize>,
    body: Option<usize>,
    message: Option<usize>,
    trace_id: Option<usize>,
    span_id: Option<usize>,
    event_id: Option<usize>,
    attributes: Option<usize>,
    resource: Option<usize>,
    resource_attributes: Option<usize>,
    /// Every occurrence of any other key.
    other: Vec<usize>,
}

impl Fields {
    fn find(t: &Tape<'_>, at: usize) -> Self {
        let mut f = Self::default();
        for (k, v) in t.entries(at) {
            let field = match k {
                "event_time" => &mut f.event_time,
                "timestamp" => &mut f.timestamp,
                "service" => &mut f.service,
                "severity" => &mut f.severity,
                "level" => &mut f.level,
                "body" => &mut f.body,
                "message" => &mut f.message,
                "trace_id" => &mut f.trace_id,
                "span_id" => &mut f.span_id,
                "event_id" => &mut f.event_id,
                "attributes" => &mut f.attributes,
                "resource" => &mut f.resource,
                "resource_attributes" => &mut f.resource_attributes,
                _ => {
                    if f.other.is_empty() {
                        f.other.reserve(16);
                    }
                    f.other.push(v);
                    continue;
                }
            };
            *field = Some(v);
        }
        f
    }
}

/// The severity that `Severity::as_str` spells `s`. Other spellings go to
/// `Severity::parse`, and are kept in `severity_text`.
fn canonical_severity(s: &str) -> Option<Severity> {
    Some(match s {
        "UNSPECIFIED" => Severity::Unspecified,
        "TRACE" => Severity::Trace,
        "DEBUG" => Severity::Debug,
        "INFO" => Severity::Info,
        "WARN" => Severity::Warn,
        "ERROR" => Severity::Error,
        "FATAL" => Severity::Fatal,
        _ => return None,
    })
}

const RESERVED: &[&str] = &["ingest_time", "schema_version"];

/// [`event_at`], counting what the event takes. `None` after the budget's
/// refusal, which is reported once.
fn next_event(
    t: &mut Tape<'_>,
    at: usize,
    tenant: &TenantId,
    ingest_time: i64,
    lim: &Limits,
) -> Option<Result<Event>> {
    let before = t.meter.used();
    let ev = t
        .meter
        .add(EVENT_SLOT)
        .map_err(Error::from)
        .and_then(|()| event_at(t, at, tenant, ingest_time, lim));
    if ev.is_err() {
        if t.meter.refused() {
            return t.meter.take_refusal().map(Err);
        }
        t.meter.reset(before);
    }
    Some(ev)
}

/// Build a canonical event from the value at `at` and validate it.
pub(crate) fn event_at(
    t: &mut Tape<'_>,
    at: usize,
    tenant: &TenantId,
    ingest_time: i64,
    lim: &Limits,
) -> Result<Event> {
    if !matches!(t.node(at), Node::Object(_)) {
        return Err(Error::invalid_input("event must be a JSON object"));
    }
    let f = Fields::find(t, at);
    let mut ev = Event::new(tenant.clone(), ingest_time, ingest_time);

    if let Some(at) = alias(("event_time", f.event_time), ("timestamp", f.timestamp))? {
        ev.event_time = match t.node(at) {
            Node::Str(s) => parse_rfc3339(s)?,
            Node::Int(n) => *n,
            Node::UInt(_) | Node::Float(_) => {
                return Err(invalid("event_time", "integer nanoseconds expected"))
            }
            _ => {
                return Err(invalid(
                    "event_time",
                    "RFC 3339 string or integer nanoseconds",
                ))
            }
        };
    }
    ev.service = opt_string(t, "service", f.service)?;
    if let Some(at) = alias(("severity", f.severity), ("level", f.level))? {
        match t.node(at) {
            Node::Null => {}
            Node::Str(s) => {
                if let Some(sev) = canonical_severity(s) {
                    ev.severity = sev;
                } else {
                    ev.severity = Severity::parse(s).unwrap_or_default();
                    ev.severity_text = t.take_str(at);
                }
            }
            Node::Int(n) => {
                ev.severity = Severity::from_otlp_number(*n);
                ev.severity_text = Some(n.to_string());
            }
            Node::UInt(_) | Node::Float(_) => {
                return Err(invalid("severity", "integer severity number expected"))
            }
            _ => return Err(invalid("severity", "must be a string or number")),
        }
    }
    if let Some(at) = alias(("body", f.body), ("message", f.message))? {
        let body = value_at(t, at, 1, lim);
        ev.body = Some(limited(t, body, lim)?);
    }
    ev.trace_id = opt_id(t, "trace_id", f.trace_id)?;
    ev.span_id = opt_id(t, "span_id", f.span_id)?;
    ev.event_id = opt_string(t, "event_id", f.event_id)?;
    ev.attributes = opt_map(t, "attributes", f.attributes, lim)?;
    let resource = alias(
        ("resource", f.resource),
        ("resource_attributes", f.resource_attributes),
    )?;
    ev.resource_attributes = opt_map(t, "resource_attributes", resource, lim)?;

    // In key order, so that of several errors always the same one is reported.
    let mut other = f.other;
    other.sort_by(|a, b| t.str(a - 1).cmp(&t.str(b - 1)));
    let mut extra = MapBuilder::new(other.len());
    t.meter.add(map_heap(other.len()))?;
    for (i, &at) in other.iter().enumerate() {
        if other
            .get(i + 1)
            .is_some_and(|n| t.str(n - 1) == t.str(at - 1))
        {
            continue; // repeated key
        }
        let k = t.take_str(at - 1).unwrap_or_default();
        if RESERVED.contains(&k.as_str()) {
            return Err(invalid(&k, "reserved field is assigned by the server"));
        }
        if ev.attributes.contains_key(&k) {
            return Err(invalid(&k, "present both at top level and in `attributes`"));
        }
        let v = value_at(t, at, 1, lim);
        extra.insert(k, limited(t, v, lim)?);
    }
    let extra = extra.finish();
    if ev.attributes.is_empty() {
        ev.attributes = extra;
    } else {
        ev.attributes.extend(extra);
    }
    validate_event(&ev, lim)?;
    Ok(ev)
}

/// Build a canonical event from one parsed JSON value and validate it.
pub fn event_from_json(
    v: &serde_json::Value,
    tenant: &TenantId,
    ingest_time: i64,
    lim: &Limits,
) -> Result<Event> {
    let mut t = Tape::default();
    t.push_json(v)?;
    event_at(&mut t, 0, tenant, ingest_time, lim)
}

fn parse<'a>(t: &mut Tape<'a>, text: &'a str) -> Result<()> {
    t.read_str(text)
        .map_err(|e| Error::invalid_input(format!("invalid JSON: {e}")))
}

/// Build a canonical event from the text of one JSON object and validate it.
/// Equivalent to parsing `text` and calling [`event_from_json`], but cheaper.
pub fn event_from_str(
    text: &str,
    tenant: &TenantId,
    ingest_time: i64,
    lim: &Limits,
) -> Result<Event> {
    let mut t = Tape::default();
    parse(&mut t, text)?;
    event_at(&mut t, 0, tenant, ingest_time, lim)
}

/// [`event_from_str`] for every line of `text` that is not blank.
pub fn events_from_ndjson<'a>(
    text: &'a str,
    tenant: &'a TenantId,
    ingest_time: i64,
    lim: &'a Limits,
) -> impl Iterator<Item = Result<Event>> + 'a {
    ndjson(text, tenant, ingest_time, lim, Rc::new(Meter::unlimited()))
}

/// [`events_from_ndjson`], its memory granted by `budget`. If that refuses, its
/// error is the last item; the errors of records are of kind `InvalidInput`.
pub fn events_from_ndjson_within<'a>(
    text: &'a str,
    tenant: &'a TenantId,
    ingest_time: i64,
    lim: &'a Limits,
    budget: &'a mut dyn MemoryBudget,
) -> impl Iterator<Item = Result<Event>> + 'a {
    ndjson(text, tenant, ingest_time, lim, Meter::new(budget))
}

fn ndjson<'a>(
    text: &'a str,
    tenant: &'a TenantId,
    ingest_time: i64,
    lim: &'a Limits,
    meter: Rc<Meter<'a>>,
) -> impl Iterator<Item = Result<Event>> + 'a {
    let mut t = Tape::new(&meter);
    // All strings of the payload together are no longer than it.
    let _ = t.meter.add(text.len());
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    std::iter::from_fn(move || {
        if t.meter.refused() {
            return t.meter.take_refusal().map(Err);
        }
        let parsed = parse(&mut t, lines.next()?);
        match parsed {
            Ok(()) => next_event(&mut t, 0, tenant, ingest_time, lim),
            Err(_) if t.meter.refused() => t.meter.take_refusal().map(Err),
            Err(e) => Some(Err(e)),
        }
    })
}

/// Events of one JSON document: an object, or an array with one outcome per
/// item. Fails if it is neither or not valid JSON.
pub fn events_from_document<'a>(
    text: &'a str,
    tenant: &'a TenantId,
    ingest_time: i64,
    lim: &'a Limits,
) -> Result<impl Iterator<Item = Result<Event>> + 'a> {
    document(text, tenant, ingest_time, lim, Rc::new(Meter::unlimited()))
}

/// [`events_from_document`], its memory granted by `budget`. If that refuses,
/// its error is returned or, later, the last item.
pub fn events_from_document_within<'a>(
    text: &'a str,
    tenant: &'a TenantId,
    ingest_time: i64,
    lim: &'a Limits,
    budget: &'a mut dyn MemoryBudget,
) -> Result<impl Iterator<Item = Result<Event>> + 'a> {
    document(text, tenant, ingest_time, lim, Meter::new(budget))
}

fn document<'a>(
    text: &'a str,
    tenant: &'a TenantId,
    ingest_time: i64,
    lim: &'a Limits,
    meter: Rc<Meter<'a>>,
) -> Result<impl Iterator<Item = Result<Event>> + 'a> {
    let mut t = Tape::new(&meter);
    let _ = t.meter.add(text.len());
    if let Err(e) = parse(&mut t, text) {
        return Err(t.meter.take_refusal().unwrap_or(e));
    }
    // From the first to the end of the last record.
    let (mut at, end) = match t.node(0) {
        Node::Array(_) => (1, t.after(0)),
        Node::Object(_) => (0, t.after(0)),
        _ => return Err(Error::invalid_input("expected a JSON object or array")),
    };
    Ok(std::iter::from_fn(move || {
        if at >= end || t.meter.refused() {
            return None;
        }
        let ev = next_event(&mut t, at, tenant, ingest_time, lim);
        at = t.after(at);
        ev
    }))
}

/// JSON form of a value (export/query output). JSON-native types map 1:1;
/// `Timestamp` becomes an RFC 3339 string and `Bytes` a lowercase hex string,
/// so those two do not round-trip through [`event_from_json`] (they come back as
/// strings).
pub fn value_to_json(v: &Value) -> serde_json::Value {
    use serde_json::Value as J;
    match v {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int(i) => J::from(*i),
        Value::UInt(u) => J::from(*u),
        Value::Float(f) => serde_json::Number::from_f64(*f).map_or(J::Null, J::Number),
        Value::String(s) => J::String(s.clone()),
        Value::Bytes(b) => J::String(b.iter().map(|x| format!("{x:02x}")).collect()),
        Value::Timestamp(t) => J::String(stratadb_common::time::format_rfc3339(*t)),
        Value::List(l) => J::Array(l.iter().map(value_to_json).collect()),
        Value::Map(m) => J::Object(
            m.iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect(),
        ),
    }
}

/// The JSON input that [`event_from_json`] maps back to `ev` (except
/// `ingest_time`, `schema_version` and `tenant_id`, which the server assigns).
///
/// Exact inverse for every event produced by [`event_from_json`]:
/// `event_from_json(&event_to_json(&e), ..) == e` up to `ingest_time`
/// (property-tested). Lossy for events from other sources only where JSON
/// cannot express them: `Timestamp`/`Bytes` values nested in body or
/// attributes (exported as strings), non-finite floats (null), and an OTLP
/// severity number paired with unrelated severity text (the normalized
/// severity is kept, the text dropped).
pub fn event_to_json(ev: &Event) -> serde_json::Value {
    let mut o = serde_json::Map::new();
    o.insert(
        "event_time".into(),
        serde_json::Value::String(stratadb_common::time::format_rfc3339(ev.event_time)),
    );
    let s = |x: &str| serde_json::Value::String(x.to_owned());
    if let Some(v) = &ev.service {
        o.insert("service".into(), s(v));
    }
    if let Some(sev) = severity_to_json(ev.severity, ev.severity_text.as_deref()) {
        o.insert("severity".into(), sev);
    }
    if let Some(b) = &ev.body {
        o.insert("body".into(), value_to_json(b));
    }
    for (k, v) in [
        ("trace_id", &ev.trace_id),
        ("span_id", &ev.span_id),
        ("event_id", &ev.event_id),
    ] {
        if let Some(v) = v {
            o.insert(k.into(), s(v));
        }
    }
    let map = |m: &BTreeMap<String, Value>| {
        serde_json::Value::Object(
            m.iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect(),
        )
    };
    if !ev.attributes.is_empty() {
        o.insert("attributes".into(), map(&ev.attributes));
    }
    if !ev.resource_attributes.is_empty() {
        o.insert("resource_attributes".into(), map(&ev.resource_attributes));
    }
    serde_json::Value::Object(o)
}

/// Inverse of the `severity`/`level` input rules of [`event_from_json`]: the
/// JSON `severity` input that reproduces `(sev, text)` (`None`: omit it).
pub fn severity_to_json(sev: Severity, text: Option<&str>) -> Option<serde_json::Value> {
    let Some(t) = text else {
        // Input was absent (Unspecified) or the canonical spelling.
        return (sev != Severity::Unspecified).then(|| serde_json::Value::from(sev.as_str()));
    };
    // Input was a number n: severity = from_otlp_number(n), text = n.to_string().
    if let Ok(n) = t.parse::<i64>() {
        if n.to_string() == t && Severity::from_otlp_number(n) == sev {
            return Some(serde_json::Value::from(n));
        }
    }
    // Input was a known non-canonical spelling, or unknown text (Unspecified).
    let parsed = Severity::parse(t);
    if parsed == Some(sev) || (parsed.is_none() && sev == Severity::Unspecified) {
        return Some(serde_json::Value::from(t));
    }
    // Not producible by JSON ingest (e.g. OTLP number + unrelated text).
    (sev != Severity::Unspecified).then(|| serde_json::Value::from(sev.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn t() -> TenantId {
        TenantId::new("tenant-a").unwrap()
    }
    const NOW: i64 = 1_795_170_600_000_000_000;

    #[test]
    fn maps_spec_example() {
        let v = json!({
            "event_time": "2026-11-20T10:30:00.123Z",
            "service": "payment-service",
            "severity": "ERROR",
            "body": "Payment authorization timed out",
            "trace_id": "0123456789ABCDEF0123456789abcdef",
            "span_id": "0123456789abcdef",
            "attributes": {"request_id": "req_123", "http.status_code": 504, "region": "ap-south-1"}
        });
        let ev = event_from_json(&v, &t(), NOW, &Limits::default()).unwrap();
        assert_eq!(ev.event_time, NOW + 123_000_000);
        assert_eq!(ev.severity, Severity::Error);
        assert_eq!(ev.severity_text, None);
        assert_eq!(
            ev.trace_id.as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(ev.attributes["http.status_code"], Value::Int(504));
        assert_eq!(ev.tenant_id, t());
    }

    #[test]
    fn payload_cannot_override_tenant() {
        let v = json!({"tenant_id": "tenant-b", "body": "x"});
        let ev = event_from_json(&v, &t(), NOW, &Limits::default()).unwrap();
        assert_eq!(ev.tenant_id, t());
        assert_eq!(ev.attributes["tenant_id"], Value::from("tenant-b"));
    }

    #[test]
    fn rejects_conflicts_and_reserved() {
        let lim = Limits::default();
        assert!(event_from_json(&json!({"body": 1, "message": 2}), &t(), NOW, &lim).is_err());
        assert!(event_from_json(&json!({"ingest_time": 1}), &t(), NOW, &lim).is_err());
        assert!(event_from_json(
            &json!({"region": "a", "attributes": {"region": "b"}}),
            &t(),
            NOW,
            &lim
        )
        .is_err());
        assert!(event_from_json(&json!([1, 2]), &t(), NOW, &lim).is_err());
        assert!(event_from_json(&json!({"event_time": 1.5}), &t(), NOW, &lim).is_err());
    }

    #[test]
    fn severity_variants() {
        let lim = Limits::default();
        let ev = event_from_json(&json!({"level": "warning"}), &t(), NOW, &lim).unwrap();
        assert_eq!(ev.severity, Severity::Warn);
        assert_eq!(ev.severity_text.as_deref(), Some("warning"));
        let ev = event_from_json(&json!({"severity": 18}), &t(), NOW, &lim).unwrap();
        assert_eq!(ev.severity, Severity::Error);
        let ev = event_from_json(&json!({"severity": "custom"}), &t(), NOW, &lim).unwrap();
        assert_eq!(ev.severity, Severity::Unspecified);
        assert_eq!(ev.severity_text.as_deref(), Some("custom"));
    }

    #[test]
    fn missing_null_empty_distinct() {
        let lim = Limits::default();
        let ev = event_from_json(&json!({"a": null, "b": ""}), &t(), NOW, &lim).unwrap();
        assert_eq!(ev.attributes["a"], Value::Null);
        assert_eq!(ev.attributes["b"], Value::from(""));
        assert!(!ev.attributes.contains_key("c"));
    }

    #[test]
    fn big_unsigned_preserved() {
        let lim = Limits::default();
        let ev = event_from_json(&json!({"n": u64::MAX}), &t(), NOW, &lim).unwrap();
        assert_eq!(ev.attributes["n"], Value::UInt(u64::MAX));
    }
}

#[cfg(test)]
mod roundtrip {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    pub(super) const NOW: i64 = 1_795_170_600_123_456_789;
    const DAY: i64 = 86_400_000_000_000;

    fn arb_json(depth: u32) -> BoxedStrategy<serde_json::Value> {
        let leaf = prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::from),
            any::<i64>().prop_map(serde_json::Value::from),
            (i64::MAX as u64..=u64::MAX).prop_map(serde_json::Value::from),
            (-1e12f64..1e12).prop_map(serde_json::Value::from),
            "[a-zA-Z0-9 _.%\u{e9}-]{0,12}".prop_map(serde_json::Value::from),
        ];
        if depth == 0 {
            return leaf.boxed();
        }
        prop_oneof![
            3 => leaf,
            1 => prop::collection::vec(arb_json(depth - 1), 0..3).prop_map(serde_json::Value::Array),
            1 => prop::collection::btree_map("[a-z.]{1,6}", arb_json(depth - 1), 0..3)
                .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
        ]
        .boxed()
    }

    pub(super) fn arb_input_pub() -> impl Strategy<Value = serde_json::Value> {
        arb_input()
    }

    fn arb_input() -> impl Strategy<Value = serde_json::Value> {
        let severity = prop_oneof![
            Just(None),
            prop::sample::select(vec![
                "ERROR",
                "error",
                "Warning",
                "INFO",
                "notice",
                "UNSPECIFIED",
                "",
                "boom",
                "17",
                "007",
            ])
            .prop_map(|s| Some(json!(s))),
            (-3i64..30).prop_map(|n| Some(json!(n))),
        ];
        (
            // Within the accepted window around NOW (max age / future skew).
            prop::option::of(NOW - 30 * DAY..NOW + 3_000_000_000_000),
            prop::option::of("[a-z-]{1,8}"),
            severity,
            prop::option::of(arb_json(2)),
            prop::option::of("[0-9a-fA-F]{32}"),
            prop::option::of("[a-z0-9]{1,8}"),
            prop::collection::btree_map("[a-z.]{1,6}", arb_json(1), 0..4),
            prop::collection::btree_map("[a-z.]{1,6}", arb_json(1), 0..3),
            prop::collection::btree_map("x_[a-z]{1,4}", arb_json(1), 0..2),
        )
            .prop_map(|(t, svc, sev, body, trace, eid, attrs, res, extra)| {
                let mut o = serde_json::Map::new();
                if let Some(t) = t {
                    o.insert("event_time".into(), json!(t));
                }
                if let Some(s) = svc {
                    o.insert("service".into(), json!(s));
                }
                if let Some(s) = sev {
                    o.insert("severity".into(), s);
                }
                if let Some(b) = body {
                    o.insert("body".into(), b);
                }
                if let Some(t) = trace {
                    o.insert("trace_id".into(), json!(t));
                }
                if let Some(e) = eid {
                    o.insert("event_id".into(), json!(e));
                }
                if !attrs.is_empty() {
                    o.insert("attributes".into(), json!(attrs));
                }
                if !res.is_empty() {
                    o.insert("resource".into(), json!(res));
                }
                // Unknown top-level keys land in attributes on ingest.
                for (k, v) in extra {
                    o.insert(k, v);
                }
                serde_json::Value::Object(o)
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]
        /// export(ingest(j)) re-ingests to the identical event.
        #[test]
        fn event_json_round_trips(j in arb_input()) {
            let t = TenantId::new("rt").unwrap();
            let lim = Limits::default();
            if let Ok(e) = event_from_json(&j, &t, NOW, &lim) {
                let out = event_to_json(&e);
                let back = event_from_json(&out, &t, NOW, &lim)
                    .map_err(|err| TestCaseError::fail(format!("{err}: {out}")))?;
                prop_assert_eq!(back, e, "exported as {}", out);
            }
        }
    }

    #[test]
    fn documented_lossy_cases() {
        let t = TenantId::new("rt").unwrap();
        let mut e = Event::new(t.clone(), 5, 5);
        e.attributes.insert("ts".into(), Value::Timestamp(0));
        e.attributes
            .insert("raw".into(), Value::Bytes(vec![1, 255]));
        e.severity = Severity::Error;
        e.severity_text = Some("boom".into()); // OTLP-style pair
        let j = event_to_json(&e);
        assert_eq!(j["attributes"]["ts"], "1970-01-01T00:00:00.000000000Z");
        assert_eq!(j["attributes"]["raw"], "01ff");
        assert_eq!(j["severity"], "ERROR");
    }
}

#[cfg(test)]
mod roundtrip_coverage {
    use super::*;
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::TestRunner;

    /// Guard against a vacuous round-trip test: most generated inputs must be
    /// valid events, and every severity input form must be exercised.
    #[test]
    fn generator_produces_mostly_valid_events() {
        let mut runner = TestRunner::deterministic();
        let t = TenantId::new("rt").unwrap();
        let (mut ok, mut with_text, mut numeric) = (0, 0, 0);
        for _ in 0..1000 {
            let j = super::roundtrip::arb_input_pub()
                .new_tree(&mut runner)
                .unwrap()
                .current();
            if let Ok(e) = event_from_json(&j, &t, super::roundtrip::NOW, &Limits::default()) {
                ok += 1;
                with_text += usize::from(e.severity_text.is_some());
                numeric += usize::from(j.get("severity").is_some_and(serde_json::Value::is_number));
            }
        }
        assert!(ok > 800, "only {ok}/1000 generated inputs were valid");
        assert!(with_text > 100 && numeric > 50, "{with_text} {numeric}");
    }
}
