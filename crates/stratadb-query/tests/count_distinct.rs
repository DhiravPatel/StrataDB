//! `count(DISTINCT x)` (ADR-0064):
//! - always the exact number of different values, checked against a simple
//!   model over random data, memtable and segments, with and without
//!   `GROUP BY`;
//! - numbers are one value when they denote the same number (`5` and `5.0`),
//!   and integers no `f64` can tell apart are different values; null,
//!   missing, lists and maps are not counted; no rows give 0;
//! - the same whatever the parallelism, the caches and the execution path;
//! - over the memory limit the query fails, and never returns a number;
//! - syntax, column name, fingerprint and EXPLAIN.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;
use stratadb_common::memory::MemoryTracker;
use stratadb_common::{ErrorKind, TenantId};
use stratadb_query::eval::sort_cmp;
use stratadb_query::{
    execute, fingerprint, Datum, PartialCache, QueryOptions, QueryOutput, ResultCache, StreamSink,
};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;

fn tenant() -> TenantId {
    TenantId::new("cd").unwrap()
}

fn engine(dir: &std::path::Path) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.compaction.min_inputs = 2;
    o.old_segments_lifetime = Duration::ZERO;
    Engine::open(o).unwrap()
}

/// Write `events` cut into `parts` flushed segments and a memtable rest.
fn load(e: &Engine, events: &[Event], parts: usize) {
    let n = events.len().div_ceil(parts + 1).max(1);
    for (i, c) in events.chunks(n).enumerate() {
        e.write_batch(&tenant(), c.to_vec()).unwrap();
        if i < parts {
            e.flush().unwrap();
        }
    }
}

fn run(e: &Engine, sql: &str, o: &QueryOptions) -> QueryOutput {
    execute(&e.snapshot(&tenant()), sql, o).unwrap_or_else(|err| panic!("{sql}: {err}"))
}

fn sequential() -> QueryOptions {
    QueryOptions {
        parallelism: 1,
        ..QueryOptions::default()
    }
}

/// Every way to run a query that must give the same rows. `cache` is shared
/// by two entries: a miss, then hits.
fn variants(cache: &Arc<PartialCache>) -> Vec<(&'static str, QueryOptions)> {
    let par = |n| QueryOptions {
        parallelism: n,
        target_ms_per_worker: 0.0,
        ..QueryOptions::default()
    };
    let cached = QueryOptions {
        partial_cache: Some(Arc::clone(cache)),
        ..par(2)
    };
    vec![
        ("parallel", par(4)),
        (
            "reference path",
            QueryOptions {
                enable_vectorized: false,
                enable_dense_groups: false,
                enable_arg_refs: false,
                enable_text_columns: false,
                enable_late_materialization: false,
                enable_group_presize: false,
                enable_map_projection: false,
                ..sequential()
            },
        ),
        (
            "no text columns",
            QueryOptions {
                enable_text_columns: false,
                ..par(3)
            },
        ),
        (
            "no dense groups",
            QueryOptions {
                enable_dense_groups: false,
                ..sequential()
            },
        ),
        ("cache miss", cached.clone()),
        ("cache hit", cached),
        (
            "streaming caller",
            QueryOptions {
                stream: Some(StreamSink::new(|_| panic!("aggregates are not streamed"))),
                ..sequential()
            },
        ),
    ]
}

fn countable(d: &Datum) -> bool {
    !matches!(d, None | Some(Value::Null | Value::List(_) | Value::Map(_)))
}

/// The model: the different values among `vals`, compared one by one.
fn distinct(vals: &[Datum]) -> i64 {
    let mut v: Vec<&Datum> = vals.iter().filter(|d| countable(d)).collect();
    v.sort_by(|a, b| sort_cmp(a, b));
    v.dedup_by(|a, b| sort_cmp(a, b).is_eq());
    v.len() as i64
}

