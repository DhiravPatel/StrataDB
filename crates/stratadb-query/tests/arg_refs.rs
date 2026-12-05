//! Aggregate arguments read in place (ADR-0051): `count(x)` and
//! `approx_count_distinct(x)` give exactly the results of the reference
//! path (`enable_arg_refs = false`) for every kind of argument source:
//! - dictionary-encoded and plain string columns (segments, memtable);
//! - severity codes, body values;
//! - shredded attributes and whole maps (map projection on and off);
//! - attributes that are also group keys;
//! - computed expressions and scalar columns.
//!
//! Values cover every type, with null, missing, NaN, `5` against `5.0`,
//! lists and maps.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use stratadb_common::TenantId;
use stratadb_query::{execute, QueryOptions, QueryOutput};
use stratadb_schema::{Event, Severity, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;

fn tenant() -> TenantId {
    TenantId::new("args").unwrap()
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// One value of every kind, chosen by `k`.
fn any_value(k: u64) -> Option<Value> {
    Some(match k % 16 {
        0 => return None,
        1 => Value::Null,
        2 => Value::Int((k % 7) as i64),
        3 => Value::Float((k % 7) as f64), // equal to the ints above
        4 => Value::Float(f64::NAN),
        5 => Value::Float(-0.0),
        6 => Value::UInt(k % 5),
        7 => Value::Bool(k.is_multiple_of(2)),
        8 => Value::Timestamp((k % 9) as i64),
        9 => Value::Bytes(vec![(k % 3) as u8]),
        10 => Value::List(vec![Value::Int(1)]),
        11 => Value::Map(Default::default()),
        _ => Value::String(format!("s{}", k % 100)),
    })
}

fn event(n: i64) -> Event {
    let r = mix(n as u64);
    let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
    // Low cardinality (dictionary-encoded in segments), sometimes missing.
    ev.service = (!r.is_multiple_of(9)).then(|| format!("svc-{}", r % 6));
    // High cardinality, sometimes missing.
    // High cardinality, sometimes missing, sometimes empty (present).
    ev.trace_id = (!r.is_multiple_of(5)).then(|| {
        if r % 7 == 1 {
            String::new()
        } else {
            format!("{:032x}", r % 5000)
        }
    });
    ev.severity = [Severity::Info, Severity::Warn, Severity::Error][(r % 3) as usize];
    ev.body = any_value(r >> 8);
    if let Some(v) = any_value(r >> 16) {
        ev.attributes.insert("any".into(), v);
    }
    ev.attributes
        .insert("u".into(), Value::String(format!("u{}", (r >> 24) % 700)));
    ev.attributes
        .insert("g".into(), Value::Int((r >> 32) as i64 % 4));
    // Numbers of all three kinds (sum/avg mix int and float).
    let x = match (r >> 44) % 3 {
        0 => Value::Int((r >> 48) as i64 % 1000 - 500),
        1 => Value::UInt((r >> 48) % 1000),
        _ => Value::Float(((r >> 48) % 1000) as f64 / 8.0),
    };
    ev.attributes.insert("x".into(), x);
    if !r.is_multiple_of(4) {
        ev.resource_attributes
            .insert("host".into(), Value::String(format!("h{}", (r >> 40) % 40)));
    }
    ev
}

fn engine(dir: &std::path::Path) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    for s in 0..4i64 {
        e.write_batch(&tenant(), (s * 1500..(s + 1) * 1500).map(event).collect())
            .unwrap();
        e.flush().unwrap();
    }
    // Memtable rows: plain (not dictionary) string columns.
    e.write_batch(&tenant(), (6000..7000).map(event).collect())
        .unwrap();
    e
}

fn run(e: &Engine, sql: &str, o: &QueryOptions) -> QueryOutput {
    execute(&e.snapshot(&tenant()), sql, o).unwrap()
}

/// Rows with floats compared by bits, so NaN equals NaN.
fn canon(out: &QueryOutput) -> String {
    format!("{:?}", out.rows)
}

const ARGS: &[&str] = &[
    "service",
    "trace_id",
    "span_id",
    "severity",
    "severity_text",
    "severity_number",
    "body",
    "attributes['any']",
    "attributes['u']",
    "attributes['nope']",
    "resource_attributes['host']",
    "event_time",
    "time_bucket(INTERVAL '1 second', event_time)",
    "attributes['g'] = 1",
    "attributes",
];

#[test]
fn in_place_arguments_equal_the_reference_path() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let mut checked = 0;
    for par in [1usize, 3] {
        for projection in [true, false] {
            let opts = |refs: bool| QueryOptions {
                parallelism: par,
                target_ms_per_worker: 0.0,
                enable_map_projection: projection,
                enable_arg_refs: refs,
                ..QueryOptions::default()
            };
            for arg in ARGS {
                for sql in [
                    format!("SELECT count({arg}), approx_count_distinct({arg}) FROM logs"),
                    format!(
                        "SELECT service, count({arg}), approx_count_distinct({arg}) \
                         FROM logs GROUP BY service ORDER BY service"
                    ),
                    format!(
                        "SELECT severity, count({arg}), approx_count_distinct({arg}), count(*) \
                         FROM logs WHERE attributes['g'] <> 2 GROUP BY severity ORDER BY severity"
                    ),
                ] {
                    let fast = run(&e, &sql, &opts(true));
                    let slow = run(&e, &sql, &opts(false));
                    assert_eq!(
                        canon(&fast),
                        canon(&slow),
                        "{sql} (par {par}, projection {projection})"
                    );
                    assert_eq!(fast.stats.distinct_estimated, slow.stats.distinct_estimated);
                    checked += 1;
                }
            }
            // An attribute that is also a group key.
            let sql = "SELECT attributes['u'], count(attributes['u']), \
                       approx_count_distinct(attributes['u']) FROM logs \
                       GROUP BY attributes['u'] ORDER BY attributes['u']";
            assert_eq!(
                canon(&run(&e, sql, &opts(true))),
                canon(&run(&e, sql, &opts(false)))
            );
            // And a group key with a different aggregate argument (the key
            // may stay encoded).
            let sql = "SELECT attributes['g'], count(service), \
                       approx_count_distinct(trace_id) FROM logs \
                       GROUP BY attributes['g'] ORDER BY attributes['g']";
            assert_eq!(
                canon(&run(&e, sql, &opts(true))),
                canon(&run(&e, sql, &opts(false)))
            );
        }
    }
    assert_eq!(checked, 2 * 2 * ARGS.len() * 3);
}

