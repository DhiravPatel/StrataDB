//! OTLP logs (OTLP/HTTP, JSON encoding) → canonical events (spec §7.6, §23.2).
//!
//! Mapping (normative: docs/api/otlp.md):
//! | OTLP | StrataDB |
//! |------|----------|
//! | `resource.attributes` | `resource_attributes` |
//! | resource attribute `service.name` (string) | `service` |
//! | `timeUnixNano` (or `observedTimeUnixNano` if 0/absent) | `event_time` (else ingest time) |
//! | `severityNumber` | `severity` bucket; number kept in `attributes["otel.severity_number"]` when not a bucket base |
//! | `severityText` | `severity_text` |
//! | `body` (AnyValue) | `body` (typed) |
//! | `attributes` | `attributes` |
//! | `traceId` / `spanId` (hex) | `trace_id` / `span_id` (lowercase; all-zero or empty → missing) |
//! | `eventName` | `attributes["otel.event_name"]` |
//! | `flags` (≠ 0) | `attributes["otel.flags"]` |
//! | `droppedAttributesCount` (≠ 0) | `attributes["otel.dropped_attributes_count"]` |
//! | `scope.name` / `scope.version` / `scope.attributes` | `attributes["otel.scope.name"]`, `["otel.scope.version"]`, `["otel.scope.attributes"]` (map) |
//!
//! A log-record attribute that collides with one of the `otel.*` keys is
//! rejected rather than overwritten. Unknown JSON fields are ignored (OTLP
//! forward compatibility). int64 values are accepted as JSON strings or numbers.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use stratadb_common::{Error, Result, TenantId};

use crate::budget::{
    map_copy_heap, map_heap, push_item, MemoryBudget, Meter, Refused, Unlimited, EVENT_SLOT,
};
use crate::event::{Event, Severity};
use crate::tape::{MapBuilder, Node, Tape};
use crate::validate::{validate_event, Limits};
use crate::value::Value;

fn bad(msg: impl Into<String>) -> Error {
    Error::invalid_input(msg.into())
}

/// proto3 JSON int64/uint64: string or number.
fn int64(v: &Node<'_>) -> Result<Option<i64>> {
    match v {
        Node::Null => Ok(None),
        Node::Int(i) => Ok(Some(*i)),
        Node::Str(s) => s
            .parse::<i64>()
            .map(Some)
            .map_err(|_| bad(format!("invalid int64 {s:?}"))),
        _ => Err(bad("expected an integer")),
    }
}

fn uint64(v: &Node<'_>) -> Option<u64> {
    match v {
        Node::Int(i) => u64::try_from(*i).ok(),
        Node::UInt(u) => Some(*u),
        _ => None,
    }
}

fn uint64_as_i64(v: &Node<'_>, field: &str) -> Result<Option<i64>> {
    let u = match v {
        Node::Null => return Ok(None),
        Node::Str(s) => s
            .parse::<u64>()
            .map_err(|_| bad(format!("{field}: invalid uint64 {s:?}")))?,
        n => uint64(n).ok_or_else(|| bad(format!("{field}: expected unsigned integer")))?,
    };
    if u == 0 {
        return Ok(None);
    }
    i64::try_from(u)
        .map(Some)
        .map_err(|_| bad(format!("{field}: timestamp beyond year 2262")))
}

