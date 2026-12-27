//! How a batch is laid out in the memtable (rows, or column vectors shared
//! with the query; ADR-0033) never shows in a query's result: the same rows
//! give the same answers whatever batch sizes wrote them, and the answers of
//! a segment.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use stratadb_common::TenantId;
use stratadb_query::{execute, execute_page, PageRequest, QueryOptions, QueryOutput};
use stratadb_schema::{Event, Severity, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const ROWS: i64 = 2_500;

fn tenant() -> TenantId {
    TenantId::new("m").unwrap()
}

fn event(i: i64) -> Event {
    let mut e = Event::new(tenant(), 1_795_170_600_000_000_000 + (i * 7919) % 5_000, i);
    e.service = (i % 11 != 0).then(|| format!("svc{}", i % 5));
    e.severity = [Severity::Info, Severity::Warn, Severity::Error][(i % 3) as usize];
    // Repeated values first, then more than a part's dictionary holds.
    e.severity_text = Some(format!("t{}", if i < 1_200 { i % 4 } else { i }));
    e.trace_id = (i % 3 == 0).then(|| format!("{:032x}", i / 6));
    e.body = Some(Value::String(format!("message {i} of {}", i % 13)));
    if i % 4 != 0 {
        e.attributes.insert("n".into(), Value::Int(i % 97));
    }
    e.attributes
        .insert("user".into(), Value::String(format!("u{}", i % 300)));
    e.attributes
        .insert("float".into(), Value::Float(0.1 * i as f64));
    e.resource_attributes
        .insert("host".into(), Value::String(format!("h{}", i % 7)));
    e
}

/// The rows, unflushed, written in batches of `sizes` (repeated).
fn engine(dir: &std::path::Path, sizes: &[i64]) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    let mut at = 0;
    for n in sizes.iter().cycle() {
        if at == ROWS {
            break;
        }
        let end = (at + n).min(ROWS);
        e.write_batch(&tenant(), (at..end).map(event).collect())
            .unwrap();
        at = end;
    }
    e
}

/// Results that do not depend on the order rows are stored in.
const ORDERED: &[&str] = &[
    "SELECT count(*) FROM logs WHERE service = 'svc1' AND severity = 'WARN'",
    "SELECT count(*) FROM logs WHERE attributes['user'] = 'u7'",
    "SELECT count(*) FROM logs WHERE attributes['n'] > 50 AND resource_attributes['host'] != 'h3'",
    "SELECT count(*) FROM logs WHERE attributes['absent'] IS MISSING AND body LIKE '%of 12%'",
    "SELECT count(*) FROM logs WHERE event_time >= TIMESTAMP '2026-11-20T10:30:00.000004Z'",
    "SELECT service, count(*), min(event_time), max(attributes['n']) FROM logs GROUP BY service ORDER BY service",
    "SELECT severity_text, count(*) FROM logs GROUP BY severity_text ORDER BY severity_text LIMIT 50",
    "SELECT attributes['user'] AS u, count(*) AS n FROM logs GROUP BY attributes['user'] ORDER BY n DESC, u LIMIT 20",
    "SELECT resource_attributes['host'] AS h, approx_count_distinct(trace_id) FROM logs GROUP BY resource_attributes['host'] ORDER BY h",
    "SELECT * FROM logs WHERE severity = 'ERROR' ORDER BY ingest_time LIMIT 100",
    "SELECT attributes, attributes['n'], service FROM logs ORDER BY service, body DESC LIMIT 70",
    "SELECT event_time, body FROM logs WHERE trace_id = '0000000000000000000000000000002a' ORDER BY ingest_time",
    // More rows kept than most windows hold.
    "SELECT event_time, body FROM logs ORDER BY event_time DESC LIMIT 1800",
    "SELECT service, body FROM logs ORDER BY service, body DESC LIMIT 1700",
];

/// Results in stored order (first-seen groups, unsorted rows, float sums).
const STORED: &[&str] = &[
    "SELECT body, service, severity_text FROM logs",
    "SELECT ingest_time FROM logs WHERE attributes['n'] = 3 LIMIT 9",
    "SELECT service, severity, sum(attributes['float']) FROM logs GROUP BY service, severity",
    "SELECT ingest_time, body FROM logs ORDER BY event_time DESC LIMIT 100",
];

fn rows(out: &QueryOutput) -> String {
    format!("{:?}", (&out.columns, &out.rows))
}

#[test]
fn batch_sizes_do_not_change_results() {
    let dirs: Vec<_> = (0..8).map(|_| tempfile::tempdir().unwrap()).collect();
    let layouts: [&[i64]; 7] = [
        &[1],
        &[10],
        &[63, 64],
        &[900],
        &[256, 300],
        &[ROWS],
        &[3, 500, 1, 70, 20],
    ];
    let engines: Vec<Engine> = layouts
        .iter()
        .zip(&dirs)
        .map(|(s, d)| engine(d.path(), s))
        .collect();
    let segment = engine(dirs[7].path(), &[ROWS]);
    segment.flush().unwrap();
    let o = QueryOptions::default();
    let run = |e: &Engine, q: &str| {
        let out = execute(&e.snapshot(&tenant()), q, &o).unwrap();
        assert!(!out.rows.is_empty(), "{q}");
        rows(&out)
    };
    for q in ORDERED.iter().chain(STORED) {
        let want = run(&engines[0], q);
        for (e, layout) in engines.iter().zip(&layouts) {
            assert_eq!(run(e, q), want, "{q} with batches of {layout:?}");
        }
        if ORDERED.contains(q) {
            assert_eq!(run(&segment, q), want, "{q} on a segment");
        }
    }
}

