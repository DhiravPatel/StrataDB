//! The mappings of payloads ask for memory before they take it (ADR-0073).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;

use serde_json::json;
use stratadb_common::{Error, ErrorKind, Result, TenantId};
use stratadb_schema::budget::MemoryBudget;
use stratadb_schema::{json as events_json, otlp, otlp_proto, Event, Limits, Value};

const NOW: i64 = 1_795_170_600_000_000_000;

/// Grants up to `most` bytes, `ahead` of what is asked.
struct Budget {
    most: usize,
    ahead: usize,
    held: usize,
    peak: usize,
}

impl Budget {
    fn new(most: usize, ahead: usize) -> Self {
        Self {
            most,
            ahead,
            held: 0,
            peak: 0,
        }
    }
}

impl MemoryBudget for Budget {
    fn hold(&mut self, bytes: usize) -> Result<usize> {
        if bytes > self.most {
            return Err(Error::resource_exhausted("no more for you"));
        }
        self.held = bytes;
        self.peak = self.peak.max(bytes);
        Ok((bytes + self.ahead).min(self.most))
    }
}

/// The four mappings. The records, or why there are none.
fn map(kind: &str, payload: &[u8], b: &mut Budget) -> Result<Vec<Result<Event>>> {
    let t = &TenantId::new("t").unwrap();
    let lim = &Limits::default();
    let text = std::str::from_utf8(payload);
    Ok(match kind {
        "ndjson" => events_json::events_from_ndjson_within(text.unwrap(), t, NOW, lim, b).collect(),
        "document" => {
            events_json::events_from_document_within(text.unwrap(), t, NOW, lim, b)?.collect()
        }
        "otlp" => otlp::events_from_json_within(payload, t, NOW, lim, b)?.records,
        "proto" => otlp_proto::events_from_protobuf_within(payload, t, NOW, lim, b)?.records,
        _ => unreachable!(),
    })
}

/// A protobuf field with a length.
fn field(n: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![n << 3 | 2];
    let mut len = content.len();
    while len >= 0x80 {
        out.push(len as u8 | 0x80);
        len >>= 7;
    }
    out.push(len as u8);
    out.extend_from_slice(content);
    out
}

