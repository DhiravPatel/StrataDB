//! `GROUP BY` aliases and positions, `HAVING`, `SELECT DISTINCT` and
//! `BETWEEN` (ADR-0074), run against data in segments and in memory. Every
//! result is compared with that of a query without the new form, in every way
//! the engine can run it.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::{Arc, Mutex};
use std::time::Duration;

use stratadb_common::cpu::thread_cpu_time;
use stratadb_common::{ErrorKind, TenantId};
use stratadb_query::{
    execute, execute_page, parse, Datum, PageRequest, PartialCache, QueryOptions, QueryOutput,
    ResultCache, StreamSink,
};
use stratadb_schema::{Event, Severity, Value};
use stratadb_storage::{Durability, Engine, EngineOptions, Snapshot};

const BASE: i64 = 1_795_170_600_000_000_000;
const MIN: i64 = 60_000_000_000;

fn t() -> TenantId {
    TenantId::new("a").unwrap()
}

/// 1,000 events: four segments and the memtable. `event_id` is unique; the
/// services have very different numbers of events; `n` is a number, a string,
/// null or missing.
fn snapshot() -> &'static Snapshot {
    static F: std::sync::OnceLock<(tempfile::TempDir, Engine, Snapshot)> =
        std::sync::OnceLock::new();
    &F.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.wal.durability = Durability::Async;
        let e = Engine::open(o).unwrap();
        for chunk in 0..5i64 {
            let events = (chunk * 200..(chunk + 1) * 200)
                .map(|i| {
                    let mut ev = Event::new(t(), BASE + i * MIN, BASE + i * MIN);
                    ev.event_id = Some(format!("e{i:04}"));
                    // svc-0: 1 event, svc-1: 3, svc-2: 5, ...
                    let service = (i as f64).sqrt() as i64;
                    ev.service = (service % 7 != 0).then(|| format!("svc-{service}"));
                    ev.severity =
                        [Severity::Info, Severity::Warn, Severity::Error][(i % 3) as usize];
                    ev.body = Some(Value::String(format!("m{}", i % 10)));
                    let n = match i % 6 {
                        0 => None,
                        1 => Some(Value::Null),
                        2 => Some(Value::String("5".into())),
                        3 => Some(Value::Float(i as f64 / 4.0)),
                        _ => Some(Value::Int(i % 50)),
                    };
                    if let Some(n) = n {
                        ev.attributes.insert("n".into(), n);
                    }
                    ev.attributes.insert("ms".into(), Value::Int(i % 100));
                    ev
                })
                .collect();
            e.write_batch(&t(), events).unwrap();
            if chunk < 4 {
                e.flush().unwrap();
            }
        }
        let s = e.snapshot(&t());
        (dir, e, s)
    })
    .2
}