/// Pages cut the same rows out of every layout, also while more are written.
#[test]
fn pages_are_the_same_in_every_layout() {
    let q = "SELECT body FROM logs WHERE attributes['n'] < 40 ORDER BY event_time";
    let pages = |sizes: &[i64]| {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path(), sizes);
        let mut out = Vec::new();
        let mut cursor = None;
        loop {
            let req = PageRequest {
                page_size: 170,
                cursor,
            };
            let snap = e.snapshot(&tenant());
            let p = execute_page(&snap, q, &QueryOptions::default(), &req).unwrap();
            out.push(rows(&p.output));
            e.write_batch(&tenant(), vec![event(1)]).unwrap();
            cursor = p.next_cursor;
            if cursor.is_none() {
                return out;
            }
        }
    };
    let want = pages(&[1]);
    assert!(want.len() > 3);
    for sizes in [&[50][..], &[64], &[ROWS]] {
        assert_eq!(pages(sizes), want, "{sizes:?}");
    }
}

/// Sets the flag also when a check fails: a failure must not hang the test.
struct Done<'a>(&'a AtomicBool);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Batches of every layout are written, into the blocks a page has seen,
/// while its successors are read: together the pages hold exactly the rows
/// committed before the first one, in order, ties included.
#[test]
fn pages_next_to_a_writer_are_one_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), &[1, 3, 70, 2, 300, 40]);
    let sizes = [1, 5, 2, 64, 1, 1, 300, 30];
    let last = ROWS + 25 * sizes.iter().sum::<i64>();
    let acked = AtomicI64::new(ROWS);
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let _running = Done(&done);
            let mut at = ROWS;
            for n in sizes.iter().cycle() {
                if at == last {
                    break;
                }
                e.write_batch(&tenant(), (at..at + n).map(event).collect())
                    .unwrap();
                at += n;
                acked.store(at, Ordering::Release);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        let mut walks = 0;
        while walks < 3 || !done.load(Ordering::Acquire) {
            let order = ["", "ORDER BY event_time", "ORDER BY event_time DESC"][walks % 3];
            let q = format!("SELECT body FROM logs {order}");
            let before = acked.load(Ordering::Acquire);
            let mut got = Vec::new();
            let mut cursor = None;
            loop {
                let req = PageRequest {
                    page_size: 900,
                    cursor,
                };
                let snap = e.snapshot(&tenant());
                let p = execute_page(&snap, &q, &QueryOptions::default(), &req).unwrap();
                got.extend(p.output.rows.into_iter().map(|r| r[0].clone()));
                cursor = p.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            let n = got.len() as i64;
            assert!(n >= before, "{n} rows, {before} acknowledged");
            let mut want: Vec<Event> = (0..n).map(event).collect();
            match walks % 3 {
                1 => want.sort_by_key(|e| e.event_time),
                2 => want.sort_by_key(|e| std::cmp::Reverse(e.event_time)),
                _ => {}
            }
            let want: Vec<_> = want.into_iter().map(|e| e.body).collect();
            assert!(got == want, "{q}: other rows than the first {n}");
            walks += 1;
        }
    });
}

/// A query pays a fixed cost per memtable window (its columns, buffers and
/// group arrays), so rows that came one per request are read in as many
/// windows as the memtable has chunks, not in one per batch or per block.
#[test]
fn one_row_batches_are_read_in_few_windows() {
    const BATCHES: usize = 20_000;
    let dir = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(dir.path());
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    // Chunks double from 64 rows, and a window holds at most 4096.
    let bound = |rows: usize| rows.div_ceil(64).ilog2() as usize + 1 + rows / 4096;
    let opts = QueryOptions {
        enable_metadata_aggregates: false,
        ..QueryOptions::default()
    };
    for i in 0..BATCHES {
        e.write_batch(&tenant(), vec![event(i as i64)]).unwrap();
        let rows = i + 1;
        if ![1, 100, 1_000, 5_000, BATCHES].contains(&rows) {
            continue;
        }
        let snap = e.snapshot(&tenant());
        let windows = snap.memory_chunks(4096).count();
        assert!(windows <= bound(rows), "{windows} windows for {rows} rows");
        for (q, aggs) in [
            ("SELECT max(trace_id) FROM logs", 1),
            ("SELECT service, max(trace_id), count(body) FROM logs WHERE body IS NOT MISSING GROUP BY service", 2),
        ] {
            let s = execute(&snap, q, &opts).unwrap().stats;
            assert_eq!(s.rows_scanned as usize, rows, "{q}");
            assert_eq!(s.memory_rows_scanned as usize, rows, "{q}");
            // Counted once per window and aggregate.
            assert_eq!(s.args_in_place as usize, windows * aggs, "{q}: {rows} rows");
        }
    }
}
