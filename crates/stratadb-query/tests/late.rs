//! Late materialization and text columns: reading a source in stages, only
//! for the rows still in play, returns exactly what reading every column of
//! every row does, and still reports corruption anywhere in a chunk it reads.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::{Arc, Mutex};

use proptest::prelude::*;
use stratadb_common::{ErrorKind, Result, TenantId};
use stratadb_query::{
    execute, execute_page, Datum, PageRequest, QueryOptions, QueryOutput, StreamSink,
};
use stratadb_schema::{Event, Severity, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;
const SEGMENTS: i64 = 4;
const ROWS: i64 = 1500;

fn tenant() -> TenantId {
    TenantId::new("late").unwrap()
}

fn event(s: i64, j: i64) -> Event {
    let x = (j * 7919 + s * 104_729) % 1009;
    let mut ev = Event::new(tenant(), BASE + s * 1_000_000 + x / 4 * 20_000, 1);
    ev.event_id = Some(format!("s{s}-{j}"));
    ev.trace_id = (x % 5 != 0).then(|| format!("{:032x}", x / 3));
    ev.service = (x % 11 != 0).then(|| format!("service-{}", x % 7));
    ev.severity = [Severity::Info, Severity::Error, Severity::Warn][(x % 3) as usize];
    // Bodies are text in some segments and of mixed types in the others.
    ev.body = match x % 20 {
        0 => None,
        1 if s % 2 == 1 => Some(Value::Int(x)),
        2 if s % 2 == 1 => Some(Value::Null),
        _ => Some(Value::String(format!(
            "Request {} {} caf\u{e9} {}",
            x % 13,
            if x % 40 == 3 { "TIMEOUT" } else { "ok" },
            j % 3
        ))),
    };
    let n = match x % 5 {
        0 => Some(Value::Int(x % 50 - 25)),
        1 => Some(Value::Float((x % 50) as f64 / 2.0 - 12.5)),
        2 => Some(Value::UInt((x % 50) as u64)),
        3 => Some(Value::Null),
        _ => None,
    };
    if let Some(n) = n {
        ev.attributes.insert("n".into(), n);
    }
    ev.attributes
        .insert("user".into(), Value::String(format!("u{}", x % 97)));
    if x % 100 == 9 {
        ev.attributes
            .insert("rare".into(), Value::String("yes".into()));
    }
    ev.resource_attributes
        .insert("host".into(), Value::String(format!("h{}", x % 4)));
    ev
}

/// Segments plus rows left in the memtable; `cache`: column cache bytes.
fn load(dir: &std::path::Path, cache: usize) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.column_cache_bytes = cache;
    let e = Engine::open(o).unwrap();
    for s in 0..=SEGMENTS {
        let evs = (0..ROWS).map(|j| event(s, j)).collect();
        e.write_batch(&tenant(), evs).unwrap();
        if s < SEGMENTS {
            e.flush().unwrap();
        }
    }
    e
}

fn engine() -> &'static (tempfile::TempDir, Engine) {
    static F: std::sync::OnceLock<(tempfile::TempDir, Engine)> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let d = tempfile::tempdir().unwrap();
        let e = load(d.path(), 0);
        (d, e)
    })
}

fn opts(late: bool, text: bool, parallelism: usize) -> QueryOptions {
    QueryOptions {
        enable_late_materialization: late,
        enable_text_columns: text,
        parallelism,
        target_ms_per_worker: 0.0,
        ..QueryOptions::default()
    }
}

const FILTERS: &[&str] = &[
    "",
    "WHERE severity = 'ERROR'",
    "WHERE body LIKE '%TIMEOUT%'",
    "WHERE body ILIKE '%timeout%' AND severity = 'WARN' AND service = 'service-3'",
    "WHERE trace_id = '0000000000000000000000000000007b'",
    "WHERE attributes['user'] = 'u7' AND body LIKE 'Request 1%'",
    "WHERE attributes['rare'] = 'yes'",
    "WHERE attributes['rare'] IS NOT MISSING AND attributes['user'] < 'u5'",
    "WHERE body IS NULL OR body IS MISSING OR service IS MISSING",
    "WHERE NOT (body LIKE '%ok%') AND trace_id IS MISSING",
    "WHERE attributes['n'] > 3 AND resource_attributes['host'] IN ('h1', 'h2')",
    "WHERE service = body OR attributes['user'] = 'u1'",
    "WHERE event_id = 's1-77'",
    "WHERE service = 'nobody'",
];