fn b64_decode(s: &str) -> Result<Vec<u8>> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes().filter(|c| *c != b'=') {
        let v = T
            .iter()
            .position(|t| *t == c)
            .ok_or_else(|| bad("bytesValue is not base64"))? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// `AnyValue` variants; if a message has several, the first of this list counts.
const VARIANTS: [&str; 7] = [
    "stringValue",
    "boolValue",
    "intValue",
    "doubleValue",
    "bytesValue",
    "arrayValue",
    "kvlistValue",
];

fn check_depth(depth: usize, lim: &Limits) -> Result<()> {
    if depth > lim.max_depth {
        return Err(bad("OTLP value nested too deeply"));
    }
    Ok(())
}

/// OTLP AnyValue → typed value. `depth` guards nesting.
fn any_value(t: &mut Tape<'_>, at: usize, depth: usize, lim: &Limits) -> Result<Value> {
    check_depth(depth, lim)?;
    match t.node(at) {
        Node::Null | Node::Object(0) => return Ok(Value::Null),
        Node::Object(_) => {}
        _ => return Err(bad("AnyValue must be an object")),
    }
    let mut found: Option<(usize, usize)> = None;
    for (k, v) in t.entries(at) {
        if let Some(i) = VARIANTS.iter().position(|n| *n == k) {
            if found.is_none_or(|(best, _)| i <= best) {
                found = Some((i, v));
            }
        }
    }
    let Some((variant, at)) = found else {
        return Err(bad("unknown AnyValue variant"));
    };
    match (VARIANTS[variant], t.node(at)) {
        ("stringValue", _) => t
            .take_str(at)
            .map(Value::String)
            .ok_or_else(|| bad("stringValue must be a string")),
        ("boolValue", Node::Bool(b)) => Ok(Value::Bool(*b)),
        ("boolValue", _) => Err(bad("boolValue must be a bool")),
        ("intValue", v) => int64(v)?
            .map(Value::Int)
            .ok_or_else(|| bad("intValue missing")),
        ("doubleValue", v) => match v {
            Node::Int(i) => Some(*i as f64),
            Node::UInt(u) => Some(*u as f64),
            Node::Float(f) => Some(*f),
            Node::Str(s) => s.parse::<f64>().ok(), // "NaN"/"Infinity" parse but fail validation
            _ => None,
        }
        .map(Value::Float)
        .ok_or_else(|| bad("doubleValue must be a number")),
        ("bytesValue", Node::Bytes(b)) => Ok(Value::Bytes(b.to_vec())),
        ("bytesValue", Node::Str(s)) => b64_decode(s).map(Value::Bytes),
        ("bytesValue", _) => Err(bad("bytesValue must be base64")),
        ("arrayValue", _) => {
            let mut list = Vec::new();
            if let Some(values) = t.get(at, "values") {
                if matches!(t.node(values), Node::Array(_)) {
                    let (mut i, end) = (values + 1, t.after(values));
                    while i < end {
                        let v = any_value(t, i, depth + 1, lim)?;
                        push_item(&mut list, v, &t.meter)?;
                        i = t.after(i);
                    }
                }
            }
            Ok(Value::List(list))
        }
        _ => {
            let values = t.get(at, "values");
            key_values(t, values, depth + 1, lim).map(Value::Map)
        }
    }
}

/// `[KeyValue]` → map. Duplicate keys are rejected (not silently resolved).
fn key_values(
    t: &mut Tape<'_>,
    at: Option<usize>,
    depth: usize,
    lim: &Limits,
) -> Result<BTreeMap<String, Value>> {
    let Some(at) = at else {
        return Ok(BTreeMap::new());
    };
    match t.node(at) {
        Node::Null => return Ok(BTreeMap::new()),
        Node::Array(_) => {}
        _ => return Err(bad("attributes must be an array of {key, value}")),
    }
    let (mut kv, end) = (at + 1, t.after(at));
    let mut m = MapBuilder::new((end - kv) / 7); // nodes of a {key, value}
    let expected = map_heap((end - kv) / 3); // of one without a value
    t.meter.add(expected)?;
    let (mut n, mut failed) = (0, None);
    while kv < end {
        match key_value(t, kv, depth, lim) {
            Ok((k, v)) => m.insert(k, v),
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
        n += 1;
        kv = t.after(kv);
    }
    let m = m.finish();
    t.meter.sub(expected.saturating_sub(map_heap(m.len())));
    if m.len() < n {
        let mut seen = BTreeSet::new();
        let repeated = t
            .items(at)
            .filter_map(|kv| t.get(kv, "key").and_then(|k| t.str(k)))
            .find(|k| !seen.insert(*k));
        return Err(bad(format!(
            "duplicate attribute key {:?}",
            repeated.unwrap_or_default()
        )));
    }
    failed.map_or(Ok(m), Err)
}

fn key_value(t: &mut Tape<'_>, at: usize, depth: usize, lim: &Limits) -> Result<(String, Value)> {
    let (mut key, mut value) = (None, None);
    for (k, v) in t.entries(at) {
        match k {
            "key" => key = t.str(v),
            "value" => value = Some(v),
            _ => {}
        }
    }
    let key = key.ok_or_else(|| bad("attribute without key"))?.to_owned();
    let value = match value {
        Some(v) => any_value(t, v, depth, lim)?,
        None => check_depth(depth, lim).map(|()| Value::Null)?,
    };
    Ok((key, value))
}

fn hex_id(t: &mut Tape<'_>, at: Option<usize>, len: usize, field: &str) -> Result<Option<String>> {
    let Some(mut s) = at.and_then(|at| t.take_str(at)) else {
        return Ok(None);
    };
    if s.bytes().all(|b| b == b'0') {
        return Ok(None); // OTLP: empty / all-zero means "not set"
    }
    if s.len() != len || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad(format!("{field} must be {len} hex characters")));
    }
    s.make_ascii_lowercase();
    Ok(Some(s))
}

