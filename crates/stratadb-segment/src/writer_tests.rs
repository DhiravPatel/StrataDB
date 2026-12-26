//! The segment writer against the straightforward one it replaced (one pass
//! over the rows per column and per key), and rows held by column against
//! [`SegmentReader::read_rows`].
#![allow(clippy::disallowed_methods)] // tests read and patch files on purpose, bypassing the I/O engine

use super::*;
use proptest::prelude::*;
use stratadb_schema::codec::{encode_map, encode_value};

fn tenant() -> TenantId {
    TenantId::new("tenant-a").unwrap()
}

/// The previous implementation, kept as the definition of the file's bytes.
mod reference {
    use super::*;
    use std::collections::HashMap;

    type Rows<'a> = [(u64, u32, &'a Event)];

    fn map(e: &Event, resource: bool) -> &BTreeMap<String, Value> {
        match resource {
            true => &e.resource_attributes,
            false => &e.attributes,
        }
    }

    fn delta(rows: &Rows<'_>, f: impl Fn(&(u64, u32, &Event)) -> i64) -> (Encoding, Vec<u8>, u64) {
        let mut e = Encoder::new();
        let mut prev = 0i64;
        for r in rows {
            let v = f(r);
            e.put_ivarint(v.wrapping_sub(prev));
            prev = v;
        }
        (Encoding::DeltaVarint, e.into_inner(), 0)
    }

    fn opt_str(rows: &Rows<'_>, f: impl Fn(&Event) -> &Option<String>) -> (Encoding, Vec<u8>, u64) {
        let mut e = Encoder::new();
        let mut missing = 0;
        for (_, _, ev) in rows {
            match f(ev) {
                None => {
                    e.put_uvarint(0);
                    missing += 1;
                }
                Some(s) => {
                    e.put_uvarint(s.len() as u64 + 1);
                    e.put_raw(s.as_bytes());
                }
            }
        }
        (Encoding::OptStr, e.into_inner(), missing)
    }

    fn dict_str(
        rows: &Rows<'_>,
        f: impl Fn(&Event) -> &Option<String>,
    ) -> (Encoding, Vec<u8>, u64) {
        let mut dict: Vec<&str> = Vec::new();
        let mut codes: HashMap<&str, u64> = HashMap::new();
        let mut per_row = Vec::new();
        let mut missing = 0;
        for (_, _, ev) in rows {
            match f(ev) {
                None => {
                    per_row.push(0);
                    missing += 1;
                }
                Some(s) => {
                    let next = dict.len() as u64 + 1;
                    per_row.push(*codes.entry(s.as_str()).or_insert_with(|| {
                        dict.push(s.as_str());
                        next
                    }));
                }
            }
        }
        let mut e = Encoder::new();
        e.put_uvarint(dict.len() as u64);
        for s in &dict {
            e.put_str(s);
        }
        for c in per_row {
            e.put_uvarint(c);
        }
        (Encoding::DictStr, e.into_inner(), missing)
    }

    fn map_excluding(
        rows: &Rows<'_>,
        resource: bool,
        exclude: &BTreeSet<String>,
    ) -> (Encoding, Vec<u8>, u64) {
        let mut e = Encoder::new();
        let mut missing = 0;
        for (_, _, ev) in rows {
            let m: BTreeMap<String, Value> = map(ev, resource)
                .iter()
                .filter(|(k, _)| !exclude.contains(*k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            missing += u64::from(m.is_empty());
            encode_map(&mut e, &m);
        }
        (Encoding::Map, e.into_inner(), missing)
    }

    fn opt_value<'a>(values: impl Iterator<Item = Option<&'a Value>>) -> (Encoding, Vec<u8>, u64) {
        let mut e = Encoder::new();
        let mut missing = 0;
        for v in values {
            match v {
                None => {
                    e.put_u8(0);
                    missing += 1;
                }
                Some(v) => {
                    e.put_u8(1);
                    encode_value(&mut e, v);
                }
            }
        }
        (Encoding::OptValue, e.into_inner(), missing)
    }

    fn hot(rows: &Rows<'_>, resource: bool, opts: &WriteOptions) -> BTreeSet<String> {
        if !opts.shred {
            return BTreeSet::new();
        }
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (_, _, ev) in rows {
            for k in map(ev, resource).keys() {
                *counts.entry(k.as_str()).or_insert(0) += 1;
            }
        }
        let mut v: Vec<(&str, usize)> = counts
            .into_iter()
            .filter(|(_, c)| c * SHRED_MIN_FRACTION_DIV >= rows.len())
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        v.into_iter()
            .take(MAX_SHREDDED_PER_SCOPE)
            .map(|(k, _)| k.to_owned())
            .collect()
    }

    fn key_set(rows: &Rows<'_>, resource: bool) -> KeySet {
        let mut keys = BTreeSet::new();
        for (_, _, ev) in rows {
            if keys.len() <= MAX_TRACKED_KEYS {
                keys.extend(map(ev, resource).keys().cloned());
            }
        }
        if keys.len() > MAX_TRACKED_KEYS {
            KeySet::Overflow
        } else {
            KeySet::Exact(keys)
        }
    }

    pub(super) fn segment(rows: &Rows<'_>, opts: &WriteOptions) -> Vec<u8> {
        let mut rows = rows.to_vec();
        rows.sort_by_key(|(seq, idx, e)| (e.event_time, *seq, *idx));
        let rows = rows.as_slice();
        let mut body = Encoder::new();
        body.put_raw(&MAGIC);
        body.put_u16(FORMAT_VERSION);
        body.put_u16(0);
        body.put_u32(0);
        let mut put = |raw: Vec<u8>| {
            let raw_len = raw.len() as u64;
            let mut stored = (compression::NONE, raw);
            if opts.compress {
                let c = lz4_flex::block::compress(&stored.1);
                if c.len() + stored.1.len() / 8 <= stored.1.len() {
                    stored = (compression::LZ4, c);
                }
            }
            let offset = body.len() as u64;
            body.put_raw(&stored.1);
            let len = stored.1.len() as u64;
            (offset, len, crc32c(&stored.1), stored.0, raw_len)
        };
        let hot = [hot(rows, false, opts), hot(rows, true, opts)];
        let mut columns = Vec::new();
        for id in ColumnId::ALL {
            let (encoding, raw, missing) = match id {
                ColumnId::EventTime => delta(rows, |r| r.2.event_time),
                ColumnId::IngestTime => delta(rows, |r| r.2.ingest_time),
                ColumnId::Seq => delta(rows, |r| r.0 as i64),
                ColumnId::Idx => delta(rows, |r| i64::from(r.1)),
                ColumnId::SchemaVersion => delta(rows, |r| i64::from(r.2.schema_version)),
                ColumnId::Severity => (
                    Encoding::RawU8,
                    rows.iter().map(|r| r.2.severity.as_u8()).collect(),
                    0,
                ),
                ColumnId::Service => dict_str(rows, |e| &e.service),
                ColumnId::SeverityText => dict_str(rows, |e| &e.severity_text),
                ColumnId::TraceId => opt_str(rows, |e| &e.trace_id),
                ColumnId::SpanId => opt_str(rows, |e| &e.span_id),
                ColumnId::EventId => opt_str(rows, |e| &e.event_id),
                ColumnId::Body => opt_value(rows.iter().map(|r| r.2.body.as_ref())),
                ColumnId::Attributes => map_excluding(rows, false, &hot[0]),
                ColumnId::ResourceAttributes => map_excluding(rows, true, &hot[1]),
            };
            let (offset, len, crc, compression, raw_len) = put(raw);
            columns.push(ColumnMeta {
                id,
                encoding,
                offset,
                len,
                crc,
                missing,
                compression,
                raw_len,
            });
        }
        let mut shredded = Vec::new();
        for (scope, keys) in [Scope::Attributes, Scope::Resource].into_iter().zip(&hot) {
            for key in keys {
                let resource = scope == Scope::Resource;
                let (_, raw, missing) = opt_value(rows.iter().map(|r| map(r.2, resource).get(key)));
                let (offset, len, crc, compression, raw_len) = put(raw);
                shredded.push(ShreddedColumn {
                    scope,
                    key: key.clone(),
                    offset,
                    len,
                    crc,
                    missing,
                    compression,
                    raw_len,
                });
            }
        }
        let mut severity_counts = BTreeMap::new();
        for r in rows {
            *severity_counts.entry(r.2.severity.as_u8()).or_insert(0) += 1;
        }
        let times = || rows.iter().map(|r| r.2.event_time);
        let versions = || rows.iter().map(|r| r.2.schema_version);
        let footer = encode_footer(&Footer {
            segment_id: 7,
            tenant_id: tenant(),
            row_count: rows.len() as u64,
            min_event_time: times().min().unwrap(),
            max_event_time: times().max().unwrap(),
            min_seq: rows.iter().map(|r| r.0).min().unwrap(),
            max_seq: rows.iter().map(|r| r.0).max().unwrap(),
            min_schema_version: versions().min().unwrap(),
            max_schema_version: versions().max().unwrap(),
            created_ms: 123,
            columns,
            shredded,
            attribute_keys: key_set(rows, false),
            resource_keys: key_set(rows, true),
            severity_counts,
            extensions: vec![],
        });
        body.put_raw(&footer);
        body.put_u32(footer.len() as u32);
        body.put_u32(crc32c(&footer));
        body.put_raw(&MAGIC);
        body.into_inner()
    }
}

