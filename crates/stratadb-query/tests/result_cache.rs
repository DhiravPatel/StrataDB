//! Whole-query result cache (spec STRATA-ARCH-09-001, ADR-0046):
//! - opt-in per query;
//! - a hit returns exactly what execution would;
//! - any change to what the tenant's snapshot sees (write, flush,
//!   compaction) misses, while other tenants' writes do not;
//! - TTL is the asking query's;
//! - EXPLAIN is never cached;
//! - bounds and accounting hold.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::Arc;
use std::time::Duration;

use stratadb_common::memory::MemoryTracker;
use stratadb_common::TenantId;
use stratadb_query::{execute, QueryOptions, QueryOutput, ResultCache};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

fn t(s: &str) -> TenantId {
    TenantId::new(s).unwrap()
}

fn batch(tenant: &TenantId, from: i64, n: i64) -> Vec<Event> {
    (from..from + n)
        .map(|i| {
            let mut ev = Event::new(tenant.clone(), 1_795_170_600_000_000_000 + i * 1_000_000, 1);
            ev.service = Some(format!("svc-{}", i % 4));
            ev.body = Some(Value::String(format!("line {i}")));
            ev
        })
        .collect()
}

fn engine(dir: &std::path::Path) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.compaction.min_inputs = 2;
    o.old_segments_lifetime = Duration::ZERO;
    let e = Engine::open(o).unwrap();
    for k in 0..3 {
        e.write_batch(&t("a"), batch(&t("a"), k * 100, 100))
            .unwrap();
        e.flush().unwrap();
    }
    e.write_batch(&t("a"), batch(&t("a"), 300, 50)).unwrap();
    e
}

fn opts(cache: &Arc<ResultCache>, ttl: Option<Duration>) -> QueryOptions {
    QueryOptions {
        result_cache: Some(Arc::clone(cache)),
        result_cache_ttl: ttl,
        ..QueryOptions::default()
    }
}

fn run(e: &Engine, tenant: &str, sql: &str, o: &QueryOptions) -> QueryOutput {
    execute(&e.snapshot(&t(tenant)), sql, o).unwrap_or_else(|err| panic!("{sql}: {err}"))
}

const HOUR: Option<Duration> = Some(Duration::from_secs(3600));

/// A cached result stands for every row behind it, also those its own run
/// took from cached partials: else its estimate looks wrong by the whole scan.
#[test]
fn a_result_made_of_partials_counts_their_rows() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let cache = Arc::new(ResultCache::new(16 << 20, None));
    let partials = Arc::new(stratadb_query::PartialCache::new(16 << 20, None));
    let with = |ttl| QueryOptions {
        partial_cache: Some(Arc::clone(&partials)),
        ..opts(&cache, ttl)
    };
    let sql = "SELECT service, count(body) AS n FROM logs GROUP BY service";
    let work = |o: &QueryOutput| (o.stats.rows_scanned, o.stats.rows_from_cache);
    // 300 rows in segments, 50 in the memtable.
    let first = run(&e, "a", sql, &with(None));
    assert_eq!(work(&first), (350, 0));
    let second = run(&e, "a", sql, &with(HOUR));
    assert_eq!(work(&second), (50, 300));
    let hit = run(&e, "a", sql, &with(HOUR));
    assert!(hit.stats.result_from_cache);
    assert_eq!(work(&hit), (0, 350));
    assert_eq!(hit.stats.scan_q_error(350), Some(1.0));
}

