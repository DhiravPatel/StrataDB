//! `approx_count_distinct(x)` (spec IV.66, ADR-0050):
//! - exact up to 256 distinct values, then within a few standard errors;
//! - `5` and `5.0` are one value (as under `=`); null and missing are not
//!   counted; no rows give 0;
//! - results are identical, bit for bit, whatever the parallelism, the
//!   partial cache (miss or hit), the metadata path or a compaction;
//! - the sketches are charged to the query's memory limit;
//! - `stats.distinct_estimated` says which values are estimates;
//! - parse errors for `*`, no argument and nesting.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use stratadb_common::memory::MemoryTracker;
use stratadb_common::{ErrorKind, TenantId};
use stratadb_query::{
    execute, PartialCache, QueryOptions, QueryOutput, APPROX_DISTINCT_EXACT_MAX,
    APPROX_DISTINCT_RSE,
};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;
const SEGMENTS: i64 = 6;
const ROWS: i64 = 2000;
const MEMTABLE: i64 = 1000;
const TOTAL: i64 = SEGMENTS * ROWS + MEMTABLE;

fn tenant() -> TenantId {
    TenantId::new("acd").unwrap()
}

/// Row `n`:
/// - `service` `svc-{n % 5}`; `user` `u{n % 3000}` (so each service has
///   600 users);
/// - `small` `n % 200` (exact range); `g` `n % 40` with `id` = `n`
///   (325 distinct ids per group: estimated);
/// - `num` `n % 50` as an integer on even rows and a float on odd ones;
/// - `opt` `n % 7` on every third row, null on some others, else missing.
fn event(n: i64) -> Event {
    let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
    ev.service = Some(format!("svc-{}", n % 5));
    let a = &mut ev.attributes;
    a.insert("user".into(), Value::String(format!("u{}", n % 3000)));
    a.insert("small".into(), Value::Int(n % 200));
    a.insert("g".into(), Value::Int(n % 40));
    a.insert("id".into(), Value::Int(n));
    let k = n % 50;
    a.insert(
        "num".into(),
        if n % 2 == 0 {
            Value::Int(k)
        } else {
            Value::Float(k as f64)
        },
    );
    if n % 3 == 0 {
        a.insert("opt".into(), Value::Int(n % 7));
    } else if n % 3 == 1 {
        a.insert("opt".into(), Value::Null);
    }
    ev
}

fn engine(dir: &std::path::Path) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.compaction.min_inputs = 2;
    o.old_segments_lifetime = std::time::Duration::ZERO;
    let e = Engine::open(o).unwrap();
    for s in 0..SEGMENTS {
        e.write_batch(&tenant(), (s * ROWS..(s + 1) * ROWS).map(event).collect())
            .unwrap();
        e.flush().unwrap();
    }
    e.write_batch(&tenant(), (SEGMENTS * ROWS..TOTAL).map(event).collect())
        .unwrap();
    e
}

fn run(e: &Engine, sql: &str, opts: &QueryOptions) -> QueryOutput {
    execute(&e.snapshot(&tenant()), sql, opts).unwrap()
}

fn sequential() -> QueryOptions {
    QueryOptions {
        parallelism: 1,
        ..QueryOptions::default()
    }
}

fn int(v: &Option<Value>) -> i64 {
    match v {
        Some(Value::Int(i)) => *i,
        other => panic!("expected an integer, got {other:?}"),
    }
}

fn within(est: i64, truth: i64) -> bool {
    // Four standard errors: a false failure about once in 16,000 runs, and
    // the data are fixed, so a pass is reproducible.
    (est - truth).abs() as f64 <= 4.0 * APPROX_DISTINCT_RSE * truth as f64
}