#[test]
fn column_arguments_are_read_in_place() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let opts = |refs: bool| QueryOptions {
        parallelism: 2,
        target_ms_per_worker: 0.0,
        enable_arg_refs: refs,
        ..QueryOptions::default()
    };
    for (sql, in_place) in [
        ("SELECT count(service) FROM logs", true),
        ("SELECT approx_count_distinct(trace_id) FROM logs", true),
        (
            "SELECT severity, count(body) FROM logs GROUP BY severity",
            true,
        ),
        ("SELECT count(attributes['u']) FROM logs", true),
        // Evaluated: computed expressions, and other aggregates.
        ("SELECT count(attributes['g'] = 1) FROM logs", false),
        ("SELECT count(event_time) FROM logs", false),
        // Since ADR-0052, value aggregates too.
        ("SELECT min(service), count(*) FROM logs", true),
        ("SELECT sum(attributes['x']) FROM logs", true),
        ("SELECT count(*) FROM logs WHERE attributes['g'] = 1", false),
    ] {
        let on = run(&e, sql, &opts(true));
        // One per batch: 4 segments and the memtable at least.
        assert_eq!(
            on.stats.args_in_place >= 5,
            in_place,
            "{sql}: {}",
            on.stats.args_in_place
        );
        assert_eq!(run(&e, sql, &opts(false)).stats.args_in_place, 0, "{sql}");
    }
}

#[test]
fn counts_match_the_data() {
    // Independent of both paths: the expected values from the generator.
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let rows: Vec<i64> = (0..6000).chain(6000..7000).collect();
    let svc: Vec<Option<String>> = rows.iter().map(|&n| event(n).service).collect();
    let present = svc.iter().filter(|s| s.is_some()).count() as i64;
    let distinct = svc
        .iter()
        .flatten()
        .collect::<std::collections::BTreeSet<_>>()
        .len() as i64;
    let out = run(
        &e,
        "SELECT count(service), approx_count_distinct(service), count(attributes['any']), \
         approx_count_distinct(attributes['any']) FROM logs",
        &QueryOptions::default(),
    );
    assert_eq!(out.rows[0][0], Some(Value::Int(present)));
    assert_eq!(out.rows[0][1], Some(Value::Int(distinct)));
    // `any`: counted = not missing and not null; distinct = hashable values.
    let mut counted = 0i64;
    let mut keys = std::collections::BTreeSet::new();
    for &n in &rows {
        if let Some(v) = event(n).attributes.get("any") {
            if !matches!(v, Value::Null) {
                counted += 1;
            }
            if let Some(h) = stratadb_storage::scan::value_hash(v) {
                keys.insert(h);
            }
        }
    }
    assert_eq!(out.rows[0][2], Some(Value::Int(counted)));
    assert_eq!(out.rows[0][3], Some(Value::Int(keys.len() as i64)));
    assert!(keys.len() < 256, "exact range");
}