/// Attribute values with few and many repeats, of every type, around the
/// integers `f64` cannot hold.
fn attr() -> impl Strategy<Value = Option<Value>> {
    let p53 = 1i64 << 53;
    prop_oneof![
        1 => Just(None),
        1 => Just(Some(Value::Null)),
        3 => (0i64..6).prop_map(|i| Some(Value::Int(i))),
        3 => (0i64..6).prop_map(|i| Some(Value::Float(i as f64))),
        1 => (0i64..6).prop_map(|i| Some(Value::Float(i as f64 / 2.0))),
        1 => (-3i64..3).prop_map(move |i| Some(Value::Int(p53 + i))),
        1 => (-3i64..3).prop_map(move |i| Some(Value::Float((p53 + i) as f64))),
        1 => (0u64..3).prop_map(|i| Some(Value::UInt(u64::MAX - i))),
        1 => (0u64..6).prop_map(|i| Some(Value::UInt(i))),
        1 => any::<bool>().prop_map(|b| Some(Value::Bool(b))),
        1 => (0i64..3).prop_map(|t| Some(Value::Timestamp(t))),
        3 => "[a-c]{0,2}".prop_map(|s| Some(Value::String(s))),
        1 => (0i64..3).prop_map(|i| Some(Value::String(i.to_string()))),
        1 => Just(Some(Value::List(vec![Value::Int(1)]))),
    ]
}

fn event() -> impl Strategy<Value = Event> {
    (
        (0i64..50, attr(), attr(), attr()),
        (proptest::option::of(0u8..4), 0u8..200, 0u8..5),
    )
        .prop_map(|((t, x, y, body), (service, trace, g))| {
            let mut ev = Event::new(tenant(), BASE + t * 1_000_000, BASE);
            ev.service = service.map(|s| format!("svc-{s}"));
            ev.trace_id = Some(format!("trace-{trace}"));
            ev.body = body;
            ev.severity = [
                stratadb_schema::Severity::Info,
                stratadb_schema::Severity::Error,
            ][usize::from(g % 2)];
            let a = &mut ev.attributes;
            a.insert("g".into(), Value::Int(g.into()));
            if let Some(x) = x {
                a.insert("x".into(), x);
            }
            if let Some(y) = y {
                ev.resource_attributes.insert("y".into(), y);
            }
            ev
        })
}

const ARGS: [&str; 9] = [
    "attributes['x']",
    "resource_attributes['y']",
    "body",
    "service",
    "trace_id",
    "severity",
    "event_time",
    "attributes",
    "attributes['none']",
];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Every argument, group key, filter and execution path gives the count
    /// of the model, computed from the plain rows.
    #[test]
    fn counts_equal_the_model(
        events in proptest::collection::vec(event(), 0..400),
        parts in 0usize..5,
        group in prop_oneof![Just(None), Just(Some("service")), Just(Some("attributes['g']")),
            Just(Some("attributes['x']"))],
        filter in prop_oneof![Just(""), Just(" WHERE severity = 'ERROR'"),
            Just(" WHERE attributes['g'] < 3")],
    ) {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        load(&e, &events, parts);
        let key = group.unwrap_or("tenant_id");
        let plain = run(
            &e,
            &format!("SELECT {key}, {} FROM logs{filter}", ARGS.join(", ")),
            &sequential(),
        );
        // First-seen order of the keys, as `GROUP BY` keeps it.
        let mut groups: Vec<(Datum, Vec<Vec<Datum>>)> = Vec::new();
        for mut r in plain.rows {
            let k = r.remove(0);
            let bits = |d: &Datum| format!("{d:?}");
            match groups.iter_mut().find(|(g, _)| bits(g) == bits(&k)) {
                Some((_, rows)) => rows.push(r),
                None => groups.push((k, vec![r])),
            }
        }
        if groups.is_empty() && group.is_none() {
            groups.push((None, Vec::new()));
        }
        let want: Vec<Vec<Datum>> = groups
            .iter()
            .map(|(k, rows)| {
                let counts = (0..ARGS.len()).map(|j| {
                    let col: Vec<Datum> = rows.iter().map(|r| r[j].clone()).collect();
                    Some(Value::Int(distinct(&col)))
                });
                group.map(|_| k.clone()).into_iter().chain(counts).collect()
            })
            .collect();
        let calls = ARGS.map(|a| format!("count(DISTINCT {a})")).join(", ");
        let sql = match group {
            Some(g) => format!("SELECT {g}, {calls} FROM logs{filter} GROUP BY {g}"),
            None => format!("SELECT {calls} FROM logs{filter}"),
        };
        let got = run(&e, &sql, &sequential());
        prop_assert_eq!(&got.rows, &want, "{}", sql);
        let held: i64 = want
            .iter()
            .flat_map(|r| &r[usize::from(group.is_some())..])
            .map(int)
            .sum();
        prop_assert_eq!(got.stats.distinct_values_held as i64, held);
        let cache = Arc::new(PartialCache::new(64 << 20, None));
        for (name, o) in variants(&cache) {
            let out = run(&e, &sql, &o);
            prop_assert_eq!(&out.rows, &want, "{}: {}", name, sql);
            prop_assert_eq!(out.stats.distinct_values_held, got.stats.distinct_values_held);
        }
    }
}