const SHAPES: &[&str] = &[
    "SELECT event_id, body, service, trace_id FROM logs {}",
    "SELECT * FROM logs {} ORDER BY event_time DESC LIMIT 37",
    "SELECT * FROM logs {}",
    "SELECT attributes, attributes, resource_attributes FROM logs {} LIMIT 90",
    "SELECT attributes, attributes['user'] FROM logs {} ORDER BY event_id LIMIT 30",
    "SELECT event_id, attributes FROM logs {} ORDER BY attributes LIMIT 12",
    "SELECT event_id FROM logs {} ORDER BY event_time LIMIT 200",
    "SELECT event_id, body FROM logs {} ORDER BY body DESC, event_id LIMIT 50",
    "SELECT event_id, body FROM logs {} ORDER BY body LIMIT 50",
    "SELECT event_id, body FROM logs {} ORDER BY attributes['n'], event_time DESC LIMIT 111",
    "SELECT event_id, body FROM logs {} ORDER BY attributes['n'] DESC LIMIT 20",
    "SELECT body FROM logs {} ORDER BY severity, trace_id LIMIT 60",
    "SELECT body FROM logs {} ORDER BY service DESC, body LIMIT 5000",
    "SELECT event_id, attributes['rare'] FROM logs {} ORDER BY attributes['rare'], event_id LIMIT 9",
    "SELECT event_id, attributes['user'] FROM logs {} LIMIT 70",
    "SELECT event_id FROM logs {} LIMIT 0",
    "SELECT count(*) FROM logs {}",
    "SELECT count(body), min(body), max(trace_id), approx_count_distinct(trace_id) FROM logs {}",
    "SELECT service, count(*), avg(attributes['n']), max(body) FROM logs {} GROUP BY service",
    "SELECT attributes['user'] AS u, count(*) AS n FROM logs {} GROUP BY attributes['user'] ORDER BY n DESC LIMIT 7",
    "SELECT body, count(*) AS n FROM logs {} GROUP BY body ORDER BY n DESC, body LIMIT 7",
    "SELECT service, time_bucket(INTERVAL '1 millisecond', event_time) AS b, count(*) FROM logs {} GROUP BY service, time_bucket(INTERVAL '1 millisecond', event_time)",
];

fn queries() -> impl Iterator<Item = String> {
    SHAPES
        .iter()
        .flat_map(|s| FILTERS.iter().map(|f| s.replace("{}", f)))
}

/// The same rows in the same order, or the same error (`min` over bodies of
/// mixed types is one).
fn assert_same(sql: &str, got: &Result<QueryOutput>, want: &Result<QueryOutput>) {
    match (got, want) {
        (Ok(got), Ok(want)) => {
            assert_eq!(got.rows.len(), want.rows.len(), "{sql}");
            for (g, w) in got.rows.iter().zip(&want.rows) {
                assert_eq!(g, w, "{sql}");
            }
        }
        (Err(got), Err(want)) => assert_eq!(got.to_string(), want.to_string(), "{sql}"),
        (got, want) => panic!("{sql}: {:?}, {:?}", got.is_ok(), want.is_ok()),
    }
}

#[test]
fn staged_reads_return_what_whole_reads_do() {
    let snap = engine().1.snapshot(&tenant());
    let mut errors = 0;
    for sql in queries() {
        let want = execute(&snap, &sql, &opts(false, false, 1));
        errors += usize::from(want.is_err());
        for (late, text) in [(true, true), (true, false), (false, true)] {
            for parallelism in [1, 4] {
                let got = execute(&snap, &sql, &opts(late, text, parallelism));
                if let (Err(got), Err(want), true) = (&got, &want, parallelism > 1) {
                    // Which segment fails first is a race.
                    assert_eq!(got.kind(), want.kind(), "{sql}");
                    continue;
                }
                assert_same(&sql, &got, &want);
                let (Ok(got), Ok(want)) = (&got, &want) else {
                    continue;
                };
                assert_eq!(want.stats.rows_materialized, 0);
                if parallelism == 1 && !sql.contains("ORDER BY") {
                    let of = |o: &QueryOutput| {
                        let s = &o.stats;
                        (s.rows_scanned, s.rows_matched, s.early_stop)
                    };
                    assert_eq!(of(got), of(want), "{sql}");
                    // An attribute that is filtered by can be read again as
                    // part of the maps returned; nothing else is.
                    let filter = sql.split("WHERE").nth(1).unwrap_or_default();
                    if !filter.contains("attributes['") {
                        assert!(got.stats.bytes_read <= want.stats.bytes_read, "{sql}");
                    }
                }
            }
        }
    }
    assert!((1..20).contains(&errors), "{errors}");
}

