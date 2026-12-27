//! A stack overflow aborts the process, so one query could end the service
//! for every tenant. These tests send the longest and the most deeply nested
//! queries the parser accepts through every walk over an expression (parse,
//! plan, print, estimate, execute, cache keys, clone, compare, drop) on half
//! the stack of the server's threads.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::Arc;
use std::time::Duration;

use stratadb_common::threads::STACK_BYTES;
use stratadb_common::{ErrorKind, TenantId};
use stratadb_query::ast::Expr;
use stratadb_query::parser::{parse, ParseLimits};
use stratadb_query::{
    execute_page_prepared, execute_prepared, Datum, PageRequest, PartialCache, QueryOptions,
    ResultCache,
};
use stratadb_schema::{Event, Limits, Severity, Value};
use stratadb_storage::{Durability, Engine, EngineOptions, Snapshot};

const TIME: i64 = 1_795_170_600_000_000_000; // 2026-11-20T10:30:00Z
const EXPLAIN: &str = "EXPLAIN ANALYZE ";
const WHERE: &str = "SELECT event_id FROM logs WHERE ";
const HAVING: &str = "SELECT count(*) FROM logs GROUP BY event_time, service, body HAVING ";

fn on_half_the_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(STACK_BYTES / 2)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

/// 30 events: two segments and the memtable.
fn fixture(dir: &std::path::Path) -> (Engine, TenantId) {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    let t = TenantId::new("a").unwrap();
    for chunk in 0..3 {
        let events = (chunk * 10..chunk * 10 + 10)
            .map(|i| {
                let mut e = Event::new(t.clone(), TIME + i, TIME + i);
                e.event_id = Some(format!("e{i}"));
                e.service = (i % 3 != 0).then(|| "a".to_owned());
                e.severity = Severity::Info;
                e.body = (i % 5 != 0).then(|| Value::String(format!("m{i}")));
                e.attributes.insert("n".into(), Value::Int(i));
                e
            })
            .collect();
        e.write_batch(&t, events).unwrap();
        if chunk < 2 {
            e.flush().unwrap();
        }
    }
    (e, t)
}

/// Every walk over the query's expressions; the rows, which must not depend
/// on how the filter is evaluated.
fn run(snap: &Snapshot, sql: &str) -> Vec<Vec<Datum>> {
    let lim = ParseLimits::default();
    let stmt = parse(sql, &lim).unwrap();
    assert!(stmt.clone() == stmt);
    drop(stmt);
    let opts = QueryOptions {
        parallelism: 1,
        timeout: Duration::from_secs(600),
        ..QueryOptions::default()
    };
    let prepare = |sql: &str| stratadb_query::parse(sql, &opts).unwrap().plan().unwrap();
    let explain = prepare(&format!("{EXPLAIN}{sql}"));
    let out = execute_prepared(snap, &explain, &opts).unwrap();
    assert!(out.explain.is_some());
    let q = prepare(sql);
    let rows = execute_prepared(snap, &q, &opts).unwrap().rows;
    let scalar = QueryOptions {
        enable_vectorized: false,
        enable_late_materialization: false,
        ..opts.clone()
    };
    assert_eq!(execute_prepared(snap, &q, &scalar).unwrap().rows, rows);
    // The scan pool and the caches, whose keys print the plan.
    let cached = QueryOptions {
        parallelism: 4,
        target_ms_per_worker: 0.0,
        partial_cache: Some(Arc::new(PartialCache::new(1 << 20, None))),
        result_cache: Some(Arc::new(ResultCache::new(1 << 20, None))),
        result_cache_ttl: Some(Duration::from_secs(60)),
        ..opts.clone()
    };
    for _ in 0..2 {
        assert_eq!(execute_prepared(snap, &q, &cached).unwrap().rows, rows);
    }
    if q.paginable() {
        let page = PageRequest {
            page_size: 1000,
            cursor: None,
        };
        execute_page_prepared(snap, &q, &opts, &page).unwrap();
    }
    rows
}

/// `head`, as many `term`s joined by `op` as an EXPLAIN of it may hold, and
/// `tail`.
fn chain(head: &str, op: &str, tail: &str, term: impl Fn(usize) -> String) -> String {
    let max = ParseLimits::default().max_query_bytes - EXPLAIN.len();
    let mut s = head.to_owned() + &term(0);
    for i in 1.. {
        let t = term(i);
        if s.len() + op.len() + t.len() + tail.len() > max {
            break;
        }
        s.push_str(op);
        s.push_str(&t);
    }
    s + tail
}