/// Row `n`: `id` `n`, `user` `u{n % 3000}`, `g` `n % 40`, a dictionary
/// `service` of 5 names.
fn row(n: i64) -> Event {
    let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
    ev.service = Some(format!("svc-{}", n % 5));
    let a = &mut ev.attributes;
    a.insert("user".into(), Value::String(format!("u{}", n % 3000)));
    a.insert("g".into(), Value::Int(n % 40));
    a.insert("id".into(), Value::Int(n));
    // Neighbours beyond 2^53: one value to `approx_count_distinct`.
    a.insert("snowflake".into(), Value::Int((1 << 62) + n % 1000));
    ev
}

const ROWS: i64 = 13_000;

fn table(dir: &std::path::Path) -> Engine {
    let e = engine(dir);
    load(&e, &(0..ROWS).map(row).collect::<Vec<_>>(), 6);
    e
}

fn int(d: &Datum) -> i64 {
    match d {
        Some(Value::Int(i)) => *i,
        other => panic!("expected an integer, got {other:?}"),
    }
}

#[test]
fn large_counts_are_exact_and_can_order_the_result() {
    let d = tempfile::tempdir().unwrap();
    let e = table(d.path());
    let sql = "SELECT count(DISTINCT attributes['id']), count(DISTINCT attributes['user']), \
               count(DISTINCT attributes['snowflake']), count(DISTINCT service), \
               count(DISTINCT attributes['none']), approx_count_distinct(attributes['snowflake']) \
               FROM logs";
    let out = run(&e, sql, &sequential());
    let got: Vec<i64> = out.rows[0].iter().map(int).collect();
    assert_eq!(got[..5], [ROWS, 3000, 1000, 5, 0]);
    assert!(got[5] < 1000, "the estimate rounds these integers");
    assert_eq!(out.stats.distinct_values_held, (ROWS + 4005) as u64);
    assert!(out.stats.args_in_place > 0);
    // By the count, with LIMIT: `g` below 30 has one row more than the rest.
    let sql = "SELECT attributes['g'] AS g, count(DISTINCT attributes['id']) AS n FROM logs \
               WHERE attributes['id'] < 12990 GROUP BY attributes['g'] ORDER BY n DESC, g LIMIT 3";
    let cache = Arc::new(PartialCache::new(64 << 20, None));
    let mut all = variants(&cache);
    all.push(("sequential", sequential()));
    for (name, o) in all {
        let rows = run(&e, sql, &o).rows;
        let got: Vec<(i64, i64)> = rows.iter().map(|r| (int(&r[0]), int(&r[1]))).collect();
        assert_eq!(got, [(0, 325), (1, 325), (2, 325)], "{name}");
    }
    let hit = run(&e, sql, &variants(&cache)[5].1);
    assert!(hit.stats.partials_from_cache > 0);
    // After a compaction, and from the result cache.
    e.compact().unwrap();
    let results = QueryOptions {
        result_cache: Some(Arc::new(ResultCache::new(1 << 20, None))),
        result_cache_ttl: Some(Duration::from_secs(60)),
        ..sequential()
    };
    for cached in [false, true] {
        let out = run(&e, sql, &results);
        assert_eq!(out.stats.result_from_cache, cached);
        assert_eq!(int(&out.rows[2][1]), 325);
    }
}

