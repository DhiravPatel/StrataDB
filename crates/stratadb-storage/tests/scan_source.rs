//! The storage scan seam (spec STRATA-ARCH-01-003): segments and memtable
//! chunks serve the same columns through `ScanSource`, and a source re-checks
//! tenant ownership on every read.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;

use stratadb_common::{ErrorKind, TenantId};
use stratadb_schema::column::{ColumnData, ColumnId, Scope, StrColumn};
use stratadb_schema::{Event, Value};
use stratadb_storage::memtable::COLUMN_PART_ROWS;
use stratadb_storage::scan::ReadHint;
use stratadb_storage::{
    ColumnBatch, ColumnRequest, Durability, Engine, EngineOptions, Pruning, ScanSource,
};

fn tenant(name: &str) -> TenantId {
    TenantId::new(name).unwrap()
}

fn events(t: &TenantId, n: i64) -> Vec<Event> {
    (0..n)
        .map(|j| {
            let mut ev = Event::new(t.clone(), 1_795_170_600_000_000_000 + j, 1);
            ev.service = Some(format!("svc{}", j % 3));
            ev.attributes
                .insert("region".into(), Value::String(format!("r{}", j % 2)));
            ev
        })
        .collect()
}

fn engine(dir: &std::path::Path) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    Engine::open(o).unwrap()
}

#[test]
fn segments_and_memtable_serve_identical_columns() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let a = tenant("a");
    e.write_batch(&a, events(&a, 50)).unwrap();
    // Same rows, held in the memtable only.
    let mem_dir = tempfile::tempdir().unwrap();
    let mem = engine(mem_dir.path());
    mem.write_batch(&a, events(&a, 50)).unwrap();
    e.flush().unwrap();

    let none = BTreeSet::new();
    let keys = BTreeSet::from(["region".to_owned()]);
    let cols = [ColumnId::EventTime, ColumnId::Service, ColumnId::Attributes];
    let req = |projection| ColumnRequest {
        columns: &cols,
        attr_keys: &keys,
        whole_attributes: false,
        resource_keys: &none,
        whole_resource: false,
        raw_attr_keys: &none,
        raw_resource_keys: &none,
        projection,
    };

    let snap = e.snapshot(&a);
    let srcs = snap.sources();
    assert_eq!(srcs.len(), 1);
    assert!(srcs[0].owned_by(&a));
    assert_eq!(srcs[0].rows(), 50);
    let seg = srcs[0].read(&a, &req(true)).unwrap();
    assert_eq!(seg.rows, 50);
    assert!(seg.bytes_read > 0);
    // A key-only scope is served per key, not as whole maps.
    assert!(!seg.columns.contains_key(&ColumnId::Attributes));
    let region = &seg.keys[&(Scope::Attributes, "region".to_owned())];

    let msnap = mem.snapshot(&a);
    let chunks: Vec<_> = msnap.memory_chunks(4096).collect();
    assert_eq!(chunks.len(), 1);
    let m = chunks[0].read(&a, &req(true)).unwrap();
    assert_eq!(m.rows, 50);
    assert_eq!(
        m.columns[&ColumnId::EventTime],
        seg.columns[&ColumnId::EventTime]
    );
    assert_eq!(
        m.columns[&ColumnId::Service],
        seg.columns[&ColumnId::Service]
    );
    // The memtable too serves the key alone, not whole maps.
    assert!(!m.columns.contains_key(&ColumnId::Attributes));
    assert_eq!(&m.keys, &seg.keys);
    assert_eq!(m.keys[&(Scope::Attributes, "region".to_owned())], *region);
    assert_eq!(chunks[0].event_time_range(), srcs[0].event_time_range());
}

/// Rows of varied shape, `n` of them from row `from` on.
fn varied(t: &TenantId, from: usize, n: usize) -> Vec<Event> {
    use stratadb_schema::Severity;
    (from..from + n)
        .map(|i| {
            let mut e = Event::new(t.clone(), 1_000 + (i * 7919 % 1000) as i64, i as i64);
            e.severity = [Severity::Info, Severity::Warn, Severity::Error][i % 3];
            e.service = (i % 5 != 0).then(|| format!("svc{}", i % 4));
            // Few distinct values in some batches, many in others.
            e.severity_text = (i % 2 == 0).then(|| format!("text {}", i % (1 + from % 200)));
            e.trace_id = (i % 3 == 0).then(|| format!("{i:032x}"));
            e.span_id = (i % 4 == 0).then(String::new);
            e.event_id = Some(i.to_string());
            e.body = (i % 6 != 0).then(|| Value::String(format!("message {i}")));
            e.schema_version = i as u32 % 3;
            if i % 2 == 0 {
                e.attributes.insert("k".into(), Value::Int(i as i64));
            }
            e.attributes
                .insert("s".into(), Value::String(format!("value {i}")));
            e.attributes.insert("null".into(), Value::Null);
            e.resource_attributes
                .insert("host".into(), Value::String(format!("h{}", i % 9)));
            e
        })
        .collect()
}