#[test]
fn the_longest_chains_run_on_a_small_stack() {
    let dir = tempfile::tempdir().unwrap();
    let (e, t) = fixture(dir.path());
    let snap = e.snapshot(&t);
    on_half_the_stack(move || {
        let where_ = |op: &str, term: &dyn Fn(usize) -> String| chain(WHERE, op, "", term);
        // The query that ended the server, and every other kind of operand.
        let like = |i: usize| format!("body LIKE '%q{i}%'");
        assert!(run(&snap, &where_(" OR ", &like)).is_empty());
        assert_eq!(
            run(&snap, &where_(" AND ", &|i| format!("NOT {}", like(i)))).len(),
            24
        );
        assert_eq!(
            run(&snap, &where_(" OR ", &|i| format!("body='m{i}'"))).len(),
            24
        );
        // Operands that the row evaluator answers.
        let row = |i: usize| format!("body=(service='s{i}')");
        assert!(run(&snap, &where_(" OR ", &row)).is_empty());
        assert!(run(&snap, &where_(" AND ", &row)).is_empty());
        // Chains in chains, and the same operand many times.
        run(
            &snap,
            &where_(" OR ", &|i| format!("body='m{i}' AND service='a'")),
        );
        run(
            &snap,
            &where_(" AND ", &|i| format!("(body!='m{i}' OR service='a')")),
        );
        run(&snap, &where_(" OR ", &|_| "body".to_owned()));
        // Operands that skip segments.
        let key = |i: usize| format!("attributes['k{i}']='v'");
        assert!(run(&snap, &where_(" AND ", &key)).is_empty());
        // Not only in WHERE.
        for op in [" OR ", " AND "] {
            let term = |i: usize| format!("body='m{i}'");
            for (head, tail) in [
                ("SELECT event_id, ", " AS x FROM logs"),
                ("SELECT event_id FROM logs ORDER BY ", " LIMIT 5"),
                ("SELECT count(*) FROM logs GROUP BY ", ""),
                ("SELECT count(", ") FROM logs"),
                ("SELECT count(DISTINCT ", ") FROM logs"),
                ("SELECT approx_top_k(", ", 5) FROM logs"),
                // The value before BETWEEN is copied.
                (
                    "SELECT event_id FROM logs WHERE (",
                    ") BETWEEN FALSE AND TRUE",
                ),
                ("SELECT DISTINCT ", " FROM logs"),
                ("SELECT count(*), ", " AS x FROM logs GROUP BY x HAVING x"),
                (
                    "SELECT service FROM logs GROUP BY service, body HAVING ",
                    "",
                ),
                (
                    "SELECT service, count(*) FROM logs WHERE NOT (",
                    ") GROUP BY service",
                ),
            ] {
                run(&snap, &chain(head, op, tail, term));
            }
        }
        let between = |i: usize| format!("body BETWEEN 'm{i}' AND 'm{i}'");
        assert_eq!(run(&snap, &where_(" OR ", &between)).len(), 24);
        let head = "SELECT count(*) FROM logs GROUP BY service HAVING ";
        let agg = |i: usize| format!("count(attributes['k{i}'])=0");
        assert_eq!(run(&snap, &chain(head, " AND ", "", agg)).len(), 2);
        run(
            &snap,
            &chain("SELECT body FROM logs GROUP BY ", ",", "", |_| "1".into()),
        );
        let list = chain("", ",", "", |i| i.to_string());
        let list: Vec<&str> = list.split(',').take(10_000).collect();
        let sql = format!("{WHERE}attributes['n'] IN ({})", list.join(","));
        assert_eq!(run(&snap, &sql).len(), 30);
        // A chain that ends in an error is dropped by the parser.
        let sql = where_(" OR ", &|i| format!("body='m{i}'"));
        let e = parse(&format!("{sql} OR"), &ParseLimits::default()).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidInput);
    });
}