fn run(sql: &str, o: &QueryOptions) -> QueryOutput {
    execute(snapshot(), sql, o).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn err(sql: &str) -> String {
    let e = execute(snapshot(), sql, &QueryOptions::default()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidInput, "{sql}: {e}");
    e.to_string()
}

/// The rows of `sql`, which must be the same however the query is run.
fn rows(sql: &str) -> Vec<Vec<Datum>> {
    let plain = QueryOptions {
        parallelism: 1,
        ..QueryOptions::default()
    };
    let want = run(sql, &plain).rows;
    let parallel = QueryOptions {
        parallelism: 4,
        target_ms_per_worker: 0.0,
        ..QueryOptions::default()
    };
    let scalar = QueryOptions {
        enable_vectorized: false,
        enable_late_materialization: false,
        enable_metadata_aggregates: false,
        enable_pruning: false,
        enable_group_presize: false,
        ..plain.clone()
    };
    let cached = QueryOptions {
        partial_cache: Some(Arc::new(PartialCache::new(1 << 20, None))),
        enable_metadata_aggregates: false,
        ..parallel.clone()
    };
    let whole = QueryOptions {
        result_cache: Some(Arc::new(ResultCache::new(1 << 20, None))),
        result_cache_ttl: Some(Duration::from_secs(600)),
        ..plain.clone()
    };
    for (o, name) in [
        (&parallel, "parallel"),
        (&scalar, "scalar"),
        (&cached, "partial cache, cold"),
        (&cached, "partial cache, warm"),
        (&whole, "result cache, cold"),
        (&whole, "result cache, warm"),
    ] {
        assert_eq!(run(sql, o).rows, want, "{name}: {sql}");
    }
    // Streamed: the blocks and the rest are the same rows.
    let blocks: Arc<Mutex<Vec<Vec<Datum>>>> = Arc::default();
    let into = Arc::clone(&blocks);
    let streamed = QueryOptions {
        stream: Some(StreamSink::new(move |b| {
            into.lock().unwrap().extend(b);
            Ok(())
        })),
        ..plain
    };
    let rest = run(sql, &streamed).rows;
    let mut got = std::mem::take(&mut *blocks.lock().unwrap());
    got.extend(rest);
    assert_eq!(got, want, "streamed: {sql}");
    want
}

fn int(d: &Datum) -> i64 {
    match d {
        Some(Value::Int(n)) => *n,
        d => panic!("{d:?}"),
    }
}

#[test]
fn group_by_an_alias_or_a_position() {
    let bucket = "time_bucket(INTERVAL '1 hour', event_time)";
    for (short, long) in [
        (
            format!("SELECT {bucket} AS bucket, count(*) AS n FROM logs GROUP BY bucket ORDER BY bucket"),
            format!("SELECT {bucket} AS bucket, count(*) AS n FROM logs GROUP BY {bucket} ORDER BY 1"),
        ),
        (
            format!("SELECT service, {bucket}, sum(attributes['ms']) FROM logs GROUP BY 1, 2 ORDER BY 3 DESC, 1, 2 LIMIT 9"),
            format!("SELECT service, {bucket}, sum(attributes['ms']) FROM logs GROUP BY service, {bucket} ORDER BY 3 DESC, 1, 2 LIMIT 9"),
        ),
        (
            "SELECT severity = 'ERROR' AS failed, count(*) FROM logs GROUP BY failed".into(),
            "SELECT severity = 'ERROR' AS failed, count(*) FROM logs GROUP BY severity = 'ERROR'".into(),
        ),
    ] {
        let got = rows(&short);
        assert!(got.len() > 1, "{short}");
        assert_eq!(got, rows(&long), "{short}");
    }
    // The column `severity`, not the alias.
    let by_column = rows(
        "SELECT severity AS body, count(*) AS severity FROM logs GROUP BY severity ORDER BY 1",
    );
    assert_eq!(by_column.len(), 3);
}

/// For each group of the query without `HAVING`: is it in the result?
fn check_having(select: &str, group: &str, having: &str, keep: impl Fn(&[Datum]) -> bool) {
    let all = rows(&format!("{select} FROM logs {group}"));
    let want: Vec<_> = all.iter().filter(|r| keep(r)).cloned().collect();
    assert!(
        !want.is_empty() && want.len() < all.len(),
        "{having}: {}",
        want.len()
    );
    let sql = format!("{select} FROM logs {group} HAVING {having}");
    assert_eq!(rows(&sql), want, "{having}");
    // Sorted and cut: the LIMIT counts the groups that HAVING left.
    for (order, desc) in [("ORDER BY 2 DESC, 1", true), ("ORDER BY 2, 1", false)] {
        let mut sorted = want.clone();
        sorted.sort_by(|a, b| {
            let by_count = int(&a[1]).cmp(&int(&b[1]));
            let by_key = stratadb_query::eval::sort_cmp(&a[0], &b[0]);
            if desc { by_count.reverse() } else { by_count }.then(by_key)
        });
        assert_eq!(rows(&format!("{sql} {order}")), sorted, "{having}");
        for k in [0, 1, 2, want.len(), want.len() + 5] {
            let top = rows(&format!("{sql} {order} LIMIT {k}"));
            assert_eq!(
                top,
                sorted[..k.min(sorted.len())],
                "{having} {order} LIMIT {k}"
            );
        }
    }
    // Top-k by the aggregate alone ranks the groups before it builds rows.
    let top = rows(&format!("{sql} ORDER BY 2 DESC LIMIT 1"));
    assert_eq!(
        int(&top[0][1]),
        want.iter().map(|r| int(&r[1])).max().unwrap()
    );
    let without_order = rows(&format!("{sql} LIMIT 1"));
    assert_eq!(without_order, want[..1], "{having}");
}

#[test]
fn having_keeps_the_groups_for_which_it_is_true() {
    let select = "SELECT service AS s, count(*) AS n, min(event_id)";
    let svc = |r: &[Datum]| match &r[0] {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let n = |r: &[Datum]| int(&r[1]);
    let by = "GROUP BY service";
    check_having(select, by, "count(*) > 30", |r| n(r) > 30);
    check_having(select, by, "n BETWEEN 20 AND 40", |r| {
        (20..=40).contains(&n(r))
    });
    check_having(select, by, "n NOT BETWEEN 20 AND 40", |r| {
        !(20..=40).contains(&n(r))
    });
    check_having(select, by, "service IS MISSING", |r| svc(r).is_none());
    // Unknown for the group without a service, so it is not kept.
    check_having(select, by, "s != 'svc-3'", |r| {
        svc(r).is_some_and(|s| s != "svc-3")
    });
    check_having(select, by, "NOT (s = 'svc-3' OR n > 30)", |r| {
        svc(r).is_some_and(|s| s != "svc-3") && n(r) <= 30
    });
    check_having(select, by, "s LIKE 'svc-1%' AND n > 25", |r| {
        svc(r).is_some_and(|s| s.starts_with("svc-1")) && n(r) > 25
    });
    check_having(select, by, "s IN ('svc-1', 'svc-2', 'svc-30')", |r| {
        svc(r).is_some_and(|s| ["svc-1", "svc-2", "svc-30"].contains(&s.as_str()))
    });
    check_having(
        select,
        by,
        "min(event_id) >= 'e0500'",
        |r| matches!(&r[2], Some(Value::String(e)) if e.as_str() >= "e0500"),
    );
    check_having(
        "SELECT time_bucket(INTERVAL '1 hour', event_time) AS hour, count(*)",
        "GROUP BY hour",
        "hour >= TIMESTAMP '2026-11-20T15:00:00Z'",
        |r| matches!(r[0], Some(Value::Timestamp(t)) if t >= BASE + 270 * MIN),
    );
}

#[test]
fn having_can_use_aggregates_that_are_not_selected() {
    let with = rows("SELECT service, max(attributes['ms']) FROM logs GROUP BY service");
    let want: Vec<_> = with
        .iter()
        .filter(|r| int(&r[1]) >= 90)
        .map(|r| r[..1].to_vec())
        .collect();
    assert!(!want.is_empty() && want.len() < with.len());
    let sql = "SELECT service FROM logs GROUP BY service HAVING max(attributes['ms']) >= 90";
    assert_eq!(rows(sql), want);
    // The attribute is the group key and the argument of an aggregate: null
    // and missing are groups, whose values are not counted.
    let sql = "SELECT attributes['n'] AS n FROM logs GROUP BY n \
               HAVING count(attributes['n']) = 0";
    assert_eq!(rows(sql).len(), 2);
    let all = rows("SELECT attributes['n'] AS n FROM logs GROUP BY n").len();
    let sql = "SELECT attributes['n'] AS n FROM logs GROUP BY n HAVING count(n) > 0";
    assert!(err(sql).contains("an alias can be used in"));
    let sql = "SELECT attributes['n'] FROM logs GROUP BY 1 HAVING count(attributes['n']) > 0";
    assert_eq!(rows(sql).len(), all - 2);
}

/// The groups of a unique key are the rows, so a condition on group keys
/// keeps what it keeps in `WHERE`, for every kind of value.
#[test]
fn having_evaluates_like_where() {
    let n = "attributes['n']";
    for cond in [
        format!("{n} = 5"),
        format!("{n} != 5"),
        format!("NOT {n} = 5"),
        format!("{n} = '5'"),
        format!("{n} > 20 OR {n} IS NULL"),
        format!("{n} IS MISSING OR {n} < 3"),
        format!("{n} IS NOT NULL AND {n} IS NOT MISSING"),
        format!("{n} BETWEEN 3 AND 30.5"),
        format!("{n} NOT BETWEEN 3 AND 30.5"),
        format!("{n} BETWEEN 30 AND 3"),
        format!("{n} NOT BETWEEN 30 AND 3"),
        format!("{n} BETWEEN NULL AND 9"),
        format!("{n} NOT BETWEEN 9 AND NULL"),
        format!("{n} IN (4, '5', NULL)"),
        format!("{n} NOT IN (4, '5')"),
        format!("{n} NOT IN (4, NULL)"),
        format!("{n} LIKE '%'"),
        "service NOT LIKE '%1%' AND body ILIKE 'M_'".into(),
        "time_bucket(INTERVAL '1 day', event_time) = TIMESTAMP '2026-11-21T00:00:00Z'".into(),
        "(severity = 'ERROR') = TRUE AND (service = 'svc-3' OR body = 'm2')".into(),
        "service".into(),
        "TRUE".into(),
        "NULL = 1".into(),
    ] {
        let a = rows(&format!(
            "SELECT event_id FROM logs WHERE {cond} ORDER BY event_id"
        ));
        let b = rows(&format!(
            "SELECT event_id FROM logs GROUP BY event_id, event_time, service, severity, body, {n} \
             HAVING {cond} ORDER BY event_id"
        ));
        assert_eq!(a, b, "{cond}");
    }
}

#[test]
fn having_without_group_by_keeps_or_drops_the_one_row() {
    let meta = |sql: &str| run(sql, &QueryOptions::default()).stats;
    for (having, kept, from_metadata) in [
        ("count(*) = 1000", true, true),
        ("count(*) > 1000", false, true),
        // Not selected, and still answered from metadata.
        (
            "min(event_time) < TIMESTAMP '2026-12-31T00:00:00Z'",
            true,
            true,
        ),
        ("max(attributes['ms']) = 99", true, false),
    ] {
        let sql = format!("SELECT count(*) FROM logs HAVING {having}");
        assert_eq!(rows(&sql).len(), usize::from(kept), "{having}");
        let s = meta(&sql);
        assert_eq!(s.rows_scanned == 0, from_metadata, "{having}: {s:?}");
    }
    // The row of a query that matches nothing has the count 0.
    let none = "SELECT count(*) FROM logs WHERE service = 'nobody' HAVING";
    assert_eq!(rows(&format!("{none} count(*) = 0")).len(), 1);
    assert_eq!(rows(&format!("{none} count(*) > 0")).len(), 0);
    // Without rows there are no groups to keep.
    let sql =
        "SELECT service FROM logs WHERE service = 'nobody' GROUP BY service HAVING count(*) = 0";
    assert_eq!(rows(sql).len(), 0);
}

#[test]
fn queries_that_differ_only_in_having_share_partials_but_not_results() {
    let o = QueryOptions {
        partial_cache: Some(Arc::new(PartialCache::new(1 << 20, None))),
        result_cache: Some(Arc::new(ResultCache::new(1 << 20, None))),
        result_cache_ttl: Some(Duration::from_secs(600)),
        ..QueryOptions::default()
    };
    let sql = |k: i64| {
        format!("SELECT service, count(*) FROM logs GROUP BY service HAVING count(*) > {k}")
    };
    let few = run(&sql(50), &o);
    let more = run(&sql(20), &o);
    assert!(!more.stats.result_from_cache);
    assert!(few.rows.len() < more.rows.len());
    assert_eq!(
        more.stats.rows_scanned, 200,
        "only the memtable: {:?}",
        more.stats
    );
    assert!(run(&sql(20), &o).stats.result_from_cache);
}

#[test]
fn distinct_is_grouping_by_the_select_list() {
    for (list, tail) in [
        ("service", ""),
        ("service, severity", " ORDER BY service DESC, severity"),
        ("severity, attributes['n']", " ORDER BY 2, 1 LIMIT 7"),
        (
            "attributes['n'] IS MISSING AS none, severity_number",
            " ORDER BY none",
        ),
        ("body", " LIMIT 3"),
    ] {
        let keys: Vec<&str> = list
            .split(", ")
            .map(|k| k.split(" AS ").next().unwrap())
            .collect();
        let long = format!("SELECT {list} FROM logs GROUP BY {}{tail}", keys.join(", "));
        let got = rows(&format!("SELECT DISTINCT {list} FROM logs{tail}"));
        assert!(got.len() > 1);
        assert_eq!(got, rows(&long), "{list}");
        for (i, r) in got.iter().enumerate() {
            assert!(!got[..i].contains(r), "{list}: {r:?} twice");
        }
    }
    // Null, missing, 5 and '5' are different values; every event is itself.
    assert_eq!(rows("SELECT DISTINCT * FROM logs").len(), 1000);
    assert_eq!(
        rows("SELECT DISTINCT service FROM logs WHERE service = 'nobody'").len(),
        0
    );
    let sql = "SELECT DISTINCT service FROM logs WHERE service IS MISSING";
    assert_eq!(rows(sql), [[None]]);
    assert!(err("SELECT DISTINCT service FROM logs ORDER BY body").contains("SELECT DISTINCT"));
}

#[test]
fn distinct_is_held_to_the_memory_and_row_limits() {
    let sql = "SELECT DISTINCT event_id FROM logs";
    let ends = |sql: &str, max_memory_bytes| {
        let o = QueryOptions {
            max_memory_bytes,
            parallelism: 1,
            ..QueryOptions::default()
        };
        execute(snapshot(), sql, &o)
            .map_err(|e| e.kind())
            .map(|o| o.rows)
    };
    let limits: Vec<usize> = (0..30).map(|i| 8_000 + i * 12_000).collect();
    let distinct: Vec<_> = limits.iter().map(|m| ends(sql, *m)).collect();
    assert_eq!(distinct[0], Err(ErrorKind::ResourceExhausted));
    assert_eq!(distinct[29].as_ref().map(Vec::len), Ok(1000));
    let long = "SELECT event_id FROM logs GROUP BY event_id";
    let grouped: Vec<_> = limits.iter().map(|m| ends(long, *m)).collect();
    assert_eq!(distinct, grouped);
    let o = QueryOptions {
        max_result_rows: 999,
        ..QueryOptions::default()
    };
    let e = execute(snapshot(), sql, &o).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::ResourceExhausted, "{e}");
    // HAVING and LIMIT come before the row limit.
    run(&format!("{sql} LIMIT 999"), &o);
    run(
        "SELECT event_id FROM logs GROUP BY event_id HAVING min(event_id) < 'e0999'",
        &o,
    );
}

#[test]
fn between_reads_as_little_as_two_comparisons() {
    let ts = |m: i64| {
        format!(
            "TIMESTAMP '{}'",
            stratadb_common::time::format_rfc3339(BASE + m * MIN)
        )
    };
    let (a, b) = (ts(210), ts(390));
    let short = format!("SELECT event_id FROM logs WHERE event_time BETWEEN {a} AND {b}");
    let long = format!("SELECT event_id FROM logs WHERE event_time >= {a} AND event_time <= {b}");
    assert_eq!(rows(&short), rows(&long));
    assert_eq!(rows(&short).len(), 181);
    let s = run(&short, &QueryOptions::default()).stats;
    assert_eq!(
        (s.segments_scanned, s.segments_pruned_time),
        (1, 3),
        "{s:?}"
    );
    // Whole sources inside the bounds are counted without reading them.
    let count = format!(
        "SELECT count(*) FROM logs WHERE event_time BETWEEN {} AND {b}",
        ts(-5)
    );
    let s = run(&count, &QueryOptions::default());
    assert_eq!(s.rows, [[Some(Value::Int(391))]]);
    assert_eq!(s.stats.sources_from_metadata, 1, "{:?}", s.stats);
}

#[test]
fn only_row_queries_are_paginated() {
    let page = |sql: &str, cursor| {
        let req = PageRequest {
            page_size: 7,
            cursor,
        };
        execute_page(snapshot(), sql, &QueryOptions::default(), &req)
    };
    for sql in [
        "SELECT DISTINCT service FROM logs",
        "SELECT service FROM logs GROUP BY 1",
        "SELECT count(*) FROM logs HAVING count(*) > 1",
    ] {
        let prepared = parse(sql, &QueryOptions::default())
            .unwrap()
            .plan()
            .unwrap();
        assert!(!prepared.paginable());
        let e = page(sql, None).unwrap_err();
        assert!(e.to_string().contains("cannot be paginated"), "{e}");
    }
    let sql =
        "SELECT event_id FROM logs WHERE attributes['ms'] BETWEEN 10 AND 12 ORDER BY event_id DESC";
    let (mut got, mut cursor) = (Vec::new(), None);
    loop {
        let p = page(sql, cursor).unwrap();
        got.extend(p.output.rows);
        cursor = p.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(got, rows(sql));
    assert_eq!(got.len(), 30);
}

#[test]
fn explain_shows_having_as_written() {
    let sql = "EXPLAIN ANALYZE SELECT service, count(*) AS n FROM logs GROUP BY 1 \
               HAVING n > 30 AND max(event_id) BETWEEN 'a' AND 'z' ORDER BY n LIMIT 3";
    let text = run(sql, &QueryOptions::default()).explain.unwrap();
    assert!(
        text.contains("\nHaving: ((n > 30 AND max(event_id) >= 'a') AND max(event_id) <= 'z')\n"),
        "{text}"
    );
    assert!(
        text.contains("group by [service] compute [count(*), max(event_id)]"),
        "{text}"
    );
}

/// Planning comes before admission and has no time limit, so the uses of an
/// alias must not cost its whole expression each.
#[test]
fn a_large_select_item_can_be_named_many_times() {
    let large = (0..2_000).map(|i| format!("body='m{i}'"));
    let large = large.collect::<Vec<_>>().join(" OR ");
    let cost = |sql: &str| {
        let plan = |_| {
            let started = thread_cpu_time();
            let q = parse(sql, &QueryOptions::default()).unwrap();
            q.plan().unwrap();
            thread_cpu_time() - started
        };
        (0..3).map(plan).min().unwrap()
    };
    for (head, name, op) in [
        (
            format!("SELECT count({large}) AS n FROM logs HAVING "),
            "n=1",
            " OR ",
        ),
        (
            format!("SELECT {large} AS n FROM logs GROUP BY 1 HAVING "),
            "n=1",
            " OR ",
        ),
        (format!("SELECT {large} AS n FROM logs GROUP BY "), "n", ","),
    ] {
        let once = cost(&format!("{head}{name}"));
        let often = cost(&format!("{head}{}", vec![name; 3_000].join(op)));
        assert!(often < once * 10, "{name}{op}: {often:?}, once {once:?}");
    }
}