/// Whatever the batch sizes and the window size, a memtable window returns
/// exactly its rows' values, per key or as whole maps, and is charged for
/// what it copies: nothing for columns shared with the memtable.
#[test]
fn memtable_windows_return_their_rows() {
    let none = BTreeSet::new();
    let attr_keys: BTreeSet<String> = ["k", "null", "absent"].map(String::from).into();
    let resource_keys = BTreeSet::from(["host".to_owned()]);
    let t = tenant("a");
    let mut shared_windows = 0;
    for sizes in [
        &[1usize, 1, 1, 60, 2, 40, 30, 3][..],
        &[63, 1, 64, 127, 129, 1000],
        &[9000, 5, 5, 1000],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        let mut rows: Vec<(u64, usize, Event)> = Vec::new();
        for n in sizes {
            let evs = varied(&t, rows.len(), *n);
            let seq = e.write_batch(&t, evs.clone()).unwrap().commit_seq;
            rows.extend(evs.into_iter().enumerate().map(|(i, e)| (seq, i, e)));
        }
        let snap = e.snapshot(&t);
        for max in [5, 1000, 4096] {
            for whole in [false, true] {
                let mut at = 0;
                for w in snap.memory_chunks(max) {
                    let n = w.rows() as usize;
                    assert!(n <= max);
                    let want = &rows[at..at + n];
                    at += n;
                    let req = ColumnRequest {
                        columns: &ColumnId::ALL,
                        attr_keys: &attr_keys,
                        whole_attributes: whole,
                        resource_keys: &resource_keys,
                        whole_resource: whole,
                        raw_attr_keys: &none,
                        raw_resource_keys: &none,
                        projection: false,
                    };
                    let b = w.read(&t, &req).unwrap();
                    assert_eq!(b.rows, n);
                    check_batch(&b, want, &attr_keys, &resource_keys);
                    let times = || want.iter().map(|r| r.2.event_time);
                    let range = (times().min().unwrap(), times().max().unwrap());
                    assert_eq!(w.event_time_range(), range);
                    let seqs = (want[0].0, want[n - 1].0);
                    assert_eq!(w.seq_range(), seqs);

                    let shared = matches!(
                        (&b.columns[&ColumnId::Body], &w.read(&t, &req).unwrap().columns[&ColumnId::Body]),
                        (ColumnData::Values(x), ColumnData::Values(y)) if std::sync::Arc::ptr_eq(x, y)
                    );
                    let cost = |columns: &[ColumnId]| {
                        w.estimated_read_bytes(&ColumnRequest { columns, ..req })
                    };
                    let keys = if shared || whole { 0 } else { cost(&[]) };
                    assert_eq!(cost(&[]), keys);
                    let copied = |id| cost(&[id]) - keys;
                    assert_eq!(copied(ColumnId::Seq), 8 * n as u64);
                    let text = |f: fn(&Event) -> &Option<String>| {
                        want.iter()
                            .filter_map(|r| f(&r.2).as_ref())
                            .map(String::len)
                            .sum::<usize>() as u64
                    };
                    let slots = n as u64 * std::mem::size_of::<Option<String>>() as u64;
                    assert_eq!(copied(ColumnId::TraceId), slots + text(|e| &e.trace_id));
                    if shared {
                        shared_windows += 1;
                        assert!(n >= COLUMN_PART_ROWS, "not worth a window");
                        for id in [
                            ColumnId::EventTime,
                            ColumnId::Severity,
                            ColumnId::Service,
                            ColumnId::Body,
                            ColumnId::Attributes,
                        ] {
                            assert_eq!(copied(id), 0, "{id:?}");
                        }
                    } else {
                        assert_eq!(copied(ColumnId::EventTime), 8 * n as u64);
                        assert_eq!(copied(ColumnId::Service), slots + text(|e| &e.service));
                        let size = |m: &std::collections::BTreeMap<String, Value>| {
                            m.iter()
                                .map(|(k, v)| k.len() + 32 + v.approx_size())
                                .sum::<usize>()
                        };
                        let maps = want
                            .iter()
                            .map(|r| 24 + size(&r.2.attributes))
                            .sum::<usize>() as u64;
                        assert_eq!(copied(ColumnId::Attributes), if whole { maps } else { 0 });
                        let value = |m: &std::collections::BTreeMap<String, Value>, k: &str| {
                            std::mem::size_of::<Option<Value>>()
                                + m.get(k).map_or(0, Value::approx_size)
                        };
                        if !whole {
                            let want: usize = want
                                .iter()
                                .map(|r| {
                                    attr_keys
                                        .iter()
                                        .map(|k| value(&r.2.attributes, k))
                                        .sum::<usize>()
                                        + value(&r.2.resource_attributes, "host")
                                })
                                .sum();
                            assert_eq!(keys, want as u64);
                        }
                    }
                }
                assert_eq!(at, rows.len());
            }
        }
    }
    assert!(shared_windows > 0);
}