/// `(open, innermost, close)` of one nesting level, by the nodes it adds.
const NESTED: [(&str, &str, &str); 20] = [
    ("(", "body='m1'", ")"),
    ("NOT ", "body='m1'", ""),
    ("NOT (", "body='m1'", ")"),
    ("service='a' OR (", "body='m1'", ")"),
    ("service!='a' AND (", "body='m1'", ")"),
    ("(", "body='m1'", " OR service='a')"),
    ("body!='b' AND (service='a' OR NOT (", "body='m1'", "))"),
    ("(", "body='m1'", ")=TRUE"),
    ("TRUE=(", "body='m1'", ")"),
    ("(", "body='m1'", ") IS NOT NULL"),
    ("(", "body='m1'", ") IS NOT MISSING"),
    ("(", "body='m1'", ") IN (TRUE, FALSE)"),
    ("(", "body='m1'", ") LIKE 'x'"),
    ("time_bucket(INTERVAL '1 s', ", "event_time", ")"),
    ("service='a' OR body!='b' AND TRUE=(", "body='m1'", ")"),
    // The most nodes one level can add: OR, AND, a predicate, a function.
    (
        "service='a' OR body!='b' AND NULL!=time_bucket(INTERVAL '1 s', ",
        "body='m1'",
        ")",
    ),
    (
        "service='a' OR body!='b' AND event_time=time_bucket(INTERVAL '1 s', ",
        "event_time",
        ")",
    ),
    ("NULL NOT BETWEEN 1 AND (", "body='m1'", ")"),
    ("service='a' OR 5 BETWEEN (", "body='m1'", ") AND 9"),
    // The bounds of BETWEEN are a level of their own, for its two nodes.
    (
        "service='a' OR body!='b' AND NULL BETWEEN time_bucket(INTERVAL '1 s', ",
        "body='m1'",
        ") AND 1",
    ),
];

/// Like [`NESTED`], but refused, and only after the parser has gone all the
/// way down (through one more call per level than an accepted query needs).
const REFUSED: [(&str, &str, &str); 9] = [
    ("body IN ((", "1", "))"),
    (
        "service='a' OR body!='b' AND NULL IN (time_bucket(INTERVAL '1 s', ",
        "1",
        "))",
    ),
    ("NULL!=count(", "1", ")"),
    ("NULL IN (approx_quantile(", "1", ", 0.5))"),
    ("NULL IN (approx_quantile(body, ", "1", "))"),
    // Each BETWEEN would double the value before it.
    ("(", "body='m1'", ") BETWEEN FALSE AND TRUE"),
    ("NULL IN (count(DISTINCT ", "1", "))"),
    ("NULL IN (approx_top_k(", "1", ", 5))"),
    ("NULL IN (approx_top_k(body, ", "1", "))"),
];

fn height(e: &Expr) -> usize {
    1 + match e {
        Expr::Column(_) | Expr::Literal(_) | Expr::Computed { .. } => 0,
        Expr::Cmp(a, _, b) => height(a).max(height(b)),
        Expr::And(v) | Expr::Or(v) => v.iter().map(height).max().unwrap_or(0),
        Expr::Not(e)
        | Expr::IsNull { expr: e, .. }
        | Expr::IsMissing { expr: e, .. }
        | Expr::InList { expr: e, .. }
        | Expr::Like { expr: e, .. }
        | Expr::TimeBucket { expr: e, .. } => height(e),
        Expr::Agg { arg, .. } => arg.as_deref().map_or(0, height),
    }
}

