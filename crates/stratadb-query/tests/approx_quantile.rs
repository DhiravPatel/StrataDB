//! `approx_quantile(x, q)` (spec IV.66, ADR-0056):
//! - the value at position ⌊q·(n − 1)⌋ of the sorted numeric values: exact
//!   up to 256 values per group, then within 1% relative error;
//! - integers, unsigned integers and floats mix; null, missing and NaN are
//!   skipped; strings and booleans are type errors; no values give null;
//! - results are identical, bit for bit, whatever the parallelism, the
//!   partial cache (miss or hit), the argument path or a compaction;
//! - `q` is part of the cached partial's key: p50 and p99 never share;
//! - the sketches are charged to the query's memory limit;
//! - `stats.quantile_estimated` says which values are estimates;
//! - parse errors for a missing, non-literal or out-of-range `q`.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;
use std::sync::Arc;

use stratadb_common::memory::MemoryTracker;
use stratadb_common::{ErrorKind, TenantId};
use stratadb_query::{
    execute, PartialCache, QueryOptions, QueryOutput, APPROX_QUANTILE_ALPHA,
    APPROX_QUANTILE_EXACT_MAX,
};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;
const SEGMENTS: i64 = 6;
const ROWS: i64 = 2000;
const MEMTABLE: i64 = 1000;
const TOTAL: i64 = SEGMENTS * ROWS + MEMTABLE;

fn tenant() -> TenantId {
    TenantId::new("aq").unwrap()
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Row `n`:
/// - `service` `svc-{n % 5}`; `g` `n % 40` (325 rows per group: estimated);
///   `small` `n % 200` as group key (65 rows per group: exact);
/// - `lat`: a long-tailed latency in ms, as an integer on even rows, a
///   float on odd ones and an unsigned integer on every seventh;
/// - `opt`: a number on every third row, null on some others, NaN on a
///   few, else missing;
/// - `word`: a string, for the type error.
fn event(n: i64) -> Event {
    let r = mix(n as u64);
    let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
    ev.service = Some(format!("svc-{}", n % 5));
    let a = &mut ev.attributes;
    a.insert("g".into(), Value::Int(n % 40));
    a.insert("small".into(), Value::Int(n % 200));
    // Long tail: 1 ms to ~10 s.
    let u = (r % 1_000_000) as f64 / 1_000_000.0;
    let lat = 10f64.powf(4.0 * u * u);
    a.insert(
        "lat".into(),
        if n % 7 == 0 {
            Value::UInt(lat as u64)
        } else if n % 2 == 0 {
            Value::Int(lat as i64)
        } else {
            Value::Float(lat)
        },
    );
    match n % 6 {
        0 | 3 => {
            a.insert("opt".into(), Value::Float((r % 1000) as f64 - 500.0));
        }
        1 => {
            a.insert("opt".into(), Value::Null);
        }
        5 if n % 4 == 1 => {
            a.insert("opt".into(), Value::Float(f64::NAN));
        }
        _ => {}
    }
    a.insert("word".into(), Value::String(format!("w{}", n % 3)));
    ev
}

/// The numeric values of an attribute as `f64`, as the aggregate reads them.
fn num(ev: &Event, key: &str) -> Option<f64> {
    match ev.attributes.get(key)? {
        Value::Int(v) => Some(*v as f64),
        Value::UInt(v) => Some(*v as f64),
        Value::Float(v) if !v.is_nan() => Some(*v),
        _ => None,
    }
}

/// The exact answer: position ⌊q·(n − 1)⌋ of the sorted values.
fn exact(mut v: Vec<f64>, q: f64) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let r = ((q * (v.len() - 1) as f64).floor() as usize).min(v.len() - 1);
    Some(v[r])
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
    execute(&e.snapshot(&tenant()), sql, opts).unwrap_or_else(|err| panic!("{sql}: {err}"))
}

fn sequential() -> QueryOptions {
    QueryOptions {
        parallelism: 1,
        ..QueryOptions::default()
    }
}

