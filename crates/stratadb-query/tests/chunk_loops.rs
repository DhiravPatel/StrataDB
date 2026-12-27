//! The loops over chunks of rows (typed filters, combined key codes, encoded
//! keys looked up in place, typed aggregate folds, ranking by count) give
//! exactly the results, in the same order, or the same error, of evaluating
//! every row on its own.
//!
//! Random queries over segments and the memtable: filters on times, codes,
//! dictionary, text and mixed columns; up to three group keys; every
//! aggregate; `ORDER BY ... LIMIT` and none. Rows are compared as well: their
//! filters use the same loops, and the sort keys are read in place.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::LazyLock;

use proptest::prelude::*;
use stratadb_common::TenantId;
use stratadb_query::{execute, QueryOptions};
use stratadb_schema::{Event, Severity, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;
const ROWS: i64 = 4_500;

fn tenant() -> TenantId {
    TenantId::new("chunks").unwrap()
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn event(n: i64) -> Event {
    let r = mix(n as u64);
    // Not quite in time order; whole and fractional seconds.
    let t = BASE + (n + (r % 40) as i64) * 250_000_000;
    let mut ev = Event::new(tenant(), t, BASE + n);
    ev.service = (!r.is_multiple_of(9)).then(|| format!("svc-{}", r % 11));
    ev.trace_id = (!r.is_multiple_of(5)).then(|| format!("{:032x}", r % 900));
    ev.severity = [Severity::Info, Severity::Warn, Severity::Error][(r % 3) as usize];
    let long = "z".repeat(120 + (r % 16) as usize);
    ev.body = Some(match (r >> 4) % 8 {
        0 => Value::Int((r >> 8) as i64 % 5),
        1 => Value::from(long.as_str()),
        2 => Value::from("caf\u{e9} timeout"),
        k => Value::String(format!("request {k} TIMEOUT {}", r % 50)),
    });
    let user = match (r >> 12) % 12 {
        0 => None,
        1 => Some(long),
        2 => Some(String::new()),
        3 => Some(format!("\u{4e2d}{}", r % 40)),
        _ => Some(format!("user_{}", (r >> 16) % 600)),
    };
    if let Some(u) = user {
        ev.attributes.insert("user".into(), Value::String(u));
    }
    // Only numbers, sometimes missing.
    let ms = ((r >> 24) % 4000) as f64 / 8.0 - 20.0;
    let ms = match (r >> 40) % 10 {
        0 => None,
        1 => Some(Value::Int(ms as i64)),
        2 => Some(Value::UInt((r >> 24) % 300)),
        3 => Some(Value::Float(-0.0)),
        _ => Some(Value::Float(ms)),
    };
    if let Some(ms) = ms {
        ev.attributes.insert("ms".into(), ms);
    }
    ev.attributes
        .insert("code".into(), Value::Int((r >> 32) as i64 % 7));
    // Any type, NaN included: comparisons and sums fail on some rows.
    let any = match (r >> 44) % 40 {
        0 => Value::Float(f64::NAN),
        1 => Value::Bool(true),
        2 => Value::Null,
        3 => Value::from("x"),
        k => Value::Int(k as i64),
    };
    ev.attributes.insert("any".into(), any);
    ev
}

struct Data {
    engine: Engine,
    _dir: tempfile::TempDir,
}

static DATA: LazyLock<Data> = LazyLock::new(|| {
    let dir = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(dir.path());
    o.background = false;
    o.wal.durability = Durability::Async;
    let engine = Engine::open(o).unwrap();
    for part in 0..3i64 {
        let rows = part * ROWS / 3..(part + 1) * ROWS / 3;
        engine
            .write_batch(&tenant(), rows.map(event).collect())
            .unwrap();
        // The last part stays in the memtable.
        if part < 2 {
            engine.flush().unwrap();
        }
    }
    Data { engine, _dir: dir }
});

/// Every row evaluated on its own, from whole decoded columns.
fn reference() -> QueryOptions {
    QueryOptions {
        parallelism: 1,
        enable_vectorized: false,
        enable_dense_groups: false,
        enable_arg_refs: false,
        enable_late_materialization: false,
        enable_text_columns: false,
        enable_metadata_aggregates: false,
        enable_topk_bound: false,
        enable_ordered_scan: false,
        ..QueryOptions::default()
    }
}

/// The rows (floats by their bits), or the error.
fn answer(sql: &str, o: &QueryOptions) -> Result<String, String> {
    let show = |v: &Option<Value>| match v {
        Some(Value::Float(f)) => format!("f{:016x}", f.to_bits()),
        v => format!("{v:?}"),
    };
    match execute(&DATA.engine.snapshot(&tenant()), sql, o) {
        Ok(out) => Ok(out
            .rows
            .iter()
            .map(|r| r.iter().map(show).collect::<Vec<_>>().join(","))
            .collect::<Vec<_>>()
            .join("\n")),
        Err(e) => Err(e.to_string()),
    }
}

fn time(at: i64) -> String {
    let t = stratadb_common::time::format_rfc3339(BASE + at * 250_000_000);
    format!("TIMESTAMP '{t}'")
}

fn arb_condition() -> impl Strategy<Value = String> {
    let op = || prop::sample::select(vec!["=", "!=", "<", "<=", ">", ">="]);
    let at = -20..ROWS + 60;
    let leaf = prop_oneof![
        3 => (op(), at.clone(), any::<bool>()).prop_map(|(op, at, flip)| {
            if flip {
                format!("{} {op} event_time", time(at))
            } else {
                format!("event_time {op} {}", time(at))
            }
        }),
        2 => (at, 1i64..ROWS).prop_map(|(at, n)| {
            format!("event_time >= {} AND event_time < {}", time(at), time(at + n))
        }),
        1 => prop::sample::select(vec![
            "service = 'svc-3'",
            "service != 'svc-3'",
            "service IN ('svc-1', 'svc-2', 'nope')",
            "service IS MISSING",
            "severity = 'ERROR'",
            "severity_number >= 13",
            "schema_version = 1",
            "schema_version < 1.5",
            "body LIKE '%TIMEOUT 7%'",
            "body ILIKE '%timeout%'",
            "attributes['user'] = 'user_7'",
            "attributes['ms'] > 100",
            "attributes['any'] < 20",
            "attributes['any'] != 'x'",
            "trace_id IS NOT MISSING",
        ])
        .prop_map(str::to_owned),
    ];
    leaf.prop_recursive(2, 6, 3, |c| {
        (prop::collection::vec(c, 2..4), any::<bool>(), any::<bool>()).prop_map(
            |(parts, all, negated)| {
                let inner = parts
                    .iter()
                    .map(|p| format!("({p})"))
                    .collect::<Vec<_>>()
                    .join(if all { " AND " } else { " OR " });
                if negated {
                    format!("NOT ({inner})")
                } else {
                    inner
                }
            },
        )
    })
}

fn arb_query() -> impl Strategy<Value = String> {
    let keys = prop::sample::subsequence(
        vec![
            "severity",
            "service",
            "attributes['user']",
            "attributes['code']",
            "trace_id",
            "body",
            "time_bucket(INTERVAL '1 minute', event_time)",
            "time_bucket(INTERVAL '1 second', event_time)",
        ],
        0..4,
    )
    .prop_shuffle();
    let aggs = prop::collection::vec(
        prop::sample::select(vec![
            "count(*)",
            "count(attributes['user'])",
            "count(service)",
            "count(body)",
            "sum(attributes['ms'])",
            "avg(attributes['ms'])",
            "min(attributes['ms'])",
            "max(attributes['ms'])",
            "sum(attributes['code'])",
            "min(attributes['code'])",
            "min(service)",
            "max(trace_id)",
            "max(severity)",
            "min(attributes['user'])",
            "max(body)",
            "approx_count_distinct(service)",
            "approx_count_distinct(attributes['user'])",
            "approx_count_distinct(attributes['ms'])",
            "approx_count_distinct(trace_id)",
            "approx_quantile(attributes['ms'], 0.9)",
            "approx_quantile(attributes['code'], 0.5)",
            // Null is not counted.
            "count(attributes['any'])",
            // Fail on some rows.
            "max(attributes['any'])",
            "sum(attributes['any'])",
        ]),
        1..4,
    );
    (
        keys,
        aggs,
        prop::option::of(arb_condition()),
        prop::option::of((any::<prop::sample::Index>(), any::<bool>(), 1usize..40)),
    )
        .prop_map(|(keys, aggs, filter, top)| {
            let outputs: Vec<String> = keys
                .iter()
                .chain(&aggs)
                .enumerate()
                .map(|(i, e)| format!("{e} AS c{i}"))
                .collect();
            let mut sql = format!("SELECT {} FROM logs", outputs.join(", "));
            if let Some(f) = filter {
                sql += &format!(" WHERE {f}");
            }
            if !keys.is_empty() {
                sql += &format!(" GROUP BY {}", keys.join(", "));
            }
            if let Some((by, desc, k)) = top {
                let by = by.index(outputs.len());
                sql += &format!(
                    " ORDER BY c{by}{} LIMIT {k}",
                    if desc { " DESC" } else { "" }
                );
            }
            sql
        })
}

fn arb_row_query() -> impl Strategy<Value = String> {
    let expr = || {
        prop::sample::select(vec![
            "event_time",
            "severity",
            "service",
            "trace_id",
            "body",
            "attributes['user']",
            "attributes['ms']",
            "attributes['code']",
            // Every type, and NaN.
            "attributes['any']",
            "attributes['nowhere']",
            "time_bucket(INTERVAL '1 minute', event_time)",
        ])
    };
    (
        prop::collection::vec(expr(), 1..4),
        prop::option::of(arb_condition()),
        prop::collection::vec((expr(), any::<bool>()), 0..4),
        prop::option::weighted(0.9, 0usize..400),
    )
        .prop_map(|(outputs, filter, order, limit)| {
            let mut sql = format!("SELECT ingest_time, {} FROM logs", outputs.join(", "));
            if let Some(f) = filter {
                sql += &format!(" WHERE {f}");
            }
            for (i, (key, desc)) in order.iter().enumerate() {
                sql += if i == 0 { " ORDER BY " } else { ", " };
                sql += key;
                sql += if *desc { " DESC" } else { "" };
            }
            if let Some(k) = limit {
                sql += &format!(" LIMIT {k}");
            }
            sql
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    /// `ingest_time` differs for every row, so ties show their order too.
    #[test]
    fn rows_equal_the_reference(sql in arb_row_query()) {
        let want = answer(&sql, &reference());
        let one = QueryOptions { parallelism: 1, ..QueryOptions::default() };
        let whole = QueryOptions { enable_late_materialization: false, ..one.clone() };
        let many = QueryOptions {
            parallelism: 3,
            target_ms_per_worker: 0.0,
            ..QueryOptions::default()
        };
        // None of these expressions fails on a row, so rows that a bound or
        // a LIMIT skips cannot hide an error either.
        for o in [&one, &whole, &many] {
            prop_assert_eq!(&answer(&sql, o), &want, "{}", sql);
        }
    }

    #[test]
    fn chunk_loops_equal_the_reference(sql in arb_query()) {
        let want = answer(&sql, &reference());
        let one = QueryOptions { parallelism: 1, ..QueryOptions::default() };
        prop_assert_eq!(&answer(&sql, &one), &want, "{}", sql);
        // Whole columns first, but with the chunk loops.
        let whole = QueryOptions { enable_late_materialization: false, ..one.clone() };
        prop_assert_eq!(&answer(&sql, &whole), &want, "{}", sql);
        // Merged partial results; which worker's error comes first varies.
        let many = QueryOptions {
            parallelism: 3,
            target_ms_per_worker: 0.0,
            ..QueryOptions::default()
        };
        let got = answer(&sql, &many);
        prop_assert_eq!(got.is_ok(), want.is_ok(), "{}", sql);
        // Sums of floats depend on the order of addition.
        if want.is_ok() && !sql.contains("sum(") && !sql.contains("avg(") {
            prop_assert_eq!(&got, &want, "{}", sql);
        }
    }
}

/// The random queries do not all fail or come out empty.
#[test]
fn typical_queries_have_rows() {
    for sql in [
        "SELECT attributes['user'], count(*) AS n FROM logs GROUP BY attributes['user'] ORDER BY n DESC LIMIT 5",
        "SELECT severity, service, avg(attributes['ms']) FROM logs GROUP BY severity, service",
        "SELECT service, approx_quantile(attributes['ms'], 0.9) FROM logs GROUP BY service",
        "SELECT schema_version FROM logs WHERE severity_number >= 13",
    ] {
        let rows = answer(sql, &QueryOptions::default()).unwrap();
        assert!(rows.lines().count() >= 5, "{sql}\n{rows}");
        assert_eq!(answer(sql, &reference()).unwrap(), rows, "{sql}");
    }
    let bad = "SELECT sum(attributes['any']) FROM logs";
    assert!(answer(bad, &QueryOptions::default()).is_err());
}