/// `n` empty records under a resource with an attribute of `size` bytes, as
/// JSON and as protobuf.
fn wide(size: usize, n: usize) -> [(&'static str, Vec<u8>); 2] {
    let s = "x".repeat(size);
    let attributes = json!([{"key": "k", "value": {"stringValue": s}}]);
    let j = json!({"resourceLogs": [{"resource": {"attributes": attributes},
                   "scopeLogs": [{"logRecords": vec![json!({}); n]}]}]});
    let value = field(2, &field(1, s.as_bytes()));
    let resource = field(1, &field(1, &[field(1, b"k"), value].concat()));
    let scope_logs = field(2, &field(2, &[]).repeat(n));
    let p = field(1, &[resource, scope_logs].concat());
    [("otlp", j.to_string().into_bytes()), ("proto", p)]
}

/// Whatever makes a payload grow (copies, small events, small values, empty
/// records), it is refused at the limit and not after it.
#[test]
fn a_mapping_ends_before_it_takes_more_than_it_is_granted() {
    const MOST: usize = 1 << 20;
    let mut cases = vec![
        ("ndjson", "{}\n".repeat(20_000).into_bytes()),
        (
            "ndjson",
            format!("[{}0]\n", "0,".repeat(60_000)).into_bytes(),
        ),
        (
            "document",
            format!("[{}{{}}]", "{},".repeat(20_000)).into_bytes(),
        ),
        (
            "document",
            format!("[[{}0]]", "0,".repeat(60_000)).into_bytes(),
        ),
    ];
    cases.extend(wide(20_000, 100));
    cases.extend(wide(1, 10_000));
    for (kind, payload) in &cases {
        assert!(payload.len() < MOST / 4);
        for ahead in [0, 1000] {
            let mut b = Budget::new(MOST, ahead);
            // The refusal is the only or the last item, not one of a record.
            let e = match map(kind, payload, &mut b) {
                Err(e) => e,
                Ok(mut r) => {
                    let last = r.pop().unwrap().unwrap_err();
                    assert!(r.iter().all(Result::is_ok), "{kind}");
                    assert!(r.len() * std::mem::size_of::<Event>() <= MOST, "{kind}");
                    last
                }
            };
            assert_eq!(e.kind(), ErrorKind::ResourceExhausted, "{kind}: {e}");
            assert!(e.to_string().contains("no more for you"), "{kind}: {e}");
            // It was busy with something that did not fit beside the rest.
            assert!((MOST / 4..=MOST).contains(&b.peak), "{kind}: {}", b.peak);
        }
        // With enough of it, nothing is refused.
        let mut b = Budget::new(usize::MAX, 0);
        let r = map(kind, payload, &mut b).unwrap();
        assert!(!r.is_empty() && b.peak > MOST, "{kind}: {}", b.peak);
    }
}

/// Heap of an event, counted by hand.
fn heap(e: &Event) -> usize {
    fn value(v: &Value) -> usize {
        match v {
            Value::String(s) => s.capacity(),
            Value::Bytes(b) => b.capacity(),
            Value::List(l) => {
                l.capacity() * std::mem::size_of::<Value>() + l.iter().map(value).sum::<usize>()
            }
            Value::Map(m) => map(m),
            _ => 0,
        }
    }
    fn map(m: &BTreeMap<String, Value>) -> usize {
        // Full nodes; there may be twice as many.
        let entry = std::mem::size_of::<String>() + std::mem::size_of::<Value>();
        m.len().div_ceil(11) * 11 * entry
            + m.iter()
                .map(|(k, v)| k.capacity() + value(v))
                .sum::<usize>()
    }
    let strings = [
        &e.service,
        &e.severity_text,
        &e.trace_id,
        &e.span_id,
        &e.event_id,
    ];
    strings
        .into_iter()
        .flatten()
        .map(String::capacity)
        .sum::<usize>()
        + e.body.as_ref().map_or(0, value)
        + map(&e.attributes)
        + map(&e.resource_attributes)
}

/// At the end the mapping holds what the events take, and no less than the
/// memtable will charge for them, so that a commit needs no more memory.
#[test]
fn what_is_held_at_the_end_covers_the_events() {
    let event = |i: usize| {
        let attributes: BTreeMap<String, usize> = (0..i % 40)
            .map(|k| (format!("attribute.{k}"), i * k))
            .collect();
        json!({"service": "checkout", "severity": "warn", "body": "y".repeat(i * 7 % 300),
               "trace_id": format!("{i:032x}"), "span_id": format!("{:016x}", i + 1),
               "attributes": attributes, "list": vec![i; i % 9], "x": {"y": {"z": i}, "n": null},
               "resource": {"host": "h", "zone": "z"}})
    };
    let docs: Vec<_> = (0..300).map(event).collect();
    let lines: String = docs.iter().map(|d| format!("{d}\n")).collect();
    let record = |i: usize| {
        let attributes: Vec<_> = (0..i % 30)
            .map(|k| json!({"key": format!("attribute.{k}"), "value": {"intValue": k}}))
            .collect();
        json!({"timeUnixNano": "1795170600000000000", "severityNumber": 10, "flags": 1,
               "traceId": format!("{i:032x}"), "attributes": attributes,
               "body": {"kvlistValue": {"values": [{"key": "a", "value": {"arrayValue":
                   {"values": vec![json!({"boolValue": true}); i % 7]}}}]}}})
    };
    let resource = json!({"attributes": [
        {"key": "service.name", "value": {"stringValue": "checkout"}},
        {"key": "host", "value": {"stringValue": "h".repeat(100)}}]});
    let scope = json!({"name": "lib", "version": "1", "attributes": [
        {"key": "s", "value": {"doubleValue": 0.5}}]});
    let records: Vec<_> = (0..300).map(record).collect();
    let logs = json!({"resourceLogs": [{"resource": resource, "scopeLogs": [
        {"scope": scope, "logRecords": records}, {"logRecords": [{}, {"traceId": "bad"}]}]}]});
    let mut cases = vec![
        ("ndjson", lines.into_bytes()),
        ("document", json!(docs).to_string().into_bytes()),
        ("otlp", logs.to_string().into_bytes()),
    ];
    cases.extend(wide(5000, 50));
    cases.extend(wide(0, 1));
    for (kind, payload) in cases {
        let mut b = Budget::new(usize::MAX, 0);
        let events: Vec<Event> = map(kind, &payload, &mut b)
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        let takes: usize = events
            .iter()
            .map(|e| std::mem::size_of::<Event>() + heap(e))
            .sum();
        let charged: usize = events.iter().map(|e| e.approx_size() + 24).sum();
        assert!(b.held >= takes, "{kind}: {} < {takes}", b.held);
        assert!(b.held >= charged, "{kind}: {} < {charged}", b.held);
        assert!(b.peak >= b.held, "{kind}");
        // Not wildly more either: a budget is not refused without need.
        assert!(b.held <= 4 * takes + payload.len(), "{kind}: {}", b.held);
    }
}