fn check_batch(
    b: &ColumnBatch,
    want: &[(u64, usize, Event)],
    attr_keys: &BTreeSet<String>,
    resource_keys: &BTreeSet<String>,
) {
    let ints = |f: &dyn Fn(&(u64, usize, Event)) -> i64| {
        ColumnData::Ints(std::sync::Arc::new(want.iter().map(f).collect()))
    };
    let strs = |f: fn(&Event) -> &Option<String>| {
        ColumnData::Strs(StrColumn::from_options(want.iter().map(|r| f(&r.2).as_ref())).unwrap())
    };
    let maps = |f: fn(&Event) -> &std::collections::BTreeMap<String, Value>| {
        ColumnData::Maps(std::sync::Arc::new(
            want.iter().map(|r| f(&r.2).clone()).collect(),
        ))
    };
    for id in ColumnId::ALL {
        let (scope, keys, map) = match id {
            ColumnId::Attributes => (Scope::Attributes, attr_keys, maps(|e| &e.attributes)),
            ColumnId::ResourceAttributes => (
                Scope::Resource,
                resource_keys,
                maps(|e| &e.resource_attributes),
            ),
            _ => {
                let col = match id {
                    ColumnId::EventTime => ints(&|r| r.2.event_time),
                    ColumnId::IngestTime => ints(&|r| r.2.ingest_time),
                    ColumnId::Seq => ints(&|r| r.0 as i64),
                    ColumnId::Idx => ints(&|r| r.1 as i64),
                    ColumnId::SchemaVersion => ints(&|r| i64::from(r.2.schema_version)),
                    ColumnId::Severity => ColumnData::U8s(std::sync::Arc::new(
                        want.iter().map(|r| r.2.severity.as_u8()).collect(),
                    )),
                    ColumnId::Service => strs(|e| &e.service),
                    ColumnId::SeverityText => strs(|e| &e.severity_text),
                    ColumnId::TraceId => strs(|e| &e.trace_id),
                    ColumnId::SpanId => strs(|e| &e.span_id),
                    ColumnId::EventId => strs(|e| &e.event_id),
                    _ => ColumnData::Values(std::sync::Arc::new(
                        want.iter().map(|r| r.2.body.clone()).collect(),
                    )),
                };
                assert_eq!(b.columns[&id], col, "{id:?}");
                continue;
            }
        };
        // Whole maps, or each referenced key.
        match b.columns.get(&id) {
            Some(c) => assert_eq!(*c, map, "{id:?}"),
            None => {
                let ColumnData::Maps(m) = map else { continue };
                for k in keys {
                    let vals: Vec<Option<Value>> = m.iter().map(|m| m.get(k).cloned()).collect();
                    assert_eq!(b.keys[&(scope, k.clone())], vals, "{k}");
                }
            }
        }
    }
}