/// A/B for the reports (`benchmarks/reports/2026-12-04-aggregate-arguments-in-place.md`,
/// value aggregates in `2026-12-04-value-aggregates-in-place.md`):
/// `cargo test --release -p stratadb-query --test arg_refs arg_refs_ab -- --ignored --nocapture`.
/// 20 segments × 20,000 rows; each query alternates in place / reference,
/// 9 rounds, median.
#[test]
#[ignore = "benchmark; run in release"]
fn arg_refs_ab() {
    const SEGS: i64 = 20;
    const PER: i64 = 20_000;
    let d = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(d.path());
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    for s in 0..SEGS {
        let evs = (s * PER..(s + 1) * PER)
            .map(|n| {
                let r = mix(n as u64);
                let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
                ev.service = Some(format!("svc-{}", r % 8));
                ev.trace_id = Some(format!("{:032x}", r));
                ev.body = Some(Value::String(format!(
                    "request {} took {} ms",
                    r % 1000,
                    r % 97
                )));
                let a = &mut ev.attributes;
                a.insert(
                    "user".into(),
                    Value::String(format!("u{}", (r >> 8) % 100_000)),
                );
                a.insert("id".into(), Value::Int(n));
                a.insert("lat".into(), Value::Float((r % 10_000) as f64 / 7.0));
                ev
            })
            .collect();
        e.write_batch(&tenant(), evs).unwrap();
        e.flush().unwrap();
    }
    let queries = [
        "SELECT count(attributes['user']) FROM logs",
        "SELECT approx_count_distinct(attributes['user']) FROM logs",
        "SELECT approx_count_distinct(attributes['id']) FROM logs",
        "SELECT count(service) FROM logs",
        "SELECT approx_count_distinct(service) FROM logs",
        "SELECT count(trace_id) FROM logs",
        "SELECT approx_count_distinct(trace_id) FROM logs",
        "SELECT count(body) FROM logs",
        "SELECT service, approx_count_distinct(attributes['user']) FROM logs GROUP BY service",
        "SELECT attributes['user'], count(*) FROM logs GROUP BY attributes['user']",
        // Value aggregates (ADR-0052).
        "SELECT sum(attributes['id']), avg(attributes['lat']) FROM logs",
        "SELECT min(attributes['lat']), max(attributes['lat']) FROM logs",
        "SELECT min(attributes['user']), max(attributes['user']) FROM logs",
        "SELECT min(service), max(service) FROM logs",
        "SELECT min(trace_id), max(trace_id) FROM logs",
        "SELECT max(body) FROM logs",
        "SELECT min(event_time), max(event_time) FROM logs",
        "SELECT service, avg(attributes['lat']), max(attributes['user']) FROM logs GROUP BY service",
    ];
    for par in [1usize, 4] {
        println!("parallelism {par}  (median [min-max] ms: in place | reference | ratio)");
        for sql in queries {
            let mut t = [Vec::new(), Vec::new()];
            let mut res: [Option<String>; 2] = [None, None];
            for round in 0..9 {
                // Alternate which variant goes first.
                for k in 0..2 {
                    let v = (k + round) % 2;
                    let o = QueryOptions {
                        parallelism: par,
                        max_memory_bytes: 1 << 30,
                        enable_arg_refs: v == 0,
                        ..QueryOptions::default()
                    };
                    let start = std::time::Instant::now();
                    let out = run(&e, sql, &o);
                    t[v].push(start.elapsed().as_secs_f64() * 1e3);
                    res[v] = Some(canon(&out));
                }
            }
            assert_eq!(res[0], res[1], "{sql}");
            let stat = |v: &mut Vec<f64>| {
                v.sort_by(f64::total_cmp);
                (v[4], v[0], v[8])
            };
            let (a, a0, a1) = stat(&mut t[0]);
            let (b, b0, b1) = stat(&mut t[1]);
            println!(
                "  {:7.2} [{a0:6.2}-{a1:6.2}] | {:7.2} [{b0:6.2}-{b1:6.2}] | {:.2}x  {sql}",
                a,
                b,
                b / a
            );
        }
    }
}