#[test]
fn hits_are_opt_in_and_identical() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let cache = Arc::new(ResultCache::new(16 << 20, None));
    for sql in [
        "SELECT service, count(*) AS n FROM logs GROUP BY service ORDER BY service",
        "SELECT body, service FROM logs WHERE service = 'svc-1' ORDER BY event_time DESC LIMIT 7",
        "SELECT count(*) FROM logs WHERE body LIKE '%line 3%'",
    ] {
        let plain = run(&e, "a", sql, &QueryOptions::default());
        // A cache but no TTL: not used, not filled.
        let no = run(&e, "a", sql, &opts(&cache, None));
        assert!(!no.stats.result_from_cache);
        let first = run(&e, "a", sql, &opts(&cache, HOUR));
        assert!(!first.stats.result_from_cache);
        let hit = run(&e, "a", sql, &opts(&cache, HOUR));
        assert!(hit.stats.result_from_cache, "{sql}");
        assert_eq!(hit.stats.rows_scanned, 0);
        assert_eq!(hit.stats.rows_from_cache, first.stats.rows_scanned);
        assert_eq!(
            (&hit.columns, &hit.rows),
            (&plain.columns, &plain.rows),
            "{sql}"
        );
    }
    // Whitespace and keyword case do not matter (the key is the plan); a
    // literal does.
    let a = "SELECT count(*) FROM logs WHERE service = 'svc-2'";
    run(&e, "a", a, &opts(&cache, HOUR));
    let spaced = run(
        &e,
        "a",
        "select  count(*)\n from logs where service='svc-2'",
        &opts(&cache, HOUR),
    );
    assert!(spaced.stats.result_from_cache);
    let other = run(
        &e,
        "a",
        "SELECT count(*) FROM logs WHERE service = 'svc-3'",
        &opts(&cache, HOUR),
    );
    assert!(!other.stats.result_from_cache);
    // EXPLAIN is never cached.
    for _ in 0..2 {
        let x = run(
            &e,
            "a",
            &format!("EXPLAIN ANALYZE {a}"),
            &opts(&cache, HOUR),
        );
        assert!(!x.stats.result_from_cache && x.explain.is_some());
    }
}

/// A repeated estimate is still reported as one: 0 means exact.
#[test]
fn a_hit_says_which_values_are_estimates() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let mut events = batch(&t("a"), 1000, 1500);
    for (i, ev) in events.iter_mut().enumerate() {
        ev.attributes.insert("n".into(), Value::Int(i as i64));
    }
    e.write_batch(&t("a"), events).unwrap();
    let cache = Arc::new(ResultCache::new(16 << 20, None));
    let sql = "SELECT approx_top_k(body, 3), approx_count_distinct(body), count(DISTINCT body), \
               approx_quantile(attributes['n'], 0.5) FROM logs";
    let miss = run(&e, "a", sql, &opts(&cache, HOUR));
    let hit = run(&e, "a", sql, &opts(&cache, HOUR));
    assert!(!miss.stats.result_from_cache && hit.stats.result_from_cache);
    assert_eq!(hit.rows, miss.rows);
    let of = |o: &QueryOutput| {
        let s = &o.stats;
        [
            s.top_k_estimated,
            s.distinct_estimated,
            s.distinct_values_held,
            s.quantile_estimated,
            s.quantile_folded,
        ]
    };
    assert_eq!(of(&miss), [1, 1, 1850, 1, 0]);
    assert_eq!(of(&hit), of(&miss));
}

#[test]
fn any_change_the_tenant_can_see_misses_and_others_do_not() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let cache = Arc::new(ResultCache::new(16 << 20, None));
    let sql = "SELECT service, count(*) FROM logs GROUP BY service ORDER BY service";
    let check = |e: &Engine, expect_hit: bool, why: &str| {
        let got = run(e, "a", sql, &opts(&cache, HOUR));
        assert_eq!(got.stats.result_from_cache, expect_hit, "{why}");
        assert_eq!(
            got.rows,
            run(e, "a", sql, &QueryOptions::default()).rows,
            "{why}"
        );
    };
    check(&e, false, "first run");
    check(&e, true, "repeat");
    // The same query from another tenant never sees a's result.
    let b = run(&e, "b", sql, &opts(&cache, HOUR));
    assert!(!b.stats.result_from_cache);
    assert!(b.rows.is_empty(), "{:?}", b.rows);
    // Another tenant writes, flushes: a's view is unchanged.
    e.write_batch(&t("b"), batch(&t("b"), 0, 10)).unwrap();
    check(&e, true, "other tenant's write");
    // a writes one row: new memtable row count and sequence.
    e.write_batch(&t("a"), batch(&t("a"), 1000, 1)).unwrap();
    check(&e, false, "own write");
    check(&e, true, "repeat after own write");
    // Flush: same rows, new identities (conservative miss).
    e.flush().unwrap();
    check(&e, false, "flush");
    check(&e, true, "repeat after flush");
    e.compact().unwrap();
    check(&e, false, "compaction");
    check(&e, true, "repeat after compaction");
}

