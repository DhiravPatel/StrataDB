//! Per-segment column statistics (spec STRATA-ARCH-08-007,
//! STRATA-SYS-14-003; ADR-0048):
//! - comparisons and `IN` lists on any column prune segments whose
//!   statistics rule them out, with results identical to no pruning;
//! - `ORDER BY column ... LIMIT k` skips segments that cannot beat the
//!   top-k bound, with identical rows (pagination included);
//! - segments written before statistics are never pruned by them, and an
//!   index rebuild adds them.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use proptest::prelude::*;
use stratadb_common::TenantId;
use stratadb_query::{execute, execute_page, PageRequest, QueryOptions, QueryOutput};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

fn tenant() -> TenantId {
    TenantId::new("cs").unwrap()
}

const BASE: i64 = 1_795_170_600_000_000_000;
const SEGMENTS: i64 = 6;

/// Segment `s` holds service `svc-s` only and latencies `s*100 .. s*100+99`,
/// so its statistics separate it from the others. Segments 0 and 1 are
/// written without statistics (an older writer); a memtable batch spans
/// every value.
fn open(dir: &std::path::Path, stats: bool) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.column_stats = stats;
    Engine::open(o).unwrap()
}

fn event(s: i64, i: i64) -> Event {
    let mut ev = Event::new(
        tenant(),
        BASE + (s * 1000 + i) * 1_000_000,
        BASE + s * 7 + i,
    );
    ev.service = Some(format!("svc-{s}"));
    ev.body = Some(Value::String(format!(
        "{} request {i}",
        ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"][s as usize]
    )));
    ev.attributes
        .insert("latency".into(), Value::Int(s * 100 + i % 100));
    ev.attributes
        .insert("region".into(), Value::String(format!("r{}", (s + i) % 3)));
    // Integers around 2^53 in one segment, floats elsewhere.
    let n = if s == 2 {
        Value::Int((1 << 53) + i % 3)
    } else {
        Value::Float(s as f64 + 0.5)
    };
    ev.attributes.insert("n".into(), n);
    ev
}

fn fixture() -> &'static (tempfile::TempDir, Engine) {
    static F: std::sync::OnceLock<(tempfile::TempDir, Engine)> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let d = tempfile::tempdir().unwrap();
        {
            let old = open(d.path(), false);
            for s in 0..2 {
                old.write_batch(&tenant(), (0..400).map(|i| event(s, i)).collect())
                    .unwrap();
                old.flush().unwrap();
            }
        }
        let e = open(d.path(), true);
        for s in 2..SEGMENTS {
            e.write_batch(&tenant(), (0..400).map(|i| event(s, i)).collect())
                .unwrap();
            e.flush().unwrap();
        }
        let mixed: Vec<Event> = (0..SEGMENTS).map(|s| event(s, 999)).collect();
        e.write_batch(&tenant(), mixed).unwrap();
        (d, e)
    })
}