fn float(v: &Option<Value>) -> f64 {
    match v {
        Some(Value::Float(f)) => *f,
        other => panic!("expected a float, got {other:?}"),
    }
}

fn within(got: f64, want: f64) -> bool {
    (got - want).abs() <= APPROX_QUANTILE_ALPHA * want.abs() * (1.0 + 1e-9)
}

const QS: [f64; 6] = [0.0, 0.5, 0.9, 0.95, 0.99, 1.0];

#[test]
fn exact_in_range_and_within_one_percent_beyond() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let evs: Vec<Event> = (0..TOTAL).map(event).collect();
    for q in QS {
        // 200 groups of 65 values: exact, bit for bit.
        let sql = format!(
            "SELECT attributes['small'], approx_quantile(attributes['lat'], {q}) FROM logs \
             GROUP BY attributes['small'] ORDER BY attributes['small']"
        );
        let out = run(&e, &sql, &sequential());
        assert_eq!(out.rows.len(), 200);
        assert_eq!(out.stats.quantile_estimated, 0, "{sql}");
        let mut by: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
        for ev in &evs {
            if let (Some(Value::Int(k)), Some(x)) = (ev.attributes.get("small"), num(ev, "lat")) {
                by.entry(*k).or_default().push(x);
            }
        }
        for (row, (k, v)) in out.rows.iter().zip(by) {
            assert_eq!(row[0], Some(Value::Int(k)));
            assert_eq!(
                float(&row[1]).to_bits(),
                exact(v, q).unwrap().to_bits(),
                "{sql}: {k}"
            );
        }

        // 40 groups of 325 values, and the whole table: estimates within α.
        let sql = format!(
            "SELECT attributes['g'], approx_quantile(attributes['lat'], {q}) FROM logs \
             GROUP BY attributes['g'] ORDER BY attributes['g']"
        );
        let out = run(&e, &sql, &sequential());
        assert_eq!(out.stats.quantile_estimated, 40, "{sql}");
        assert_eq!(out.stats.quantile_folded, 0, "{sql}");
        let mut by: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
        for ev in &evs {
            if let (Some(Value::Int(k)), Some(x)) = (ev.attributes.get("g"), num(ev, "lat")) {
                by.entry(*k).or_default().push(x);
            }
        }
        for (row, (k, v)) in out.rows.iter().zip(by) {
            let (got, want) = (float(&row[1]), exact(v, q).unwrap());
            assert!(within(got, want), "{sql}: group {k}: {got} vs {want}");
        }
        let all = run(
            &e,
            &format!("SELECT approx_quantile(attributes['lat'], {q}) FROM logs"),
            &sequential(),
        );
        let want = exact(evs.iter().filter_map(|ev| num(ev, "lat")).collect(), q).unwrap();
        assert!(within(float(&all.rows[0][0]), want), "q {q}");
        assert_eq!(all.stats.quantile_estimated, 1);
    }
}

#[test]
fn nulls_missing_nan_and_types() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let evs: Vec<Event> = (0..TOTAL).map(event).collect();
    // `opt`: null, missing and NaN skipped.
    let vals: Vec<f64> = evs.iter().filter_map(|ev| num(ev, "opt")).collect();
    assert!(vals.len() < TOTAL as usize / 2);
    let out = run(
        &e,
        "SELECT approx_quantile(attributes['opt'], 0.5), count(attributes['opt']) FROM logs",
        &sequential(),
    );
    assert!(within(float(&out.rows[0][0]), exact(vals, 0.5).unwrap()));
    // No values at all: null.
    let out = run(
        &e,
        "SELECT approx_quantile(attributes['absent'], 0.5) FROM logs",
        &sequential(),
    );
    assert_eq!(out.rows[0][0], Some(Value::Null));
    let out = run(
        &e,
        "SELECT approx_quantile(attributes['lat'], 0.5) FROM logs WHERE service = 'none'",
        &sequential(),
    );
    assert_eq!(out.rows[0][0], Some(Value::Null));
    // Computed arguments: numbers are fine, strings and booleans are not.
    for sql in [
        "SELECT approx_quantile(attributes['word'], 0.5) FROM logs",
        "SELECT approx_quantile(service, 0.5) FROM logs",
        "SELECT approx_quantile(attributes['lat'] > 5, 0.5) FROM logs",
    ] {
        let err = execute(&e.snapshot(&tenant()), sql, &sequential()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "{sql}: {err}");
        assert!(err.to_string().contains("approx_quantile"), "{sql}: {err}");
    }
    // The output column is named after the call, `q` included.
    let out = run(
        &e,
        "SELECT approx_quantile(attributes['lat'], 0.95) FROM logs",
        &sequential(),
    );
    assert_eq!(
        out.columns,
        vec!["approx_quantile(attributes['lat'], 0.95)"]
    );
}