#[test]
fn staged_reads_agree_with_every_other_switch() {
    let snap = engine().1.snapshot(&tenant());
    let off = |f: fn(&mut QueryOptions)| {
        let mut o = opts(true, true, 1);
        f(&mut o);
        o
    };
    let variants = [
        off(|o| o.enable_vectorized = false),
        off(|o| o.enable_map_projection = false),
        off(|o| o.enable_topk_bound = false),
        off(|o| o.enable_ordered_scan = false),
        off(|o| o.enable_normalized_sort = false),
        off(|o| o.enable_pruning = false),
        off(|o| o.enable_estimates = false),
        off(|o| {
            o.enable_dense_groups = false;
            o.enable_arg_refs = false;
        }),
    ];
    // Every shape and every filter, not every pair of them.
    for sql in queries().step_by(3) {
        let want = execute(&snap, &sql, &opts(false, false, 1));
        for o in &variants {
            assert_same(&sql, &execute(&snap, &sql, o), &want);
        }
    }
}

#[test]
fn a_column_cache_holds_whole_columns_only() {
    let d = tempfile::tempdir().unwrap();
    let e = load(d.path(), 64 << 20);
    let snap = e.snapshot(&tenant());
    let plain = engine().1.snapshot(&tenant());
    // Twice over: staged reads fill the cache, then are served from it.
    for _ in 0..2 {
        for sql in queries().step_by(3) {
            let got = execute(&snap, &sql, &opts(true, true, 1));
            let want = execute(&plain, &sql, &opts(false, false, 1));
            assert_same(&sql, &got, &want);
        }
    }
}

#[test]
fn pages_and_streams_are_the_same_in_stages() {
    let snap = engine().1.snapshot(&tenant());
    for sql in [
        "SELECT event_id, body FROM logs",
        "SELECT event_id, body FROM logs WHERE body LIKE '%TIMEOUT%'",
        "SELECT event_id, attributes FROM logs WHERE severity = 'ERROR' ORDER BY event_time DESC",
        "SELECT event_id, body FROM logs ORDER BY attributes['n'] DESC, service",
        "SELECT event_id FROM logs ORDER BY attributes['rare'], body DESC",
        "SELECT event_id FROM logs WHERE attributes['user'] = 'u7' ORDER BY body",
    ] {
        let walk = |late: bool| {
            let mut out: Vec<Vec<Datum>> = Vec::new();
            let mut pages = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let p = PageRequest {
                    page_size: 409,
                    cursor,
                };
                let page = execute_page(&snap, sql, &opts(late, late, 1), &p).unwrap();
                pages.push(page.output.rows.len());
                out.extend(page.output.rows);
                cursor = page.next_cursor;
                if cursor.is_none() {
                    return (out, pages);
                }
            }
        };
        let (got, want) = (walk(true), walk(false));
        assert_eq!(got.1, want.1, "{sql}");
        assert_eq!(got.0, want.0, "{sql}");
        assert_eq!(
            got.0.len(),
            execute(&snap, sql, &opts(false, false, 1))
                .unwrap()
                .rows
                .len()
        );
    }
    for sql in [
        "SELECT event_id, body FROM logs WHERE service = 'service-1'",
        "SELECT event_id, body FROM logs WHERE body LIKE '%ok%' LIMIT 2500",
        "SELECT event_id, attributes FROM logs LIMIT 3000",
    ] {
        let run = |late: bool| {
            let rows: Arc<Mutex<Vec<Vec<Datum>>>> = Arc::default();
            let sent = Arc::clone(&rows);
            let mut o = opts(late, late, 1);
            o.stream = Some(StreamSink::new(move |block| {
                sent.lock().unwrap().extend(block);
                Ok(())
            }));
            let out = execute(&snap, sql, &o).unwrap();
            let mut rows = std::mem::take(&mut *rows.lock().unwrap());
            rows.extend(out.rows);
            (rows, out.stats.rows_scanned, out.stats.early_stop)
        };
        assert_eq!(run(true), run(false), "{sql}");
    }
}