fn put_reserved(attrs: &mut BTreeMap<String, Value>, k: &str, v: Value) -> Result<()> {
    match attrs.entry(k.to_owned()) {
        Entry::Occupied(_) => Err(bad(format!(
            "log attribute {k:?} collides with an OTLP mapping key"
        ))),
        Entry::Vacant(e) => {
            e.insert(v);
            Ok(())
        }
    }
}

/// Result of mapping one export request: per-record outcomes in order.
#[derive(Debug)]
pub struct OtlpBatch {
    pub records: Vec<Result<Event>>,
}

/// Run a mapping of `payload` bytes whose memory `budget` grants.
pub(crate) fn within<'m>(
    budget: &'m mut dyn MemoryBudget,
    payload: usize,
    map: impl FnOnce(&Rc<Meter<'m>>) -> Result<OtlpBatch>,
) -> Result<OtlpBatch> {
    let meter = Meter::new(budget);
    // All strings of the payload together are no longer than it.
    let r = meter
        .add(payload)
        .map_err(Error::from)
        .and_then(|()| map(&meter));
    meter.take_refusal().map_or(r, Err)
}

/// What the records of one `ScopeLogs` have in common.
struct Shared<'l> {
    tenant: &'l TenantId,
    ingest_time: i64,
    lim: &'l Limits,
    service: Option<String>,
    resource: BTreeMap<String, Value>,
    scope_name: Option<String>,
    scope_version: Option<String>,
    scope_attrs: BTreeMap<String, Value>,
}

/// Approximate memory of a copy, counted as in [`Event::approx_size`].
fn copy_size(strings: &[&Option<String>], map: &BTreeMap<String, Value>) -> usize {
    let strings: usize = strings.iter().copied().flatten().map(String::len).sum();
    let map: usize = map
        .iter()
        .map(|(k, v)| k.len() + 32 + v.approx_size())
        .sum();
    strings + map
}

/// What describes a resource or scope is sent once but copied into every record,
/// so the size of a request does not bound the work and memory to map it: a
/// request may copy at most the size of this many events of the largest size.
const MAX_SHARED_EVENTS: usize = 1024;

/// Map an `ExportLogsServiceRequest` in JSON. Structural errors in the
/// envelope and too many copies of shared fields ([`MAX_SHARED_EVENTS`])
/// fail the whole request; errors in individual log records are reported per
/// record.
pub fn events_from_json(
    body: &[u8],
    tenant: &TenantId,
    ingest_time: i64,
    lim: &Limits,
) -> Result<OtlpBatch> {
    events_from_json_within(body, tenant, ingest_time, lim, &mut Unlimited)
}