/// A window whose rows cannot match is pruned by its own parts even when its
/// chunk also holds rows that can.
#[test]
fn windows_are_pruned_by_their_own_rows() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let t = tenant("a");
    // The first batch fills the chunks up to one that holds all the others.
    let n = COLUMN_PART_ROWS + 100;
    e.write_batch(&t, events(&t, 64 * 63)).unwrap();
    for i in 0..3i64 {
        let mut evs = events(&t, n as i64);
        for ev in &mut evs {
            ev.event_time = 1_000 * i;
            if i == 1 {
                ev.severity = stratadb_schema::Severity::Error;
            }
        }
        e.write_batch(&t, evs).unwrap();
    }
    let snap = e.snapshot(&t);
    let kept = |p: &Pruning| -> usize {
        snap.memory_chunks(4096)
            .filter(|c| c.prune(p).is_none())
            .map(|c| c.rows() as usize)
            .sum()
    };
    assert_eq!(kept(&Pruning::default()), 64 * 63 + 3 * n);
    // Batch 1 only.
    let mut time = Pruning::default();
    (time.time_lo, time.time_hi) = (Some(500), Some(1_500));
    assert_eq!(kept(&time), n);
    let mut errors = Pruning::default();
    errors.severities = Some(BTreeSet::from([17]));
    assert_eq!(kept(&errors), n);
}

/// The same for a block that small batches filled: its statistics are those
/// of all of them.
#[test]
fn a_block_of_small_batches_is_pruned_by_its_own_rows() {
    use stratadb_schema::Severity::{Error, Info, Warn};
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let t = tenant("a");
    // The first batch fills the chunks up to one that holds all the others.
    e.write_batch(&t, events(&t, 64 * 63)).unwrap();
    let write = |n: usize, time: i64, severity| {
        let mut evs = events(&t, n as i64);
        for ev in &mut evs {
            (ev.event_time, ev.severity) = (time, severity);
        }
        e.write_batch(&t, evs).unwrap();
    };
    let times = [3_000, 1_000, 4_000, 2_000];
    for (time, severity) in times.into_iter().zip([Info, Error, Info, Info]) {
        write(1, time, severity);
    }
    write(COLUMN_PART_ROWS, 9_000, Warn);
    let snap = e.snapshot(&t);
    let windows: Vec<_> = snap.memory_chunks(4096).collect();
    let [.., small, large] = &windows[..] else {
        panic!("two windows behind the first batch");
    };
    assert_eq!((small.rows(), large.rows()), (4, COLUMN_PART_ROWS as u64));
    assert_eq!(small.event_time_range(), (1_000, 4_000));
    let kept = |time: Option<i64>, severity: Option<stratadb_schema::Severity>| {
        let mut p = Pruning::default();
        (p.time_lo, p.time_hi) = (time, time);
        p.severities = severity.map(|s| BTreeSet::from([s.as_u8()]));
        (small.prune(&p).is_none(), large.prune(&p).is_none())
    };
    for time in times {
        assert_eq!(kept(Some(time), None), (true, false), "{time}");
    }
    assert_eq!(kept(Some(9_000), None), (false, true));
    assert_eq!(kept(None, Some(Info)), (true, false));
    assert_eq!(kept(None, Some(Error)), (true, false));
    assert_eq!(kept(None, Some(Warn)), (false, true));
}

#[test]
fn a_source_refuses_reads_for_another_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let (a, b) = (tenant("a"), tenant("b"));
    e.write_batch(&a, events(&a, 10)).unwrap();
    e.flush().unwrap();
    e.write_batch(&a, events(&a, 5)).unwrap();
    let snap = e.snapshot(&a);
    let none = BTreeSet::new();
    let req = ColumnRequest {
        columns: &[ColumnId::EventTime],
        attr_keys: &none,
        whole_attributes: false,
        resource_keys: &none,
        whole_resource: false,
        raw_attr_keys: &none,
        raw_resource_keys: &none,
        projection: true,
    };
    let seg = &snap.sources()[0];
    assert!(!seg.owned_by(&b));
    assert_eq!(seg.read(&b, &req).unwrap_err().kind(), ErrorKind::Internal);
    let chunk = snap.memory_chunks(16).next().unwrap();
    assert!(!chunk.owned_by(&b));
    assert_eq!(
        chunk.read(&b, &req).unwrap_err().kind(),
        ErrorKind::Internal
    );
    assert_eq!(chunk.read(&a, &req).unwrap().rows, 5);
}