#[test]
fn exact_in_range_and_accurate_beyond() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let o = sequential();
    let out = run(
        &e,
        "SELECT approx_count_distinct(attributes['small']), \
         approx_count_distinct(attributes['num']), \
         approx_count_distinct(attributes['opt']), \
         approx_count_distinct(service), \
         approx_count_distinct(attributes['user']), \
         approx_count_distinct(attributes['id']), \
         approx_count_distinct(attributes['nope']) FROM logs",
        &o,
    );
    let r = &out.rows[0];
    assert_eq!(int(&r[0]), 200, "exact in range");
    assert_eq!(int(&r[1]), 50, "5 and 5.0 are one value");
    assert_eq!(int(&r[2]), 7, "nulls and missing values are not counted");
    assert_eq!(int(&r[3]), 5);
    assert!(within(int(&r[4]), 3000), "{:?}", r[4]);
    assert!(within(int(&r[5]), TOTAL), "{:?}", r[5]);
    assert_eq!(int(&r[6]), 0, "no values: 0, not null");
    assert_eq!(out.stats.distinct_estimated, 2, "user and id are estimates");
    assert_eq!(APPROX_DISTINCT_EXACT_MAX, 256);

    // Exactly at and just past the boundary, against the true counts.
    for (cond, truth) in [
        ("attributes['id'] < 256", 256),
        ("attributes['id'] < 257", 257),
    ] {
        let out = run(
            &e,
            &format!("SELECT approx_count_distinct(attributes['id']) FROM logs WHERE {cond}"),
            &o,
        );
        let got = int(&out.rows[0][0]);
        if truth <= 256 {
            assert_eq!(got, truth, "{cond}: exact");
            assert_eq!(out.stats.distinct_estimated, 0);
        } else {
            // One past the exact range: estimated, and never below it.
            assert!(within(got, truth) && got > 256, "{cond}: {got}");
            assert_eq!(out.stats.distinct_estimated, 1);
        }
    }

    // No rows at all.
    let out = run(
        &e,
        "SELECT approx_count_distinct(service) FROM logs WHERE service = 'none'",
        &o,
    );
    assert_eq!(int(&out.rows[0][0]), 0);
}

#[test]
fn grouped_counts_are_accurate() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let out = run(
        &e,
        "SELECT service, approx_count_distinct(attributes['user']), count(*) \
         FROM logs GROUP BY service ORDER BY service",
        &sequential(),
    );
    assert_eq!(out.rows.len(), 5);
    for r in &out.rows {
        assert!(within(int(&r[1]), 600), "{r:?}");
    }
    // Groups with few values are exact: each `g` has 7 or 8 `small` values.
    let truth: BTreeMap<i64, BTreeSet<i64>> = (0..TOTAL).fold(BTreeMap::new(), |mut m, n| {
        m.entry(n % 40).or_default().insert(n % 200);
        m
    });
    let out = run(
        &e,
        "SELECT attributes['g'], approx_count_distinct(attributes['small']) \
         FROM logs GROUP BY attributes['g']",
        &sequential(),
    );
    assert_eq!(out.rows.len(), 40);
    for r in &out.rows {
        assert_eq!(int(&r[1]), truth[&int(&r[0])].len() as i64, "{r:?}");
    }
    assert_eq!(out.stats.distinct_estimated, 0);
    // ORDER BY the estimate with LIMIT (top-k on aggregate values).
    let out = run(
        &e,
        "SELECT attributes['g'], approx_count_distinct(attributes['id']) AS n \
         FROM logs GROUP BY attributes['g'] ORDER BY n DESC LIMIT 3",
        &sequential(),
    );
    assert_eq!(out.rows.len(), 3);
    assert!(int(&out.rows[0][1]) >= int(&out.rows[2][1]));
}