/// [`events_from_json`], its memory granted by `budget`.
pub fn events_from_json_within(
    body: &[u8],
    tenant: &TenantId,
    ingest_time: i64,
    lim: &Limits,
    budget: &mut dyn MemoryBudget,
) -> Result<OtlpBatch> {
    within(budget, body.len(), |meter| {
        let mut t = Tape::new(meter);
        t.read_slice(body)
            .map_err(|e| bad(format!("invalid JSON: {e}")))?;
        map_export_request(&mut t, tenant, ingest_time, lim)
    })
}

/// A record's place in the batch, and the short strings its mapping adds (hex
/// ids, `otel.*` keys) or the message of its error.
const RECORD: usize = EVENT_SLOT + 256;

/// Map the `ExportLogsServiceRequest` on `t`, in its JSON shape.
pub(crate) fn map_export_request(
    t: &mut Tape<'_>,
    tenant: &TenantId,
    ingest_time: i64,
    lim: &Limits,
) -> Result<OtlpBatch> {
    let positions = |t: &Tape<'_>, at: Option<usize>| -> Vec<usize> {
        at.map_or_else(Vec::new, |at| t.items(at).collect())
    };
    let non_empty = |t: &mut Tape<'_>, at: Option<usize>| {
        at.and_then(|at| t.take_str(at)).filter(|s| !s.is_empty())
    };
    let rls = t.get(0, "resourceLogs");
    if rls.is_some_and(|at| !matches!(t.node(at), Node::Array(_))) {
        return Err(bad("resourceLogs must be an array"));
    }
    let mut records = Vec::new();
    let mut copied = 0usize;
    for rl in positions(t, rls) {
        let attrs = t.get(rl, "resource").and_then(|r| t.get(r, "attributes"));
        let resource = key_values(t, attrs, 1, lim)?;
        let mut shared = Shared {
            tenant,
            ingest_time,
            lim,
            service: resource
                .get("service.name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            resource,
            scope_name: None,
            scope_version: None,
            scope_attrs: BTreeMap::new(),
        };
        let resource_size = copy_size(&[&shared.service], &shared.resource);
        let resource_heap = map_copy_heap(&shared.resource);
        let sls = t.get(rl, "scopeLogs");
        for sl in positions(t, sls) {
            let scope = t.get(sl, "scope");
            let field = |t: &Tape<'_>, k| scope.and_then(|s| t.get(s, k));
            let (name, version) = (field(t, "name"), field(t, "version"));
            let attrs = field(t, "attributes");
            shared.scope_name = non_empty(t, name);
            shared.scope_version = non_empty(t, version);
            shared.scope_attrs = key_values(t, attrs, 1, lim)?;
            let scope = [&shared.scope_name, &shared.scope_version];
            let size = resource_size + copy_size(&scope, &shared.scope_attrs);
            // What a record's copy of the shared fields takes.
            let copy = resource_heap
                + map_copy_heap(&shared.scope_attrs)
                + [&shared.service, scope[0], scope[1]]
                    .into_iter()
                    .flatten()
                    .map(String::len)
                    .sum::<usize>();
            let lrs = t.get(sl, "logRecords");
            let lrs = positions(t, lrs);
            t.meter.add(lrs.len().saturating_mul(RECORD))?;
            records.reserve(lrs.len());
            for lr in lrs {
                copied = copied.saturating_add(size);
                if copied > lim.max_event_bytes.saturating_mul(MAX_SHARED_EVENTS) {
                    return Err(bad(
                        "too many log records for the size of their resource and scope; \
                         send fewer records per request",
                    ));
                }
                let before = t.meter.used();
                t.meter.add(copy)?;
                let r = log_record(t, lr, &shared);
                if t.meter.refused() {
                    return Err(Refused.into());
                }
                if r.is_err() {
                    t.meter.reset(before);
                }
                records.push(r);
            }
        }
    }
    Ok(OtlpBatch { records })
}