/// Write `rows` and require the bytes of the reference implementation, for
/// every combination of options. Returns the default options' segment.
fn check(rows: &[(u64, u32, &Event)]) -> WrittenSegment {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.sseg");
    let mut last = None;
    for (compress, shred) in [(false, false), (true, false), (false, true), (true, true)] {
        let opts = WriteOptions { compress, shred };
        let mut refs: Vec<RowRef<'_>> = rows
            .iter()
            .map(|(seq, idx, e)| RowRef {
                seq: *seq,
                idx: *idx,
                event: (*e).into(),
            })
            .collect();
        let w = write_segment_opts(&path, 7, &tenant(), &mut refs, 123, vec![], &opts).unwrap();
        assert!(
            std::fs::read(&path).unwrap() == reference::segment(rows, &opts),
            "bytes differ (compress {compress}, shred {shred})"
        );
        let r = SegmentReader::open(&path).unwrap();
        assert_eq!(
            owned(&SegmentRows::read(&r).unwrap()),
            r.read_rows().unwrap()
        );
        last = Some(w);
    }
    last.unwrap()
}

fn owned(rows: &SegmentRows) -> Vec<StoredRow> {
    rows.iter()
        .map(|r| {
            let e = r.event;
            StoredRow {
                seq: r.seq,
                idx: r.idx,
                event: Event {
                    event_time: e.event_time,
                    ingest_time: e.ingest_time,
                    tenant_id: e.tenant_id.clone(),
                    service: e.service.map(str::to_owned),
                    severity: e.severity,
                    severity_text: e.severity_text.map(str::to_owned),
                    body: e.body.cloned(),
                    trace_id: e.trace_id.map(str::to_owned),
                    span_id: e.span_id.map(str::to_owned),
                    event_id: e.event_id.map(str::to_owned),
                    attributes: e.attributes.clone(),
                    resource_attributes: e.resource_attributes.clone(),
                    schema_version: e.schema_version,
                },
            }
        })
        .collect()
}