/// Over the limit the query fails with the usual error; it never returns a
/// smaller number. The sets are charged when built, when merged and in the
/// partial cache.
#[test]
fn over_the_memory_limit_the_query_fails() {
    let d = tempfile::tempdir().unwrap();
    let e = table(d.path());
    let sql = "SELECT count(DISTINCT attributes['user']), count(DISTINCT attributes['id']) \
               FROM logs";
    let grouped = "SELECT attributes['g'], count(DISTINCT attributes['id']) FROM logs \
                   GROUP BY attributes['g'] ORDER BY attributes['g']";
    let whole = run(&e, grouped, &sequential()).rows;
    let (mut failed, mut passed) = (0, 0);
    for par in [1, 4] {
        for limit in (64 << 10..=2 << 20).step_by(64 << 10) {
            let tracker = MemoryTracker::root("query", 0);
            let o = QueryOptions {
                max_memory_bytes: limit,
                memory: Some(Arc::clone(&tracker)),
                parallelism: par,
                target_ms_per_worker: 0.0,
                ..QueryOptions::default()
            };
            for sql in [sql, grouped] {
                match execute(&e.snapshot(&tenant()), sql, &o) {
                    Ok(out) => {
                        passed += 1;
                        if sql == grouped {
                            assert_eq!(out.rows, whole);
                        } else {
                            assert_eq!(int(&out.rows[0][0]), 3000);
                            assert_eq!(int(&out.rows[0][1]), ROWS);
                        }
                        assert!(tracker.peak() <= limit as u64);
                    }
                    Err(err) => {
                        failed += 1;
                        assert_eq!(err.kind(), ErrorKind::ResourceExhausted, "{err}");
                        assert!(err.to_string().contains("MEMORY_LIMIT_EXCEEDED"), "{err}");
                    }
                }
            }
            assert_eq!(tracker.used(), 0, "everything is given back");
        }
    }
    assert!(failed > 0 && passed > 0, "{failed} {passed}");
    // The set of 13,000 integers alone takes more than 13,000 × 9 bytes.
    let one = "SELECT count(DISTINCT attributes['id']) FROM logs";
    let counted = run(
        &e,
        "SELECT count(attributes['id']) FROM logs",
        &sequential(),
    );
    let out = run(&e, one, &sequential());
    assert!(
        out.stats.peak_memory_bytes >= counted.stats.peak_memory_bytes + 13_000 * 9,
        "{}",
        out.stats.peak_memory_bytes
    );
}