/// Sort keys that are easy to order differently (NaN, -0.0, integers next to
/// floats, null, missing, nested values), for every `LIMIT` and page size.
#[test]
fn any_sort_key_and_limit_give_the_same_rows() {
    let d = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(d.path());
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    let list = |x: i64| Value::List(vec![Value::Int(x), Value::Null]);
    let values = [
        None,
        Some(Value::Null),
        Some(Value::Float(f64::NAN)),
        Some(Value::Float(-0.0)),
        Some(Value::Float(0.0)),
        Some(Value::Int(0)),
        Some(Value::UInt(0)),
        Some(Value::Int(9_007_199_254_740_993)),
        Some(Value::Float(9_007_199_254_740_992.0)),
        Some(Value::UInt(u64::MAX)),
        Some(Value::Int(i64::MIN)),
        Some(Value::Float(f64::NEG_INFINITY)),
        Some(Value::Bool(true)),
        Some(Value::Timestamp(0)),
        Some(Value::String(String::new())),
        Some(Value::String("\u{e9}".into())),
        Some(Value::Bytes(vec![0xff])),
        Some(list(1)),
        Some(list(0)),
        Some(Value::Map([("k".to_owned(), Value::Int(1))].into())),
    ];
    let n = values.len();
    // The first segment holds text only: a cursor or bound from the others
    // cannot be compared with it in place.
    let value = |s: usize, i: usize| {
        let v = values[(i + s) % n].clone();
        v.filter(|v| s > 0 || matches!(v, Value::String(_)))
    };
    let mut rows = 0;
    for s in 0..4 {
        let evs = (0..n + 5)
            .map(|j| {
                rows += 1;
                let mut ev = Event::new(tenant(), 100 + (j % 3) as i64, 1);
                ev.event_id = Some(format!("{s}-{j}"));
                ev.body = value(s, j * 7);
                if let Some(v) = value(s, j * 3) {
                    ev.attributes.insert("v".into(), v);
                }
                ev
            })
            .collect();
        e.write_batch(&tenant(), evs).unwrap();
        if s < 3 {
            e.flush().unwrap();
        }
    }
    let snap = e.snapshot(&tenant());
    // NaN is not equal to itself: compared as printed.
    let show = |rows: &[Vec<Datum>]| format!("{rows:?}");
    for order in [
        "body",
        "attributes['v']",
        "event_time DESC, attributes['v']",
    ] {
        for dir in ["", " DESC"] {
            let sql = format!("SELECT event_id, body FROM logs ORDER BY {order}{dir}");
            let all = execute(&snap, &sql, &opts(false, false, 1)).unwrap().rows;
            assert_eq!(all.len(), rows);
            for k in 0..=rows + 1 {
                let sql = format!("{sql} LIMIT {k}");
                let got = execute(&snap, &sql, &opts(true, true, 1)).unwrap();
                assert_eq!(show(&got.rows), show(&all[..k.min(rows)]), "{sql}");
            }
            // Pages order ties by commit, a plain query by position.
            let walk = |late: bool, page_size: usize| {
                let (mut got, mut cursor) = (Vec::new(), None);
                loop {
                    let p = PageRequest { page_size, cursor };
                    let page = execute_page(&snap, &sql, &opts(late, late, 1), &p).unwrap();
                    got.extend(page.output.rows);
                    cursor = page.next_cursor;
                    if cursor.is_none() {
                        return got;
                    }
                }
            };
            let paged = walk(false, rows + 1);
            assert_eq!(paged.len(), rows);
            for page_size in [1, 2, 13] {
                let got = walk(true, page_size);
                assert_eq!(show(&got), show(&paged), "{sql} by {page_size}");
            }
        }
    }
}