#[test]
fn the_deepest_nesting_runs_on_a_small_stack() {
    let dir = tempfile::tempdir().unwrap();
    let (e, t) = fixture(dir.path());
    let snap = e.snapshot(&t);
    on_half_the_stack(move || {
        let lim = ParseLimits::default();
        let mut highest = 0;
        for (open, core, close) in NESTED {
            for (head, tail) in [
                (WHERE, ""),
                ("SELECT event_id, ", " FROM logs"),
                ("SELECT count(*) FROM logs GROUP BY ", ""),
                ("SELECT event_id FROM logs ORDER BY ", " LIMIT 5"),
                ("SELECT max(", ") FROM logs"),
                ("SELECT count(", ") FROM logs"),
                ("SELECT count(DISTINCT ", ") FROM logs"),
                ("SELECT approx_top_k(", ", 5) FROM logs"),
                ("SELECT DISTINCT ", " FROM logs"),
                ("SELECT count(*), ", " AS x FROM logs GROUP BY x"),
                (HAVING, ""),
            ] {
                let nested =
                    |n: usize| format!("{head}{}{core}{}{tail}", open.repeat(n), close.repeat(n));
                let refused = (1..=lim.max_depth)
                    .find(|n| parse(&nested(*n), &lim).is_err())
                    .unwrap();
                let e = parse(&nested(refused), &lim).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::InvalidInput);
                assert!(e.to_string().contains("nesting exceeds 64"), "{e}");
                let deepest = nested(refused - 1);
                if let Some(f) = parse(&deepest, &lim).unwrap().query.filter {
                    highest = highest.max(height(&f));
                }
                run(&snap, &deepest);
                if head == WHERE || head == HAVING {
                    // The same on a system table, whose names are resolved
                    // and whose rows are read in another way.
                    let mut sql = deepest.clone();
                    for (column, other) in [
                        ("event_id", "id"),
                        ("event_time", "created_at"),
                        ("service", "table_name"),
                        ("body", "indexes"),
                        ("FROM logs", "FROM system.parts"),
                    ] {
                        sql = sql.replace(column, other);
                    }
                    run(&snap, &sql);
                }
                if head == HAVING {
                    // The deepest condition on the alias of the deepest value.
                    let value = &deepest[HAVING.len()..];
                    let n = refused - 1;
                    let cond = format!("{}x{}", open.repeat(n), close.repeat(n));
                    let sql = format!(
                        "SELECT {value} AS x FROM logs GROUP BY x, event_time, service, body \
                         HAVING {cond}"
                    );
                    let having = parse(&sql, &lim).unwrap().query.having.unwrap();
                    highest = highest.max(height(&having));
                    run(&snap, &sql);
                }
                if head == WHERE && !open.contains("BETWEEN") {
                    let value = format!("({}", nested(refused - 2).replacen(WHERE, "", 1));
                    run(&snap, &format!("{WHERE}{value}) BETWEEN FALSE AND TRUE"));
                }
            }
        }
        for (open, core, close) in REFUSED {
            for n in [2, lim.max_depth - 1, lim.max_depth, 500] {
                let sql = format!("{WHERE}{}{core}{}", open.repeat(n), close.repeat(n));
                let e = parse(&sql, &lim).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::InvalidInput);
                let too_deep = e.to_string().contains("nesting exceeds 64");
                assert_eq!(too_deep, n >= lim.max_depth, "{e}");
            }
        }
        // What a new construct that adds nodes without counting as nesting
        // would exceed.
        assert!(
            (3 * lim.max_depth..=4 * lim.max_depth).contains(&highest),
            "{highest}"
        );
    });
}

#[test]
fn deep_attribute_values_run_on_a_small_stack() {
    let dir = tempfile::tempdir().unwrap();
    let (e, t) = fixture(dir.path());
    on_half_the_stack(move || {
        let lim = Limits::default();
        let event = |id: &str, open: &str, close: &str, n: usize| {
            let v = open.repeat(n) + "1" + &close.repeat(n);
            let json = format!("{{\"event_id\":\"{id}\",\"attributes\":{{\"d\":{v}}}}}");
            stratadb_schema::json::event_from_str(&json, &t, TIME, &lim)
        };
        for (id, open, close) in [("deep1", "[", "]"), ("deep2", "{\"k\":", "}")] {
            let event = |n: usize| event(id, open, close, n);
            let refused = (1..100).find(|n| event(*n).is_err()).unwrap();
            assert!(refused > 4, "{refused}");
            for n in [refused, 100_000] {
                let e = event(n).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::InvalidInput);
            }
            let ev = event(refused - 1).unwrap();
            e.write_batch(&t, vec![ev]).unwrap();
            for sql in [
                "SELECT * FROM logs WHERE event_id LIKE 'deep%'",
                "SELECT attributes['d'], count(*) FROM logs GROUP BY attributes['d']",
                "SELECT event_id FROM logs ORDER BY attributes['d'], event_id",
                "SELECT event_id FROM logs WHERE attributes['d'] IS NOT NULL OR attributes IN (1)",
                &format!("SELECT max(attributes['d']) FROM logs WHERE event_id = '{id}'"),
            ] {
                run(&e.snapshot(&t), sql);
            }
            e.flush().unwrap();
        }
        let sql = "SELECT count(*) FROM logs WHERE event_id LIKE 'deep%'";
        assert_eq!(run(&e.snapshot(&t), sql), [[Some(Value::Int(2))]]);
    });
}