fn run(sql: &str, o: &QueryOptions) -> QueryOutput {
    execute(&fixture().1.snapshot(&tenant()), sql, o).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn plain() -> QueryOptions {
    QueryOptions {
        enable_pruning: false,
        enable_topk_bound: false,
        ..QueryOptions::default()
    }
}

#[test]
fn comparisons_prune_by_statistics_with_identical_results() {
    let cases: &[(&str, usize)] = &[
        // (query, segments with statistics that must be pruned)
        ("SELECT count(*) FROM logs WHERE service = 'svc-3'", 3),
        ("SELECT count(*) FROM logs WHERE service IN ('svc-2', 'svc-5')", 2),
        // Segments 2 and 3 (latencies below 400); segment 4 holds 450..499.
        ("SELECT count(*) FROM logs WHERE attributes['latency'] >= 450", 2),
        // Segments 4 and 5. Segment 3's minimum is exactly 300: a strict
        // numeric test at the bound is not pruned (rounding to f64 makes
        // that unsound in general), so it is read and contributes nothing.
        ("SELECT count(*) FROM logs WHERE attributes['latency'] < 300", 2),
        ("SELECT count(*) FROM logs WHERE attributes['latency'] >= 310 AND attributes['latency'] <= 320", 3),
        ("SELECT count(*) FROM logs WHERE body < 'c'", 4),
        ("SELECT count(*) FROM logs WHERE attributes['region'] = 'r9'", 4),
        // A float literal against integers near 2^53: compared through f64,
        // never pruned wrongly.
        ("SELECT count(*) FROM logs WHERE attributes['n'] = 9007199254740992.0", 3),
        ("SELECT count(*) FROM logs WHERE attributes['n'] > 9007199254740993", 3),
    ];
    for (sql, pruned) in cases {
        let want = run(sql, &plain());
        let got = run(sql, &QueryOptions::default());
        assert_eq!(got.rows, want.rows, "{sql}");
        assert!(
            got.stats.segments_pruned_stats >= *pruned,
            "{sql}: {:?}",
            got.stats
        );
        // The two segments written without statistics are always read.
        assert!(
            got.stats.segments_scanned >= 2 || got.stats.sources_from_metadata > 0,
            "{sql}: {:?}",
            got.stats
        );
    }
}

#[test]
fn ordered_limits_skip_segments_that_cannot_beat_the_bound() {
    for sql in [
        "SELECT service, attributes['latency'] AS l FROM logs ORDER BY attributes['latency'] DESC LIMIT 10",
        "SELECT service, body FROM logs ORDER BY service LIMIT 7",
        "SELECT body FROM logs ORDER BY body DESC LIMIT 5",
        "SELECT event_id, ingest_time FROM logs ORDER BY ingest_time LIMIT 20",
    ] {
        let want = run(sql, &plain());
        for parallelism in [1, 4] {
            let o = QueryOptions {
                parallelism,
                enable_ordered_scan: false,
                ..QueryOptions::default()
            };
            let got = run(sql, &o);
            assert_eq!(got.rows, want.rows, "{sql} (parallelism {parallelism})");
        }
    }
    // Best-first (ordered scan): the segments that cannot beat the k-th
    // row are never read.
    let sql = "SELECT attributes['latency'] AS l FROM logs ORDER BY attributes['latency'] LIMIT 10";
    let got = run(sql, &QueryOptions::default());
    assert!(got.stats.sources_skipped_by_order >= 3, "{:?}", got.stats);
    assert_eq!(got.rows, run(sql, &plain()).rows);
    // Without the ordered scan, the shared bound skips them (sequential:
    // every segment after the first is beaten by it).
    let o = QueryOptions {
        parallelism: 1,
        enable_ordered_scan: false,
        ..QueryOptions::default()
    };
    let got = run(sql, &o);
    assert!(got.stats.sources_skipped_by_bound >= 3, "{:?}", got.stats);
}

#[test]
fn pages_are_identical_with_the_bound_skipping_segments() {
    let sql = "SELECT event_id, service FROM logs ORDER BY service DESC";
    let walk = |o: &QueryOptions| {
        let mut all = Vec::new();
        let mut cursor = None;
        loop {
            let page = execute_page(
                &fixture().1.snapshot(&tenant()),
                sql,
                o,
                &PageRequest {
                    page_size: 333,
                    cursor: cursor.take(),
                },
            )
            .unwrap();
            all.extend(page.output.rows);
            match page.next_cursor {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        all
    };
    let a = walk(&QueryOptions::default());
    assert_eq!(a.len(), (SEGMENTS * 400 + SEGMENTS) as usize);
    assert_eq!(a, walk(&plain()));
}

#[test]
fn an_index_rebuild_adds_statistics_to_older_segments() {
    let d = tempfile::tempdir().unwrap();
    {
        let old = open(d.path(), false);
        old.write_batch(&tenant(), (0..200).map(|i| event(1, i)).collect())
            .unwrap();
        old.flush().unwrap();
    }
    let e = open(d.path(), true);
    let sql = "SELECT count(*) FROM logs WHERE service = 'svc-4'";
    let before = execute(&e.snapshot(&tenant()), sql, &QueryOptions::default()).unwrap();
    assert_eq!(before.stats.segments_pruned_stats, 0, "no statistics yet");
    let check = e.indexes(true).unwrap();
    assert!(check.iter().all(|s| s
        .check
        .as_ref()
        .is_some_and(|c| !c.current && c.false_negatives.is_empty())));
    let report = e.rebuild_indexes(false).unwrap();
    assert_eq!(report.segments_rebuilt, 1, "{report:?}");
    let after = execute(&e.snapshot(&tenant()), sql, &QueryOptions::default()).unwrap();
    assert_eq!(after.stats.segments_pruned_stats, 1);
    assert_eq!(after.rows, before.rows);
    assert!(e
        .indexes(true)
        .unwrap()
        .iter()
        .all(|s| s.stats_fields > 0 && s.check.as_ref().is_some_and(|c| c.current)));
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// Any comparison on any statistics field: identical results with and
    /// without pruning.
    #[test]
    fn any_comparison_matches_unpruned_results(
        field in 0usize..6,
        op in 0usize..5,
        x in -50i64..700,
    ) {
        let fields = ["attributes['latency']", "service", "body", "attributes['region']", "attributes['n']", "ingest_time"];
        let ops = ["=", "<", "<=", ">", ">="];
        let lit = match field {
            0 => x.to_string(),
            1 => format!("'svc-{}'", x.rem_euclid(8)),
            2 => format!("'{}'", ["alpha", "bravo r", "c", "delta", "zz"][x.rem_euclid(5) as usize]),
            3 => format!("'r{}'", x.rem_euclid(4)),
            4 => ["9007199254740992", "9007199254740993.0", "2.5", "123456789012345678901.5"][x.rem_euclid(4) as usize].to_owned(),
            _ => format!("TIMESTAMP '{}'", stratadb_common::time::format_rfc3339(BASE + x * 7)),
        };
        let sql = format!(
            "SELECT count(*), min(event_id) FROM logs WHERE {} {} {}",
            fields[field], ops[op], lit
        );
        let want = run(&sql, &plain());
        let got = run(&sql, &QueryOptions::default());
        prop_assert_eq!(got.rows, want.rows, "{}", sql);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    /// Best-first ordered scans on any statistics key (ties included: the
    /// region has three values) equal the default scan, sequential or
    /// parallel.
    #[test]
    fn ordered_scans_on_any_key_match_the_default_scan(
        key in 0usize..6,
        desc in any::<bool>(),
        limit in 1usize..900,
        parallelism in prop_oneof![Just(1usize), Just(4)],
    ) {
        let keys = ["attributes['latency']", "service", "body", "ingest_time", "attributes['region']", "event_time"];
        let sql = format!(
            "SELECT event_id, {k} FROM logs ORDER BY {k}{} LIMIT {limit}",
            if desc { " DESC" } else { "" },
            k = keys[key]
        );
        let o = |ordered: bool| QueryOptions {
            enable_ordered_scan: ordered,
            parallelism,
            ..QueryOptions::default()
        };
        prop_assert_eq!(run(&sql, &o(true)).rows, run(&sql, &o(false)).rows, "{}", sql);
    }
}

/// Same data written with and without statistics; interleaved timings.
/// Run with `cargo test --release -p stratadb-query --test column_stats
/// column_stats_ab -- --ignored --nocapture`.
#[test]
#[ignore = "timing measurement"]
fn column_stats_ab() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let engines: Vec<Engine> = dirs
        .iter()
        .zip([false, true])
        .map(|(d, stats)| {
            let e = open(d.path(), stats);
            // 24 segments; services and latencies drift with time, as in
            // ingest-ordered logs.
            for s in 0..24i64 {
                let evs: Vec<Event> = (0..20_000i64)
                    .map(|i| {
                        let mut ev = Event::new(
                            tenant(),
                            BASE + (s * 20_000 + i) * 1_000_000,
                            BASE + s * 20_000 + i,
                        );
                        ev.service = Some(format!("svc-{:02}", s / 3));
                        ev.body = Some(Value::String(format!("request {i} of batch {s}")));
                        ev.attributes
                            .insert("latency".into(), Value::Int(s * 1000 + i % 1000));
                        ev
                    })
                    .collect();
                e.write_batch(&tenant(), evs).unwrap();
                e.flush().unwrap();
            }
            e
        })
        .collect();
    for (name, sql) in [
        (
            "service_eq",
            "SELECT count(*), max(attributes['latency']) FROM logs WHERE service = 'svc-03'",
        ),
        (
            "attr_range",
            "SELECT count(*) FROM logs WHERE attributes['latency'] >= 21500",
        ),
        (
            "order_limit",
            "SELECT body FROM logs ORDER BY attributes['latency'] DESC LIMIT 10",
        ),
    ] {
        let mut t = [Vec::new(), Vec::new()];
        let mut info = String::new();
        for round in 0..9 {
            for k in 0..2 {
                let with = (round + k) % 2;
                let started = std::time::Instant::now();
                let out = execute(
                    &engines[with].snapshot(&tenant()),
                    sql,
                    &QueryOptions::default(),
                )
                .unwrap();
                t[with].push(started.elapsed().as_secs_f64() * 1e3);
                if with == 1 {
                    info = format!(
                        "{} pruned, {} skipped, {} scanned",
                        out.stats.segments_pruned_stats,
                        out.stats.sources_skipped_by_bound,
                        out.stats.segments_scanned
                    );
                }
            }
        }
        for v in &mut t {
            v.sort_by(f64::total_cmp);
        }
        let (off, on) = (t[0][4], t[1][4]);
        println!(
            "{name:12} no stats {off:8.2} ms | stats {on:8.2} ms ({:.1}x) | {info}",
            off / on
        );
    }
}