/// A set merged into another one is no longer charged: eight segments (or
/// their cached partials) with the same values need about what one needs.
#[test]
fn merged_sets_are_given_back() {
    let load = |segments: i64, step: i64| {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        for s in 0..segments {
            let events = (0..2000).map(|n| {
                let mut ev = Event::new(tenant(), BASE + (s * 2000 + n) * 1_000_000, BASE);
                let user = format!("{:0>100}", s * step + n);
                ev.attributes.insert("user".into(), Value::String(user));
                ev
            });
            e.write_batch(&tenant(), events.collect()).unwrap();
            e.flush().unwrap();
        }
        (d, e)
    };
    let sql = "SELECT count(DISTINCT attributes['user']) FROM logs";
    let (_d, one) = load(1, 0);
    let single = run(&one, sql, &sequential()).stats.peak_memory_bytes;
    assert!(single > 2000 * 100, "{single}");
    let (_d, eight) = load(8, 0);
    let cache = Arc::new(PartialCache::new(64 << 20, None));
    let o = QueryOptions {
        partial_cache: Some(Arc::clone(&cache)),
        ..sequential()
    };
    for cached in [0, 8] {
        let out = run(&eight, sql, &o);
        assert_eq!(int(&out.rows[0][0]), 2000);
        assert_eq!(out.stats.partials_from_cache, cached);
        let peak = out.stats.peak_memory_bytes;
        assert!(peak < 4 * single, "{cached}: {peak} against {single}");
    }
    assert!(cache.stats().bytes > 8 * 2000 * 100, "{:?}", cache.stats());
    // Given back once only: what the merged set holds stays reserved.
    let (_d, apart) = load(8, 2000);
    for cached in [0, 8] {
        let out = run(&apart, sql, &o);
        assert_eq!(int(&out.rows[0][0]), 16_000);
        assert_eq!(out.stats.partials_from_cache, cached);
        let peak = out.stats.peak_memory_bytes;
        assert!(peak > 16_000 * 100, "{cached}: {peak}");
    }
}

#[test]
fn syntax_names_and_plans() {
    let d = tempfile::tempdir().unwrap();
    let e = table(d.path());
    for bad in [
        "SELECT count(DISTINCT) FROM logs",
        "SELECT count(DISTINCT *) FROM logs",
        "SELECT count(DISTINCT service, body) FROM logs",
        "SELECT count(DISTINCT count(*)) FROM logs",
        "SELECT count(DISTINCT DISTINCT service) FROM logs",
        "SELECT sum(DISTINCT attributes['id']) FROM logs",
        "SELECT approx_count_distinct(DISTINCT service) FROM logs",
        "SELECT * FROM logs WHERE count(DISTINCT service) = 1",
    ] {
        let err = execute(&e.snapshot(&tenant()), bad, &sequential()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "{bad}: {err}");
    }
    let err = execute(
        &e.snapshot(&tenant()),
        "SELECT avg(DISTINCT service) FROM logs",
        &sequential(),
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("only supported in count(DISTINCT x)"),
        "{err}"
    );
    let out = run(
        &e,
        "select COUNT( distinct (Service) ), count(service) from logs",
        &sequential(),
    );
    assert_eq!(out.columns, ["count(DISTINCT service)", "count(service)"]);
    assert_eq!((int(&out.rows[0][0]), int(&out.rows[0][1])), (5, ROWS));
    // `distinct` stays usable as an alias.
    let out = run(
        &e,
        "SELECT count(DISTINCT service) AS distinct FROM logs ORDER BY distinct",
        &sequential(),
    );
    assert_eq!(out.columns, ["distinct"]);
    let f = |s: &str| fingerprint(s);
    assert_eq!(
        f("SELECT count(DISTINCT  service) FROM logs WHERE service = 'a'"),
        f("select COUNT(distinct service) from logs where service = 'b'")
    );
    assert_ne!(
        f("SELECT count(DISTINCT service) FROM logs").hash,
        f("SELECT count(service) FROM logs").hash
    );
    for (sql, held) in [("EXPLAIN", false), ("EXPLAIN ANALYZE", true)] {
        let out = run(
            &e,
            &format!("{sql} SELECT count(DISTINCT attributes['user']) FROM logs"),
            &sequential(),
        );
        let text = out.explain.unwrap();
        assert!(
            text.contains("count(DISTINCT) holds every different value"),
            "{text}"
        );
        assert_eq!(text.contains("; 3000 values held"), held, "{text}");
    }
}