fn numbered(events: &[Event]) -> Vec<(u64, u32, &Event)> {
    events
        .iter()
        .enumerate()
        .map(|(i, e)| (1 + i as u64 / 5, (i % 5) as u32, e))
        .collect()
}

fn arb_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::Int),
        any::<u64>().prop_map(Value::UInt),
        (-1e300f64..1e300).prop_map(Value::Float),
        ".{0,12}".prop_map(Value::String),
        proptest::collection::vec(any::<u8>(), 0..8).prop_map(Value::Bytes),
        any::<i64>().prop_map(Value::Timestamp),
    ];
    leaf.prop_recursive(2, 8, 3, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..3).prop_map(Value::List),
            proptest::collection::btree_map("[a-c]{0,2}", inner, 0..3).prop_map(Value::Map),
        ]
    })
}

prop_compose! {
    fn arb_event()(
        // Few distinct times, so that ties and unsorted input are common.
        event_time in prop_oneof![0i64..20, any::<i64>()],
        ingest_time in any::<i64>(),
        sev in prop::sample::select(vec![0u8, 1, 5, 9, 13, 17, 21]),
        service in proptest::option::of("[a-e]{0,2}"),
        severity_text in proptest::option::of(prop::sample::select(vec!["info", "warn", ""])),
        body in proptest::option::of(arb_value()),
        trace_id in proptest::option::of("[0-9a-f]{32}"),
        span_id in proptest::option::of("[0-9a-f]{0,16}"),
        event_id in proptest::option::of(".{0,10}"),
        attributes in proptest::collection::btree_map("[a-d]{0,2}", arb_value(), 0..7),
        resource_attributes in proptest::collection::btree_map("[a-c]", arb_value(), 0..3),
        schema_version in 0u32..4,
    ) -> Event {
        Event {
            event_time, ingest_time, tenant_id: tenant(),
            service, severity: Severity::from_u8(sev).unwrap(),
            severity_text: severity_text.map(str::to_owned),
            body, trace_id, span_id, event_id, attributes, resource_attributes, schema_version,
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn segments_are_bit_identical_to_the_reference(
        events in proptest::collection::vec(arb_event(), 1..60),
        // Repeated (seq, idx) pairs: equal sort keys keep their order.
        ids in proptest::collection::vec((0u64..6, 0u32..3), 60),
    ) {
        let rows: Vec<_> = events.iter().zip(ids).map(|(e, (seq, idx))| (seq, idx, e)).collect();
        check(&rows);
    }
}

fn plain(i: i64) -> Event {
    Event::new(tenant(), i, i)
}

/// Which keys get a column of their own depends on how many of all rows have
/// them, wherever those rows are.
#[test]
fn shredded_keys_are_those_in_a_tenth_of_the_rows() {
    let events: Vec<Event> = (0..5000)
        .map(|i| {
            let mut e = plain(i);
            let mut put = |k: &str| e.attributes.insert(k.to_owned(), Value::Int(i));
            if i % 5 == 0 && i % 25 != 0 {
                put("in 16 %");
            }
            if i % 5 == 0 && i < 1500 {
                put("in 6 %");
            }
            if i % 5 != 0 && i % 2 == 0 {
                put("in 40 %");
            }
            if i < 500 {
                put("at the limit"); // exactly 1/10
            }
            if (1..500).contains(&i) {
                put("below the limit");
            }
            if i % 7 == 0 {
                e.resource_attributes.insert("host".into(), Value::Null);
            }
            e
        })
        .collect();
    let w = check(&numbered(&events));
    let keys: Vec<&str> = w.footer.shredded.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, ["at the limit", "in 16 %", "in 40 %", "host"]);
}

#[test]
fn many_keys_services_and_shredded_columns() {
    let mut events: Vec<Event> = (0..300)
        .map(|i| {
            let mut e = plain(i);
            // More than MAX_SHREDDED_PER_SCOPE keys are frequent enough.
            for k in 0..80 {
                if (i + k) % (2 + k % 3) == 0 {
                    e.attributes.insert(format!("hot{k}"), Value::Int(k));
                }
            }
            // More distinct values than the dictionary scans one by one.
            e.service = Some(format!("svc{}", i % 40));
            e.severity_text = (i % 3 != 0).then(|| format!("text{}", i % 17));
            e
        })
        .collect();
    let w = check(&numbered(&events));
    assert_eq!(w.footer.shredded.len(), MAX_SHREDDED_PER_SCOPE);
    // Distinct keys up to and beyond what the footer tracks.
    let have = match &w.footer.attribute_keys {
        KeySet::Exact(s) => s.len(),
        KeySet::Overflow => panic!("overflow"),
    };
    for k in have..MAX_TRACKED_KEYS {
        events[k % 300]
            .attributes
            .insert(format!("rare{k}"), Value::Null);
    }
    let w = check(&numbered(&events));
    assert!(matches!(&w.footer.attribute_keys, KeySet::Exact(s) if s.len() == MAX_TRACKED_KEYS));
    events[299]
        .attributes
        .insert("one too many".into(), Value::Null);
    let w = check(&numbered(&events));
    assert_eq!(w.footer.attribute_keys, KeySet::Overflow);
    assert!(matches!(w.footer.resource_keys, KeySet::Exact(_)));
}

/// Damage that checksums do not show (they are recomputed here) is rejected
/// by the column-held rows exactly when `read_rows` rejects it.
#[test]
fn column_held_rows_validate_like_read_rows() {
    let dir = tempfile::tempdir().unwrap();
    let events: Vec<Event> = (0..12)
        .map(|i| {
            let mut e = plain(i);
            e.service = Some(["api", "db"][i as usize % 2].to_owned());
            e.trace_id = (i % 3 != 0).then(|| format!("{i:x}é"));
            e.body = (i % 4 != 0).then(|| Value::from("b"));
            e.attributes.insert("n".into(), Value::Int(i));
            if i == 3 {
                e.attributes.insert("m".into(), Value::Bool(true));
            }
            e.resource_attributes.insert("h".into(), Value::from("x"));
            e
        })
        .collect();
    let mut rows: Vec<RowRef<'_>> = events
        .iter()
        .enumerate()
        .map(|(i, e)| RowRef {
            seq: 1 + i as u64,
            idx: 0,
            event: e.into(),
        })
        .collect();
    let path = dir.path().join("s.sseg");
    let opts = WriteOptions {
        compress: false,
        shred: true,
    };
    let w = write_segment_opts(&path, 1, &tenant(), &mut rows, 1, vec![], &opts).unwrap();
    let good = std::fs::read(&path).unwrap();
    let chunks: Vec<(usize, usize)> = w
        .footer
        .columns
        .iter()
        .map(|c| (c.offset, c.len))
        .chain(w.footer.shredded.iter().map(|c| (c.offset, c.len)))
        .map(|(o, l)| (o as usize, l as usize))
        .collect();
    let (mut accepted, mut rejected) = (0, 0);
    for (n, (off, len)) in chunks.iter().copied().enumerate() {
        for at in off..off + len {
            for flip in [0x01u8, 0x02, 0x7f, 0x80, 0xff] {
                let mut bytes = good[..chunks.iter().map(|(o, l)| o + l).max().unwrap()].to_vec();
                bytes[at] ^= flip;
                let mut f = w.footer.clone();
                let crc = crc32c(&bytes[off..off + len]);
                match n.checked_sub(f.columns.len()) {
                    None => f.columns[n].crc = crc,
                    Some(s) => f.shredded[s].crc = crc,
                }
                let fb = encode_footer(&f);
                bytes.extend_from_slice(&fb);
                bytes.extend_from_slice(&(fb.len() as u32).to_le_bytes());
                bytes.extend_from_slice(&crc32c(&fb).to_le_bytes());
                bytes.extend_from_slice(&MAGIC);
                std::fs::write(&path, &bytes).unwrap();
                let r = SegmentReader::open(&path).unwrap();
                match (SegmentRows::read(&r), r.read_rows()) {
                    (Ok(a), Ok(b)) => {
                        assert_eq!(owned(&a), b, "byte {at} ^ {flip:#x}");
                        accepted += 1;
                    }
                    (Err(a), Err(b)) => {
                        assert_eq!(a.kind(), b.kind(), "{a} / {b}");
                        rejected += 1;
                    }
                    (a, b) => panic!(
                        "byte {at} ^ {flip:#x}: {:?} but read_rows {:?}",
                        a.err(),
                        b.err()
                    ),
                }
            }
        }
    }
    assert!(accepted > 100 && rejected > 100, "{accepted} {rejected}");
}