#[test]
fn results_do_not_depend_on_the_execution_path() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    // 40 groups: estimated states; `small` alone would be exact.
    let sql = "SELECT service, attributes['g'], \
               approx_quantile(attributes['lat'], 0.5), \
               approx_quantile(attributes['lat'], 0.99), \
               approx_quantile(attributes['opt'], 0.9), count(*) \
               FROM logs GROUP BY service, attributes['g'] \
               ORDER BY service, attributes['g']";
    let base = run(&e, sql, &sequential());
    assert_eq!(base.rows.len(), 40);
    assert!(base.stats.quantile_estimated > 0);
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
            enable_arg_refs: false,
            enable_vectorized: false,
            enable_dense_groups: false,
            enable_group_presize: false,
            ..QueryOptions::default()
        },
        QueryOptions {
            parallelism: 4,
            target_ms_per_worker: 0.0,
            partial_cache: Some(Arc::clone(&cache)),
            ..QueryOptions::default()
        },
    ];
    // `{:?}` so floats compare bit for bit.
    let same = |a: &QueryOutput, what: &str| {
        assert_eq!(
            format!("{:?}", a.rows),
            format!("{:?}", base.rows),
            "{what}"
        );
    };
    for (i, o) in variants.iter().enumerate() {
        same(&run(&e, sql, o), &format!("variant {i}"));
    }
    let hit = run(&e, sql, &variants[2]);
    assert!(hit.stats.partials_from_cache > 0);
    same(&hit, "cache hit");
    // The cache is charged the sketches' heap: per segment and group, about
    // 50 values per `approx_quantile` call held as exact 8-byte floats.
    let held = cache.stats().bytes;
    assert!(held >= (SEGMENTS * 40 * 3 * 40 * 8) as usize, "{held}");
    // The cached partials of another `q` are not reused for this one.
    let p50 = "SELECT approx_quantile(attributes['lat'], 0.5) FROM logs";
    let p99 = "SELECT approx_quantile(attributes['lat'], 0.99) FROM logs";
    let (a, b) = (run(&e, p50, &variants[2]), run(&e, p99, &variants[2]));
    assert_ne!(a.rows, b.rows);
    assert_eq!(
        b.stats.partials_from_cache, 0,
        "p99 must not hit p50's partials"
    );
    assert_eq!(
        format!("{:?}", run(&e, p99, &sequential()).rows),
        format!("{:?}", b.rows)
    );
    // Compaction rewrites segments; the values, so the sketches, are the same.
    e.compact().unwrap();
    same(&run(&e, sql, &sequential()), "after compaction");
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
    let grouped = |agg: &str| {
        format!("SELECT attributes['small'], {agg} FROM logs GROUP BY attributes['small']")
    };
    // 200 groups × 65 values kept exactly (8 bytes each, by capacity).
    let ok = run(
        &e,
        &grouped("approx_quantile(attributes['lat'], 0.5)"),
        &opts(8 << 20),
    );
    assert!(
        ok.stats.peak_memory_bytes >= 200 * 65 * 8,
        "{}",
        ok.stats.peak_memory_bytes
    );
    let counted = run(&e, &grouped("count(attributes['lat'])"), &opts(8 << 20));
    assert!(counted.stats.peak_memory_bytes + 200 * 65 * 8 <= ok.stats.peak_memory_bytes);
    // In parallel, the partials' exact lists merge into bins (40 groups of
    // 325 values), and the merged states are charged too.
    let par = QueryOptions {
        parallelism: 4,
        target_ms_per_worker: 0.0,
        ..opts(8 << 20)
    };
    let g = "SELECT attributes['g'], approx_quantile(attributes['lat'], 0.5) FROM logs \
             GROUP BY attributes['g']";
    let seq = run(&e, g, &opts(8 << 20));
    let ok = run(&e, g, &par);
    assert_eq!(ok.stats.quantile_estimated, 40);
    // Merged bins: at least the fixed header per group.
    assert!(
        ok.stats.peak_memory_bytes >= seq.stats.peak_memory_bytes.min(40 * 64),
        "{} vs {}",
        ok.stats.peak_memory_bytes,
        seq.stats.peak_memory_bytes
    );
    // A limit the count fits in, but not the sketches on top.
    let limit = counted.stats.peak_memory_bytes + 200 * 65 * 4;
    let limit = limit.max(240 << 10);
    run(&e, &grouped("count(attributes['lat'])"), &opts(limit));
    let err = execute(
        &e.snapshot(&tenant()),
        &grouped(
            "approx_quantile(attributes['lat'], 0.5), approx_quantile(attributes['lat'], 0.9), \
             approx_quantile(attributes['lat'], 0.99)",
        ),
        &opts(limit),
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ResourceExhausted, "{err}");
}