#[test]
fn columns_are_read_only_where_rows_are_left() {
    let snap = engine().1.snapshot(&tenant());
    let run = |sql: &str, late: bool| {
        let mut o = opts(late, late, 1);
        o.enable_pruning = false;
        execute(&snap, sql, &o).unwrap()
    };
    // Matches rows of one segment only: the others' bodies stay unread.
    let sql = "SELECT * FROM logs WHERE event_id = 's1-77'";
    let (fast, slow) = (run(sql, true), run(sql, false));
    assert_eq!(fast.rows, slow.rows);
    assert_eq!(fast.stats.rows_materialized, 1);
    assert!(
        fast.stats.bytes_read * 2 < slow.stats.bytes_read,
        "{} vs {}",
        fast.stats.bytes_read,
        slow.stats.bytes_read
    );
    // Nothing matches: only the filter's column is read.
    let none = run("SELECT * FROM logs WHERE event_id = 'nobody'", true);
    assert_eq!(none.stats.rows_materialized, 0);
    assert_eq!(none.stats.rows_scanned, ((SEGMENTS + 1) * ROWS) as u64);
    // The top-k stage leaves few rows per source.
    let sql = "SELECT * FROM logs ORDER BY body DESC, event_id LIMIT 10";
    let top = run(sql, true);
    assert!(top.stats.rows_materialized < 1500, "{:?}", top.stats);
    assert_eq!(top.stats.rows_matched, ((SEGMENTS + 1) * ROWS) as u64);
}

#[test]
fn row_budgets_and_timeouts_hold_in_stages() {
    let snap = engine().1.snapshot(&tenant());
    let sql = "SELECT event_id, body FROM logs WHERE body LIKE '%TIMEOUT%' ORDER BY service";
    for late in [true, false] {
        let mut o = opts(late, late, 1);
        o.max_rows_scanned = 2000;
        let e = execute(&snap, sql, &o).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::ResourceExhausted, "{e}");
        let mut o = opts(late, late, 1);
        o.timeout = std::time::Duration::ZERO;
        assert!(execute(&snap, sql, &o).is_err());
        let mut o = opts(late, late, 1);
        o.cancel = Some(Arc::new(std::sync::atomic::AtomicBool::new(true)));
        assert_eq!(
            execute(&snap, sql, &o).unwrap_err().kind(),
            ErrorKind::Cancelled
        );
        let mut o = opts(late, late, 1);
        o.max_memory_bytes = 30_000;
        let e = execute(&snap, sql, &o).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::ResourceExhausted, "{e}");
        assert!(e.to_string().contains("MEMORY_LIMIT_EXCEEDED"), "{e}");
    }
}

#[test]
fn explain_names_the_stages() {
    let snap = engine().1.snapshot(&tenant());
    let explain = |sql: &str, late: bool| {
        execute(&snap, sql, &opts(late, late, 1))
            .unwrap()
            .explain
            .unwrap()
    };
    let sql = "SELECT event_id, body FROM logs WHERE attributes['user'] = 'u7' AND severity = 'ERROR' ORDER BY event_time DESC LIMIT 5";
    let text = explain(&format!("EXPLAIN {sql}"), true);
    assert!(
        text.contains(
            "read in stages: [severity] (filter), then for the rows left \
             [attributes['user']] (filter), then for the rows left \
             [event_time] (top-k), then for the rows left [event_id, body]"
        ),
        "{text}"
    );
    assert!(!explain(&format!("EXPLAIN {sql}"), false).contains("read in stages"));
    let text = explain(&format!("EXPLAIN ANALYZE {sql}"), true);
    assert!(text.contains("Late materialization: "), "{text}");
    // One stage would be all of it.
    let text = explain(
        "EXPLAIN SELECT count(*) FROM logs WHERE service = 'x'",
        true,
    );
    assert!(!text.contains("read in stages"), "{text}");
}