#[test]
fn results_do_not_depend_on_the_execution_path() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    // 40 groups (`g` determines `service`): exact and estimated states.
    let sql = "SELECT service, attributes['g'], \
               approx_count_distinct(attributes['user']), \
               approx_count_distinct(attributes['id']), \
               approx_count_distinct(attributes['small']), count(*) \
               FROM logs GROUP BY service, attributes['g'] \
               ORDER BY service, attributes['g']";
    let base = run(&e, sql, &sequential());
    assert_eq!(base.rows.len(), 40);
    assert!(base.stats.distinct_estimated > 0);
    let cache = Arc::new(PartialCache::new(64 << 20, None));
    let variants = [
        QueryOptions {
            parallelism: 4,
            target_ms_per_worker: 0.0,
            ..QueryOptions::default()
        },
        QueryOptions {
            parallelism: 3,
            target_ms_per_worker: 0.0,
            enable_metadata_aggregates: false,
            enable_vectorized: false,
            enable_dense_groups: false,
            ..QueryOptions::default()
        },
        QueryOptions {
            parallelism: 4,
            target_ms_per_worker: 0.0,
            partial_cache: Some(Arc::clone(&cache)),
            ..QueryOptions::default()
        },
    ];
    for (i, o) in variants.iter().enumerate() {
        assert_eq!(run(&e, sql, o).rows, base.rows, "variant {i}");
    }
    // The cache variant again: answered from cached partials.
    let hit = run(&e, sql, &variants[2]);
    assert!(hit.stats.partials_from_cache > 0);
    assert_eq!(hit.rows, base.rows, "cache hit");
    // The cache is charged the sketches' heap: per segment and group, 50
    // users and 50 ids held as exact 8-byte hashes.
    let held = cache.stats().bytes;
    assert!(held >= (SEGMENTS * 40 * 2 * 50 * 8) as usize, "{held}");
    // Compaction rewrites segments; the values, so the sketches, are the same.
    e.compact().unwrap();
    assert_eq!(
        run(&e, sql, &sequential()).rows,
        base.rows,
        "after compaction"
    );
}

#[test]
fn sketches_are_charged_to_the_memory_limit() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let opts = |limit: usize| QueryOptions {
        max_memory_bytes: limit,
        memory: Some(MemoryTracker::root("query", 0)),
        parallelism: 1,
        ..QueryOptions::default()
    };
    let grouped =
        |agg: &str| format!("SELECT attributes['g'], {agg} FROM logs GROUP BY attributes['g']");
    // 40 groups × 4 KiB of registers: well under 1 MiB, over 64 KiB.
    let ok = run(
        &e,
        &grouped("approx_count_distinct(attributes['id'])"),
        &opts(8 << 20),
    );
    assert_eq!(ok.stats.distinct_estimated, 40);
    assert!(
        ok.stats.peak_memory_bytes >= 40 * 4096,
        "{}",
        ok.stats.peak_memory_bytes
    );
    let counted = run(&e, &grouped("count(attributes['id'])"), &opts(8 << 20));
    assert!(counted.stats.peak_memory_bytes < 40 * 4096 / 2);
    // A limit the plain count fits in, with its column batches (≈ 152 KiB
    // here), but not the sketches on top.
    let limit = 240 << 10;
    run(&e, &grouped("count(attributes['id'])"), &opts(limit));
    let err = execute(
        &e.snapshot(&tenant()),
        &grouped("approx_count_distinct(attributes['id'])"),
        &opts(limit),
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ResourceExhausted, "{err}");
    assert!(err.to_string().contains("MEMORY_LIMIT_EXCEEDED"), "{err}");

    // In parallel, each segment's partial holds exact lists (50 ids per
    // group); merging them builds the 4 KiB registers, which are charged
    // too.
    let par = QueryOptions {
        parallelism: 4,
        target_ms_per_worker: 0.0,
        ..opts(8 << 20)
    };
    let ok = run(
        &e,
        &grouped("approx_count_distinct(attributes['id'])"),
        &par,
    );
    assert_eq!(ok.stats.distinct_estimated, 40);
    assert!(
        ok.stats.peak_memory_bytes >= 40 * 4096,
        "{}",
        ok.stats.peak_memory_bytes
    );
}

#[test]
fn parse_errors() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    for sql in [
        "SELECT approx_count_distinct(*) FROM logs",
        "SELECT approx_count_distinct() FROM logs",
        "SELECT approx_count_distinct(count(*)) FROM logs",
    ] {
        let err = execute(&e.snapshot(&tenant()), sql, &sequential()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "{sql}: {err}");
    }
    // Case-insensitive, and usable in EXPLAIN.
    let out = run(
        &e,
        "EXPLAIN SELECT APPROX_COUNT_DISTINCT(service) FROM logs",
        &sequential(),
    );
    let text = out.explain.unwrap_or_default();
    assert!(
        text.contains("approx_count_distinct exact up to 256")
            && text.contains("HyperLogLog (precision 12, standard error 1.62%"),
        "{text}"
    );
    let out = run(
        &e,
        "EXPLAIN ANALYZE SELECT approx_count_distinct(attributes['id']) FROM logs",
        &sequential(),
    );
    let text = out.explain.unwrap_or_default();
    assert!(text.contains("; 1 results estimated"), "{text}");
}