#[test]
fn parse_errors_and_explain() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    for sql in [
        "SELECT approx_quantile(attributes['lat']) FROM logs",
        "SELECT approx_quantile(attributes['lat'], 1.5) FROM logs",
        "SELECT approx_quantile(attributes['lat'], -0.5) FROM logs",
        "SELECT approx_quantile(attributes['lat'], 'x') FROM logs",
        "SELECT approx_quantile(attributes['lat'], attributes['g']) FROM logs",
        "SELECT approx_quantile(*, 0.5) FROM logs",
        "SELECT approx_quantile(count(*), 0.5) FROM logs",
    ] {
        let err = execute(&e.snapshot(&tenant()), sql, &sequential()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "{sql}: {err}");
    }
    // Integer q (0 and 1) and case-insensitive names are accepted.
    let out = run(
        &e,
        "SELECT APPROX_QUANTILE(attributes['lat'], 0), approx_quantile(attributes['lat'], 1) FROM logs",
        &sequential(),
    );
    let evs: Vec<Event> = (0..TOTAL).map(event).collect();
    let vals: Vec<f64> = evs.iter().filter_map(|ev| num(ev, "lat")).collect();
    assert!(within(
        float(&out.rows[0][0]),
        exact(vals.clone(), 0.0).unwrap()
    ));
    assert!(within(float(&out.rows[0][1]), exact(vals, 1.0).unwrap()));
    let out = run(
        &e,
        "EXPLAIN ANALYZE SELECT approx_quantile(attributes['lat'], 0.99) FROM logs",
        &sequential(),
    );
    let text = out.explain.unwrap_or_default();
    assert!(
        text.contains("approx_quantile exact up to 256 values, then DDSketch (relative error 1%")
            && text.contains("; 1 results estimated, 0 with folded bins"),
        "{text}"
    );
    assert_eq!(APPROX_QUANTILE_EXACT_MAX, 256);
}