#[test]
fn read_estimates_scale_with_columns_and_agree_across_sources() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let a = tenant("a");
    // Batches too small for their columns to be shared: everything a query
    // requests is copied.
    for _ in 0..20 {
        e.write_batch(&a, events(&a, 50)).unwrap();
    }
    let mem_snap = e.snapshot(&a);
    let chunks: Vec<_> = mem_snap.memory_chunks(4096).collect();
    let none = BTreeSet::new();
    let req = |cols: &'static [ColumnId]| ColumnRequest {
        columns: cols,
        attr_keys: &none,
        whole_attributes: true,
        resource_keys: &none,
        whole_resource: false,
        raw_attr_keys: &none,
        raw_resource_keys: &none,
        projection: true,
    };
    let times: &[ColumnId] = &[ColumnId::EventTime];
    let wide: &[ColumnId] = &[ColumnId::EventTime, ColumnId::Service, ColumnId::Attributes];
    let est = |cols| {
        chunks
            .iter()
            .map(|c| c.estimated_read_bytes(&req(cols)))
            .sum::<u64>()
    };
    let m_times = est(times);
    let m_wide = est(wide);
    assert_eq!(m_times, 1000 * 8, "fixed-width: exactly the slots");
    assert!(m_wide > 4 * m_times, "{m_wide} vs {m_times}");
    drop(mem_snap);
    e.flush().unwrap();
    let snap = e.snapshot(&a);
    let seg = &snap.sources()[0];
    let s_times = seg.estimated_read_bytes(&req(times));
    let s_wide = seg.estimated_read_bytes(&req(wide));
    assert!((1000 * 8..=1000 * 8 * 3).contains(&s_times), "{s_times}");
    // Same rows: the estimates agree within a small factor.
    let ratio = s_wide as f64 / m_wide as f64;
    assert!(
        (0.5..=4.0).contains(&ratio),
        "segment {s_wide} vs memtable {m_wide}"
    );
}

/// A string column of a batch, whichever form it came in.
fn strings(b: &ColumnBatch, id: ColumnId) -> Vec<Option<String>> {
    if let Some(t) = b.texts.get(&id) {
        assert!(!b.columns.contains_key(&id), "{id:?} in both forms");
        return (0..t.len()).map(|i| t.get(i).map(str::to_owned)).collect();
    }
    match &b.columns[&id] {
        ColumnData::Strs(v) => v.to_options(),
        ColumnData::Values(v) => v
            .iter()
            .map(|v| match v {
                Some(Value::String(s)) => Some(s.clone()),
                None => None,
                other => panic!("not a string: {other:?}"),
            })
            .collect(),
        other => panic!("not strings: {other:?}"),
    }
}

/// `attributes['region']` of a batch: as a key, or in whole maps.
fn region_of(b: &ColumnBatch) -> Vec<Option<Value>> {
    let key = (Scope::Attributes, "region".to_owned());
    match (b.keys.get(&key), b.columns.get(&ColumnId::Attributes)) {
        (Some(v), None) => v.clone(),
        (None, Some(ColumnData::Maps(m))) => m.iter().map(|m| m.get("region").cloned()).collect(),
        other => panic!("not one form of the key: {other:?}"),
    }
}