#[test]
fn dictionary_hash_caches_are_charged_to_the_query() {
    let d = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(d.path());
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    let evs = (0..8000i64)
        .map(|n| {
            let mut ev = Event::new(tenant(), BASE + n, BASE + n);
            ev.service = Some(format!("svc-{}", n % 2000));
            ev
        })
        .collect();
    e.write_batch(&tenant(), evs).unwrap();
    e.flush().unwrap();
    let sql = "SELECT approx_count_distinct(service) FROM logs";
    let opts = |refs: bool| QueryOptions {
        parallelism: 1,
        enable_arg_refs: refs,
        ..QueryOptions::default()
    };
    let (on, off) = (run(&e, sql, &opts(true)), run(&e, sql, &opts(false)));
    assert_eq!(on.rows, off.rows);
    // 2001 cached hashes of 16 bytes while the batch is processed.
    assert!(
        on.stats.peak_memory_bytes >= off.stats.peak_memory_bytes + 2001 * 16,
        "{} vs {}",
        on.stats.peak_memory_bytes,
        off.stats.peak_memory_bytes
    );
}

/// The query's outcome: rows, or the error (kind and message).
fn outcome(e: &Engine, sql: &str, o: &QueryOptions, message: bool) -> String {
    match execute(&e.snapshot(&tenant()), sql, o) {
        Ok(out) => canon(&out),
        Err(err) if message => format!("error {:?}: {err}", err.kind()),
        Err(err) => format!("error {:?}", err.kind()),
    }
}

/// `sum`/`avg`/`min`/`max` (ADR-0052): borrowed arguments give the
/// reference path's results, and the same errors for mixed types.
#[test]
fn value_aggregates_equal_the_reference_path() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let (mut ok, mut errors) = (0, 0);
    for par in [1usize, 3] {
        for projection in [true, false] {
            let opts = |refs: bool| QueryOptions {
                parallelism: par,
                target_ms_per_worker: 0.0,
                enable_map_projection: projection,
                enable_arg_refs: refs,
                ..QueryOptions::default()
            };
            for arg in ARGS.iter().chain(&["attributes['x']", "attributes['g']"]) {
                for f in ["sum", "avg", "min", "max"] {
                    for sql in [
                        format!("SELECT {f}({arg}) FROM logs"),
                        format!(
                            "SELECT service, {f}({arg}), count(*) FROM logs \
                             GROUP BY service ORDER BY service"
                        ),
                    ] {
                        // One worker fails at the same row either way;
                        // several may stop at another worker's error first.
                        let fast = outcome(&e, &sql, &opts(true), par == 1);
                        let slow = outcome(&e, &sql, &opts(false), par == 1);
                        assert_eq!(fast, slow, "{sql} (par {par}, projection {projection})");
                        if fast.starts_with("error") {
                            errors += 1;
                        } else {
                            ok += 1;
                        }
                    }
                }
            }
        }
    }
    // Both outcomes are exercised: numbers and strings succeed, mixed
    // types fail.
    assert!(ok >= 100 && errors >= 40, "ok {ok}, errors {errors}");
}

#[test]
fn value_aggregates_match_the_data() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let evs: Vec<Event> = (0..7000).map(event).collect();
    let xs: Vec<&Value> = evs.iter().map(|e| &e.attributes["x"]).collect();
    let (mut int, mut float) = (0i128, 0.0f64);
    for v in &xs {
        match v {
            Value::Int(i) => int += i128::from(*i),
            Value::UInt(u) => int += i128::from(*u),
            Value::Float(f) => float += f,
            _ => unreachable!(),
        }
    }
    let services: std::collections::BTreeSet<&str> =
        evs.iter().filter_map(|e| e.service.as_deref()).collect();
    let traces: std::collections::BTreeSet<&str> =
        evs.iter().filter_map(|e| e.trace_id.as_deref()).collect();
    let out = run(
        &e,
        "SELECT sum(attributes['x']), min(service), max(service), min(trace_id), \
         max(trace_id), avg(attributes['g']) FROM logs",
        &QueryOptions::default(),
    );
    let r = &out.rows[0];
    match &r[0] {
        Some(Value::Float(s)) => {
            assert!((s - (int as f64 + float)).abs() < 1e-6, "{s}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        r[1],
        Some(Value::String((*services.first().unwrap()).to_owned()))
    );
    assert_eq!(
        r[2],
        Some(Value::String((*services.last().unwrap()).to_owned()))
    );
    assert_eq!(
        r[3],
        Some(Value::String((*traces.first().unwrap()).to_owned()))
    );
    assert_eq!(
        r[4],
        Some(Value::String((*traces.last().unwrap()).to_owned()))
    );
    let g: Vec<i64> = evs
        .iter()
        .map(|e| match e.attributes["g"] {
            Value::Int(i) => i,
            _ => unreachable!(),
        })
        .collect();
    let avg = g.iter().sum::<i64>() as f64 / g.len() as f64;
    match &r[5] {
        Some(Value::Float(a)) => assert!((a - avg).abs() < 1e-9),
        other => panic!("{other:?}"),
    }
}