/// Cost and accuracy for the report (`benchmarks/reports/2026-12-04-approx-quantile.md`):
/// `cargo test --release -p stratadb-query --test approx_quantile approx_quantile_ab -- --ignored --nocapture`.
/// 20 segments × 20,000 rows; `avg` and `approx_quantile` of the same column
/// alternate, 9 rounds; then the worst relative error against exact answers.
#[test]
#[ignore = "benchmark; run in release"]
fn approx_quantile_ab() {
    let d = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(d.path());
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    let (segs, per) = (20i64, 20_000i64);
    for s in 0..segs {
        e.write_batch(&tenant(), (s * per..(s + 1) * per).map(event).collect())
            .unwrap();
        e.flush().unwrap();
    }
    let shapes = [
        ("global", "", ""),
        (
            "40 groups",
            "attributes['g'], ",
            " GROUP BY attributes['g']",
        ),
        (
            "200 groups",
            "attributes['small'], ",
            " GROUP BY attributes['small']",
        ),
    ];
    for par in [1usize, 4] {
        let opts = QueryOptions {
            parallelism: par,
            max_memory_bytes: 1 << 30,
            ..QueryOptions::default()
        };
        for (name, key, group) in shapes {
            let q = |agg: &str| format!("SELECT {key}{agg} FROM logs{group}");
            let sqls = [
                q("avg(attributes['lat'])"),
                q("approx_quantile(attributes['lat'], 0.99)"),
                q("approx_quantile(attributes['lat'], 0.5), approx_quantile(attributes['lat'], 0.99)"),
            ];
            let mut t = vec![Vec::new(); sqls.len()];
            let mut peak = vec![0usize; sqls.len()];
            for _ in 0..9 {
                for (k, sql) in sqls.iter().enumerate() {
                    let start = std::time::Instant::now();
                    let out = run(&e, sql, &opts);
                    t[k].push(start.elapsed().as_secs_f64() * 1e3);
                    peak[k] = peak[k].max(out.stats.peak_memory_bytes);
                }
            }
            let mut ratios = Vec::new();
            for k in 1..sqls.len() {
                let mut r: Vec<f64> = t[k].iter().zip(&t[0]).map(|(x, a)| x / a).collect();
                r.sort_by(f64::total_cmp);
                ratios.push(r[4]);
            }
            for v in &mut t {
                v.sort_by(f64::total_cmp);
            }
            println!(
                "RESULT par={par} shape={name} avg={:.2}ms p99={:.2}ms p50+p99={:.2}ms \
                 ratio_p99/avg={:.2} ratio_two/avg={:.2} peak_avg={} peak_p99={} peak_two={}",
                t[0][4], t[1][4], t[2][4], ratios[0], ratios[1], peak[0], peak[1], peak[2]
            );
        }
    }
    // Accuracy over all 400,000 values and per group of `small`.
    let evs: Vec<Event> = (0..segs * per).map(event).collect();
    let all: Vec<f64> = evs.iter().filter_map(|ev| num(ev, "lat")).collect();
    let mut worst: f64 = 0.0;
    for q in [0.0, 0.01, 0.1, 0.25, 0.5, 0.75, 0.9, 0.95, 0.99, 0.999, 1.0] {
        let out = run(
            &e,
            &format!("SELECT approx_quantile(attributes['lat'], {q}) FROM logs"),
            &sequential(),
        );
        let (got, want) = (float(&out.rows[0][0]), exact(all.clone(), q).unwrap());
        let err = (got - want).abs() / want.abs();
        worst = worst.max(err);
        println!("ACCURACY q={q} exact={want:.6} approx={got:.6} rel_err={err:.5}");
    }
    let out = run(
        &e,
        "SELECT attributes['small'], approx_quantile(attributes['lat'], 0.99) FROM logs \
         GROUP BY attributes['small'] ORDER BY attributes['small']",
        &sequential(),
    );
    let mut by: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
    for ev in &evs {
        if let (Some(Value::Int(k)), Some(x)) = (ev.attributes.get("small"), num(ev, "lat")) {
            by.entry(*k).or_default().push(x);
        }
    }
    let mut gworst: f64 = 0.0;
    for (row, (_, v)) in out.rows.iter().zip(by) {
        let (got, want) = (float(&row[1]), exact(v, 0.99).unwrap());
        gworst = gworst.max((got - want).abs() / want.abs());
    }
    println!(
        "ACCURACY worst_global={worst:.5} worst_of_200_groups_p99={gworst:.5} alpha={APPROX_QUANTILE_ALPHA}"
    );
    assert!(worst <= APPROX_QUANTILE_ALPHA * (1.0 + 1e-9));
    assert!(gworst <= APPROX_QUANTILE_ALPHA * (1.0 + 1e-9));
}