/// Positions of a log record's fields; a repeated key's last value.
#[derive(Default)]
struct Fields {
    time: Option<usize>,
    observed_time: Option<usize>,
    severity_number: Option<usize>,
    severity_text: Option<usize>,
    body: Option<usize>,
    attributes: Option<usize>,
    dropped_attributes: Option<usize>,
    flags: Option<usize>,
    trace_id: Option<usize>,
    span_id: Option<usize>,
    event_name: Option<usize>,
}

fn log_record(t: &mut Tape<'_>, at: usize, shared: &Shared<'_>) -> Result<Event> {
    let mut f = Fields::default();
    for (k, v) in t.entries(at) {
        let field = match k {
            "timeUnixNano" => &mut f.time,
            "observedTimeUnixNano" => &mut f.observed_time,
            "severityNumber" => &mut f.severity_number,
            "severityText" => &mut f.severity_text,
            "body" => &mut f.body,
            "attributes" => &mut f.attributes,
            "droppedAttributesCount" => &mut f.dropped_attributes,
            "flags" => &mut f.flags,
            "traceId" => &mut f.trace_id,
            "spanId" => &mut f.span_id,
            "eventName" => &mut f.event_name,
            _ => continue,
        };
        *field = Some(v);
    }
    let lim = shared.lim;
    let node = |at: Option<usize>| at.map_or(&Node::Null, |at| t.node(at));
    let mut e = Event::new(
        shared.tenant.clone(),
        shared.ingest_time,
        shared.ingest_time,
    );
    let time = uint64_as_i64(node(f.time), "timeUnixNano")?;
    let observed = uint64_as_i64(node(f.observed_time), "observedTimeUnixNano")?;
    if let Some(ts) = time.or(observed) {
        e.event_time = ts;
    }
    e.service = shared.service.clone();
    e.resource_attributes = shared.resource.clone();
    e.attributes = key_values(t, f.attributes, 1, lim)?;
    let node = |at: Option<usize>| at.map_or(&Node::Null, |at| t.node(at));
    let num = int64(node(f.severity_number))?.unwrap_or(0);
    let (flags, dropped) = (uint64(node(f.flags)), uint64(node(f.dropped_attributes)));
    e.severity_text = f
        .severity_text
        .and_then(|at| t.take_str(at))
        .filter(|s| !s.is_empty());
    e.severity = if num != 0 {
        Severity::from_otlp_number(num)
    } else {
        e.severity_text
            .as_deref()
            .and_then(Severity::parse)
            .unwrap_or(Severity::Unspecified)
    };
    let attrs = &mut e.attributes;
    let own = attrs.len();
    if num != 0 && i64::from(e.severity.as_u8()) != num {
        put_reserved(attrs, "otel.severity_number", Value::Int(num))?;
    }
    if let Some(b) = f.body {
        e.body = Some(any_value(t, b, 1, lim)?).filter(|v| *v != Value::Null);
    }
    e.trace_id = hex_id(t, f.trace_id, 32, "traceId")?;
    e.span_id = hex_id(t, f.span_id, 16, "spanId")?;
    if let Some(n) = f
        .event_name
        .and_then(|at| t.take_str(at))
        .filter(|s| !s.is_empty())
    {
        put_reserved(attrs, "otel.event_name", Value::String(n))?;
    }
    if let Some(f) = flags.filter(|f| *f != 0) {
        put_reserved(attrs, "otel.flags", Value::Int(f as i64))?;
    }
    if let Some(d) = dropped.filter(|d| *d != 0) {
        put_reserved(attrs, "otel.dropped_attributes_count", Value::Int(d as i64))?;
    }
    if let Some(n) = &shared.scope_name {
        put_reserved(attrs, "otel.scope.name", Value::from(n.as_str()))?;
    }
    if let Some(v) = &shared.scope_version {
        put_reserved(attrs, "otel.scope.version", Value::from(v.as_str()))?;
    }
    if !shared.scope_attrs.is_empty() {
        put_reserved(
            attrs,
            "otel.scope.attributes",
            Value::Map(shared.scope_attrs.clone()),
        )?;
    }
    t.meter.add(map_heap(attrs.len()) - map_heap(own))?;
    validate_event(&e, lim)?;
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value as J};

    fn map(req: &J, t: &TenantId) -> Result<OtlpBatch> {
        events_from_json(req.to_string().as_bytes(), t, NOW, &Limits::default())
    }

    const NOW: i64 = 1_795_170_600_000_000_000;

    /// Shape of the example in the OTLP specification repository
    /// (examples/logs.json), adapted to recent timestamps.
    fn example() -> J {
        json!({"resourceLogs": [{
            "resource": {"attributes": [
                {"key": "service.name", "value": {"stringValue": "my.service"}},
                {"key": "host.cpu", "value": {"intValue": "8"}}]},
            "scopeLogs": [{
                "scope": {"name": "my.library", "version": "1.0.0",
                          "attributes": [{"key": "my.scope.attribute", "value": {"stringValue": "some scope attribute"}}]},
                "logRecords": [{
                    "timeUnixNano": "1795170600000000000",
                    "observedTimeUnixNano": "1795170600100000000",
                    "severityNumber": 10,
                    "severityText": "Information",
                    "traceId": "5B8EFFF798038103D269B633813FC60C",
                    "spanId": "EEE19B7EC3C1B174",
                    "body": {"stringValue": "Example log record"},
                    "attributes": [
                        {"key": "string.attribute", "value": {"stringValue": "some string"}},
                        {"key": "boolean.attribute", "value": {"boolValue": true}},
                        {"key": "int.attribute", "value": {"intValue": "10"}},
                        {"key": "double.attribute", "value": {"doubleValue": 637.704}},
                        {"key": "array.attribute", "value": {"arrayValue": {"values": [
                            {"stringValue": "many"}, {"stringValue": "values"}]}}},
                        {"key": "map.attribute", "value": {"kvlistValue": {"values": [
                            {"key": "some.map.key", "value": {"stringValue": "some value"}}]}}},
                        {"key": "bytes.attribute", "value": {"bytesValue": "aGVsbG8="}}],
                    "flags": 1,
                    "eventName": "my.event"
                }]
            }]
        }]})
    }

    #[test]
    fn maps_specification_example() {
        let t = TenantId::new("acme").unwrap();
        let b = map(&example(), &t).unwrap();
        let e = b.records.into_iter().next().unwrap().unwrap();
        assert_eq!(e.tenant_id, t);
        assert_eq!(e.event_time, NOW);
        assert_eq!(e.service.as_deref(), Some("my.service"));
        assert_eq!(e.severity, Severity::Info);
        assert_eq!(e.severity_text.as_deref(), Some("Information"));
        assert_eq!(e.attributes["otel.severity_number"], Value::Int(10));
        assert_eq!(
            e.trace_id.as_deref(),
            Some("5b8efff798038103d269b633813fc60c")
        );
        assert_eq!(e.span_id.as_deref(), Some("eee19b7ec3c1b174"));
        assert_eq!(e.body, Some(Value::from("Example log record")));
        assert_eq!(e.attributes["int.attribute"], Value::Int(10));
        assert_eq!(e.attributes["double.attribute"], Value::Float(637.704));
        assert_eq!(
            e.attributes["bytes.attribute"],
            Value::Bytes(b"hello".to_vec())
        );
        assert_eq!(
            e.attributes["array.attribute"],
            Value::List(vec!["many".into(), "values".into()])
        );
        assert!(matches!(e.attributes["map.attribute"], Value::Map(_)));
        assert_eq!(e.attributes["otel.event_name"], Value::from("my.event"));
        assert_eq!(e.attributes["otel.flags"], Value::Int(1));
        assert_eq!(e.attributes["otel.scope.name"], Value::from("my.library"));
        assert_eq!(e.attributes["otel.scope.version"], Value::from("1.0.0"));
        assert_eq!(e.resource_attributes["host.cpu"], Value::Int(8));
    }

    #[test]
    fn per_record_errors_and_defaults() {
        let t = TenantId::new("acme").unwrap();
        let req = json!({"resourceLogs": [{"scopeLogs": [{"logRecords": [
            {"body": {"stringValue": "no time"}, "traceId": "", "spanId": "0000000000000000"},
            {"traceId": "xyz"},
            {"observedTimeUnixNano": 1795170600000000000u64, "severityText": "WARN"},
            {"attributes": [{"key": "otel.flags", "value": {"intValue": 1}}], "flags": 1},
            {"attributes": [{"key": "a", "value": {"intValue": 1}}, {"key": "a", "value": {"intValue": 2}}]}
        ]}]}]});
        let b = map(&req, &t).unwrap();
        let r: Vec<_> = b.records;
        let first = r[0].as_ref().unwrap();
        assert_eq!(
            first.event_time, NOW,
            "absent timestamps fall back to ingest time"
        );
        assert_eq!(
            (first.trace_id.clone(), first.span_id.clone()),
            (None, None)
        );
        assert!(r[1].is_err(), "invalid traceId");
        let third = r[2].as_ref().unwrap();
        assert_eq!(third.event_time, NOW);
        assert_eq!(third.severity, Severity::Warn);
        assert!(r[3].is_err(), "collision with mapping key is rejected");
        assert!(r[4].is_err(), "duplicate attribute keys are rejected");
        // Envelope errors fail the request.
        assert!(map(&json!({"resourceLogs": 5}), &t).is_err());
        // Empty request is valid and yields nothing.
        assert!(map(&json!({}), &t).unwrap().records.is_empty());
    }

    #[test]
    fn copies_of_shared_fields_are_bounded() {
        let t = TenantId::new("acme").unwrap();
        let lim = Limits {
            max_event_bytes: 1000,
            ..Limits::default()
        };
        let x = "x".repeat(800);
        let attrs = json!([{"key": "k", "value": {"stringValue": x}}]);
        let map = |resource: &J, scope: &J, record: J, n: usize| {
            let req = json!({"resourceLogs": [{"resource": resource, "scopeLogs": [
                {"logRecords": []},
                {"scope": scope, "logRecords": vec![record; n]}]}]});
            events_from_json(req.to_string().as_bytes(), &t, NOW, &lim)
        };
        // Each record copies 800 bytes and some overhead; 1,024,000 are allowed.
        let none = json!({});
        for (resource, scope) in [
            (json!({"attributes": attrs}), none.clone()),
            (none.clone(), json!({"attributes": attrs})),
            (none.clone(), json!({"name": x})),
            (none.clone(), json!({"version": x})),
        ] {
            let ok = map(&resource, &scope, none.clone(), 1000).unwrap();
            assert!(ok.records.iter().all(Result::is_ok), "{scope}");
            let e = map(&resource, &scope, none.clone(), 1281).unwrap_err();
            assert_eq!(e.kind(), stratadb_common::ErrorKind::InvalidInput);
            assert!(e.to_string().contains("send fewer records"), "{e}");
        }
        // Rejected records cost a copy too.
        let resource = json!({"attributes": attrs});
        assert!(map(&resource, &none, json!({"traceId": "x"}), 1281).is_err());
    }

    #[test]
    fn base64() {
        assert_eq!(b64_decode("aGVsbG8gd29ybGQ=").unwrap(), b"hello world");
        assert_eq!(b64_decode("").unwrap(), b"");
        assert!(b64_decode("*").is_err());
    }
}