/// `read_with` returns what `read` does in the rows it was told about, for
/// every source and both forms of strings; tenancy is checked the same way.
#[test]
fn hinted_reads_equal_plain_reads_in_the_selected_rows() {
    let a = tenant("a");
    let rows = |n| {
        let mut evs = events(&a, n);
        for (j, ev) in evs.iter_mut().enumerate() {
            ev.event_id = Some(format!("id{j}"));
            ev.body = (!j.is_multiple_of(9)).then(|| Value::String(format!("body {j}")));
        }
        evs
    };
    let none = BTreeSet::new();
    let keys = BTreeSet::from(["region".to_owned()]);
    let cols = [
        ColumnId::EventTime,
        ColumnId::Service,
        ColumnId::EventId,
        ColumnId::Body,
        ColumnId::Attributes,
    ];
    let req = ColumnRequest {
        columns: &cols,
        attr_keys: &keys,
        whole_attributes: false,
        resource_keys: &none,
        whole_resource: false,
        raw_attr_keys: &none,
        raw_resource_keys: &none,
        projection: true,
    };
    for cache in [0, 8 << 20] {
        let dir = tempfile::tempdir().unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.wal.durability = Durability::Async;
        o.column_cache_bytes = cache;
        let e = Engine::open(o).unwrap();
        e.write_batch(&a, rows(200)).unwrap();
        e.flush().unwrap();
        // Whole parts with shared columns, and small batches side by side.
        e.write_batch(&a, rows(200)).unwrap();
        for _ in 0..4 {
            e.write_batch(&a, rows(10)).unwrap();
        }
        let snap = e.snapshot(&a);
        let chunks: Vec<_> = snap.memory_chunks(4096).collect();
        assert_eq!(chunks.iter().map(|c| c.rows()).sum::<u64>(), 240);
        let segs = snap.sources();
        let sel = [0u32, 9, 10, 57, 199];
        for text in [false, true] {
            for rows in [Some(&sel[..]), Some(&[]), None] {
                let hint = ReadHint { rows, text };
                // The hinted read comes first: with a cache, the plain one
                // then proves that no partial column was kept.
                let hinted = segs[0].read_with(&a, &req, &hint).unwrap();
                let plain = segs[0].read(&a, &req).unwrap();
                assert_eq!(hinted.rows, 200);
                let present = |id| strings(&plain, id).iter().flatten().count();
                assert_eq!(present(ColumnId::EventId), 200);
                assert_eq!(present(ColumnId::Body), 177);
                if cache == 0 {
                    assert_eq!(hinted.bytes_read, plain.bytes_read);
                    assert_eq!(hinted.texts.contains_key(&ColumnId::Body), text);
                }
                assert_eq!(
                    hinted.columns[&ColumnId::EventTime],
                    plain.columns[&ColumnId::EventTime]
                );
                let all: Vec<u32> = (0..200).collect();
                for id in [ColumnId::Service, ColumnId::EventId, ColumnId::Body] {
                    let (h, p) = (strings(&hinted, id), strings(&plain, id));
                    for i in rows.unwrap_or(&all) {
                        assert_eq!(h[*i as usize], p[*i as usize], "{id:?} row {i}");
                    }
                }
                let key = (Scope::Attributes, "region".to_owned());
                let region = &plain.keys[&key];
                assert!(region.iter().all(Option::is_some));
                for i in rows.unwrap_or(&all) {
                    let i = *i as usize;
                    let got = match hinted.key_texts.get(&key) {
                        Some(t) => t.get(i).map(|s| Value::String(s.to_owned())),
                        None => hinted.keys[&key][i].clone(),
                    };
                    assert_eq!(got, region[i]);
                }
                // The memtable copies the selected rows only.
                for c in &chunks {
                    let here = |i: &&u32| u64::from(**i) < c.rows();
                    let some: Option<Vec<u32>> =
                        rows.map(|r| r.iter().filter(here).copied().collect());
                    let hint = ReadHint {
                        rows: some.as_deref(),
                        text,
                    };
                    let hinted = c.read_with(&a, &req, &hint).unwrap();
                    let plain = c.read(&a, &req).unwrap();
                    assert_eq!(hinted.rows as u64, c.rows());
                    let wanted = some.as_deref().unwrap_or(&all);
                    for id in [ColumnId::Service, ColumnId::EventId, ColumnId::Body] {
                        let (h, p) = (strings(&hinted, id), strings(&plain, id));
                        for i in wanted.iter().filter(here) {
                            assert_eq!(h[*i as usize], p[*i as usize], "{id:?} row {i}");
                        }
                        if id == ColumnId::EventId && rows.is_some() {
                            let copied = h.iter().filter(|v| v.is_some()).count();
                            assert_eq!(copied, wanted.len());
                        }
                    }
                    let (h, p) = (region_of(&hinted), region_of(&plain));
                    assert!(p.iter().all(Option::is_some));
                    for i in wanted.iter().filter(here) {
                        assert_eq!(h[*i as usize], p[*i as usize]);
                    }
                }
                let b = tenant("b");
                for err in [
                    segs[0].read_with(&b, &req, &hint).unwrap_err(),
                    chunks[0].read_with(&b, &req, &hint).unwrap_err(),
                ] {
                    assert_eq!(err.kind(), ErrorKind::Internal);
                }
            }
        }
        // Out of range or out of order: refused, not misread.
        if cache == 0 {
            for bad in [&[200u32][..], &[5, 5], &[7, 3]] {
                let hint = ReadHint {
                    rows: Some(bad),
                    text: true,
                };
                assert!(segs[0].read_with(&a, &req, &hint).is_err());
                assert!(chunks[0].read_with(&a, &req, &hint).is_err());
            }
        }
    }
}