/// A/B for the report (`benchmarks/reports/2026-12-03-approx-count-distinct.md`):
/// `cargo test --release -p stratadb-query --test approx_distinct approx_distinct_ab -- --ignored --nocapture`.
/// 20 segments × 20,000 rows; queries interleaved, 7 rounds, median.
#[test]
#[ignore = "benchmark; run in release"]
fn approx_distinct_ab() {
    const SEGS: i64 = 20;
    const PER: i64 = 20_000;
    let d = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(d.path());
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    let mix = |mut z: u64| {
        z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    for s in 0..SEGS {
        let evs = (s * PER..(s + 1) * PER)
            .map(|n| {
                let r = mix(n as u64);
                let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
                ev.service = Some(format!("svc-{}", r % 8));
                let a = &mut ev.attributes;
                a.insert(
                    "user".into(),
                    Value::String(format!("u{}", (r >> 8) % 100_000)),
                );
                a.insert(
                    "status".into(),
                    Value::Int([200, 404, 500][((r >> 40) % 3) as usize]),
                );
                a.insert("id".into(), Value::Int(n));
                ev
            })
            .collect();
        e.write_batch(&tenant(), evs).unwrap();
        e.flush().unwrap();
    }
    let truth_users: BTreeSet<u64> = (0..SEGS * PER)
        .map(|n| (mix(n as u64) >> 8) % 100_000)
        .collect();
    let queries = [
        (
            "count(user)",
            "SELECT count(attributes['user']) FROM logs".to_owned(),
        ),
        (
            "acd(user)",
            "SELECT approx_count_distinct(attributes['user']) FROM logs".to_owned(),
        ),
        (
            "acd(id)",
            "SELECT approx_count_distinct(attributes['id']) FROM logs".to_owned(),
        ),
        (
            "acd(status)",
            "SELECT approx_count_distinct(attributes['status']) FROM logs".to_owned(),
        ),
        (
            "exact: GROUP BY user",
            "SELECT attributes['user'], count(*) FROM logs GROUP BY attributes['user']".to_owned(),
        ),
        (
            "svc, count(user)",
            "SELECT service, count(attributes['user']) FROM logs GROUP BY service".to_owned(),
        ),
        (
            "svc, acd(user)",
            "SELECT service, approx_count_distinct(attributes['user']) FROM logs GROUP BY service"
                .to_owned(),
        ),
    ];
    for par in [1usize, 4] {
        let o = QueryOptions {
            parallelism: par,
            max_memory_bytes: 1 << 30,
            ..QueryOptions::default()
        };
        let mut times: Vec<Vec<f64>> = vec![Vec::new(); queries.len()];
        let mut last: Vec<Option<QueryOutput>> = vec![None; queries.len()];
        for _round in 0..7 {
            for (i, (_, sql)) in queries.iter().enumerate() {
                let t = std::time::Instant::now();
                let out = run(&e, sql, &o);
                times[i].push(t.elapsed().as_secs_f64() * 1e3);
                last[i] = Some(out);
            }
        }
        println!("parallelism {par}");
        for (i, (name, _)) in queries.iter().enumerate() {
            let mut t = times[i].clone();
            t.sort_by(f64::total_cmp);
            let out = last[i].as_ref().unwrap();
            let shown = if out.rows.len() == 1 {
                format!("{:?}", out.rows[0].last().unwrap())
            } else {
                format!("{} rows", out.rows.len())
            };
            println!(
                "  {name:24} median {:7.2} ms  min {:7.2}  max {:7.2}  peak mem {:>9} B  {shown}",
                t[3], t[0], t[6], out.stats.peak_memory_bytes
            );
        }
    }
    println!(
        "true distinct users {}, ids {}",
        truth_users.len(),
        SEGS * PER
    );
}