/// Damage to a chunk that a stage reads fails the query although the rows it
/// is read for lie elsewhere in the chunk.
#[test]
#[allow(clippy::disallowed_methods)] // damages segment files on purpose
fn damage_to_rows_that_are_skipped_is_reported() {
    let d = tempfile::tempdir().unwrap();
    let sql = "SELECT body, attributes FROM logs WHERE event_id = 's0-3'";
    let paths = {
        let e = load(d.path(), 0);
        let out = execute(&e.snapshot(&tenant()), sql, &opts(true, true, 1)).unwrap();
        assert_eq!((out.rows.len(), out.stats.rows_materialized), (1, 1));
        let mut found = Vec::new();
        let mut dirs = vec![d.path().to_owned()];
        while let Some(dir) = dirs.pop() {
            for f in std::fs::read_dir(dir).unwrap() {
                let p = f.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "sseg") {
                    found.push(p);
                }
            }
        }
        found
    };
    assert_eq!(paths.len(), SEGMENTS as usize);
    let clean: Vec<Vec<u8>> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
    let mut failed = 0;
    for step in 1..40 {
        for (p, bytes) in paths.iter().zip(&clean) {
            let mut bytes = bytes.clone();
            let at = bytes.len() * step / 40;
            bytes[at] ^= 0x04;
            std::fs::write(p, bytes).unwrap();
        }
        // A damaged footer keeps the engine from opening; either way the
        // damage is reported. Damage to chunks the query does not read
        // leaves its result alone.
        let run = |late: bool| {
            let mut o = EngineOptions::new(d.path());
            o.background = false;
            let e = Engine::open(o)?;
            let mut o = opts(late, late, 1);
            o.enable_pruning = false;
            execute(&e.snapshot(&tenant()), sql, &o)
        };
        match (run(true), run(false)) {
            (Ok(a), Ok(b)) => assert_eq!(a.rows, b.rows),
            (Err(a), Err(b)) => {
                assert_eq!(a.kind(), b.kind());
                failed += 1;
            }
            // Only a chunk that no stage had a reason to read is missed.
            (Ok(a), Err(_)) => assert_eq!(a.rows.len(), 1),
            (Err(a), Ok(_)) => panic!("only the staged read failed: {a}"),
        }
        for (p, bytes) in paths.iter().zip(&clean) {
            std::fs::write(p, bytes).unwrap();
        }
    }
    assert!(failed > 5, "{failed}");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(150))]

    /// Random filters, orders and limits.
    #[test]
    fn random_queries_agree(
        parts in prop::collection::vec(prop::sample::select(vec![
            "severity = 'ERROR'",
            "severity != 'INFO'",
            "service > 'service-2'",
            "service IS MISSING",
            "trace_id IS NOT MISSING",
            "trace_id < '00000000000000000000000000000050'",
            "attributes['user'] LIKE 'u1%'",
            "attributes['n'] <= 2.5",
            "attributes['rare'] = 'yes'",
            "resource_attributes['host'] = 'h2'",
            "body LIKE '%ok%'",
            "body ILIKE '%CAF\u{c9}%'",
            "body LIKE 'Request _ %'",
            "NOT body LIKE '%TIMEOUT%'",
            "attributes['user'] = body",
        ]), 0..4),
        or in any::<bool>(),
        order in prop::collection::vec((prop::sample::select(vec![
            "event_time", "ingest_time", "severity", "severity_number", "service", "trace_id",
            "event_id", "body", "attributes['n']", "attributes['user']", "attributes['rare']",
            "resource_attributes['host']", "schema_version",
        ]), any::<bool>()), 0..3),
        limit in prop::option::weighted(0.8, 0usize..300),
        columns in prop::sample::select(vec![
            "event_id", "event_id, body", "*", "attributes, event_id", "event_id, attributes['n']",
        ]),
        parallelism in prop::sample::select(vec![1usize, 3]),
        ordered in any::<bool>(),
    ) {
        let mut sql = format!("SELECT {columns} FROM logs");
        if !parts.is_empty() {
            sql += " WHERE ";
            sql += &match (or, parts.split_last()) {
                (true, Some((last, rest))) if !rest.is_empty() => {
                    format!("({}) AND {last}", rest.join(" OR "))
                }
                _ => parts.join(" AND "),
            };
        }
        for (i, (k, desc)) in order.iter().enumerate() {
            sql += if i == 0 { " ORDER BY " } else { ", " };
            sql += k;
            sql += if *desc { " DESC" } else { "" };
        }
        if let Some(l) = limit {
            sql += &format!(" LIMIT {l}");
        }
        let snap = engine().1.snapshot(&tenant());
        let mut slow = opts(false, false, 1);
        slow.enable_topk_bound = false;
        slow.enable_ordered_scan = false;
        let want = execute(&snap, &sql, &slow).unwrap();
        let mut fast = opts(true, true, parallelism);
        fast.enable_ordered_scan = ordered;
        let got = execute(&snap, &sql, &fast).unwrap();
        prop_assert_eq!(&got.rows, &want.rows, "{}", sql);
        if order.is_empty() {
            prop_assert_eq!(got.stats.rows_scanned, want.stats.rows_scanned, "{}", sql);
        }
    }
}