#[test]
fn ttl_and_limits_are_the_asking_querys() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let cache = Arc::new(ResultCache::new(16 << 20, None));
    let sql = "SELECT body FROM logs ORDER BY event_time LIMIT 40";
    run(&e, "a", sql, &opts(&cache, HOUR));
    std::thread::sleep(Duration::from_millis(5));
    // Older than this query's TTL: recomputed (and re-cached).
    let fresh = run(&e, "a", sql, &opts(&cache, Some(Duration::from_millis(1))));
    assert!(!fresh.stats.result_from_cache);
    let hit = run(&e, "a", sql, &opts(&cache, HOUR));
    assert!(hit.stats.result_from_cache && hit.stats.result_cache_age < Duration::from_secs(60));
    // A smaller result limit still applies to a hit.
    let strict = QueryOptions {
        max_result_rows: 10,
        ..opts(&cache, HOUR)
    };
    let err = execute(&e.snapshot(&t("a")), sql, &strict).unwrap_err();
    assert!(err.to_string().contains("more than 10 rows"), "{err}");
    assert!(!err.is_retryable());
}

#[test]
fn the_cache_is_bounded_and_charges_its_memory_region() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let region = MemoryTracker::root("cache", 0);
    let cache = Arc::new(ResultCache::new(1 << 20, Some(Arc::clone(&region))));
    run(&e, "a", "SELECT count(*) FROM logs", &opts(&cache, HOUR));
    let s = cache.stats();
    assert_eq!(s.entries, 1);
    assert_eq!(region.used(), s.bytes as u64);
    // A result over 1/16 of the capacity is not cached.
    let small = Arc::new(ResultCache::new(4096, None));
    let big = "SELECT body FROM logs";
    run(&e, "a", big, &opts(&small, HOUR));
    assert!(
        !run(&e, "a", big, &opts(&small, HOUR))
            .stats
            .result_from_cache
    );
    // Elastic budget (ADR-0058): a cut releases what left; restoring the
    // budget lets the cache refill.
    use stratadb_common::cachepool::Reclaimable;
    let held = cache.held_bytes();
    assert!(held > 0);
    assert_eq!(cache.set_budget(0), held);
    assert_eq!(region.used(), 0);
    assert!(
        !run(&e, "a", "SELECT count(*) FROM logs", &opts(&cache, HOUR))
            .stats
            .result_from_cache
    );
    assert_eq!(cache.budget_bytes(), 0);
    cache.set_budget(u64::MAX);
    assert_eq!(cache.budget_bytes(), cache.capacity_bytes());
    run(&e, "a", "SELECT count(*) FROM logs", &opts(&cache, HOUR));
    assert_eq!(region.used(), cache.held_bytes());
    assert!(region.used() > 0);
    drop(cache);
    assert_eq!(region.used(), 0);
}

/// Hit latency vs execution. Run with `cargo test --release -p
/// stratadb-query --test result_cache result_cache_ab -- --ignored
/// --nocapture`.
#[test]
#[ignore = "timing measurement"]
fn result_cache_ab() {
    let d = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(d.path());
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    for k in 0..20 {
        e.write_batch(&t("a"), batch(&t("a"), k * 25_000, 25_000))
            .unwrap();
        e.flush().unwrap();
    }
    let cache = Arc::new(ResultCache::new(64 << 20, None));
    for (name, sql) in [
        (
            "group_by",
            "SELECT service, count(*), min(body) FROM logs GROUP BY service",
        ),
        (
            "top_k",
            "SELECT body, service FROM logs ORDER BY body DESC LIMIT 100",
        ),
        (
            "count_like",
            "SELECT count(*) FROM logs WHERE body LIKE '%9999%'",
        ),
    ] {
        let mut ms = [Vec::new(), Vec::new()];
        for round in 0..11 {
            for k in 0..2 {
                let cached = (round + k) % 2 == 0;
                let o = if cached {
                    opts(&cache, HOUR)
                } else {
                    QueryOptions::default()
                };
                let started = std::time::Instant::now();
                let out = execute(&e.snapshot(&t("a")), sql, &o).unwrap();
                ms[usize::from(cached)].push(started.elapsed().as_secs_f64() * 1e6);
                std::hint::black_box(out.rows.len());
            }
        }
        for v in &mut ms {
            v.drain(..1);
            v.sort_by(f64::total_cmp);
        }
        let (off, on) = (ms[0][ms[0].len() / 2], ms[1][ms[1].len() / 2]);
        println!(
            "{name:10} executed {off:9.1} us  cached {on:7.1} us  ({:.0}x)",
            off / on
        );
    }
}
