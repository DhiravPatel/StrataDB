//! `approx_top_k(x, k)` (ADR-0065):
//! - exact while a group has at most 1024 different values (4k for a large
//!   `k`), checked against a simple model over random data;
//! - beyond that, every count within its stated error, and that error within
//!   the documented share of the values;
//! - the same result whatever the parallelism, the partial cache (miss, hit,
//!   partly filled) and the execution path;
//! - memory of the counters and of the returned lists is charged;
//! - `stats.top_k_estimated`, syntax, column name and EXPLAIN.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;
use stratadb_common::memory::MemoryTracker;
use stratadb_common::{ErrorKind, TenantId};
use stratadb_query::eval::sort_cmp;
use stratadb_query::{
    approx_top_k_capacity, approx_top_k_kept, ast::TopKSize, execute, fingerprint, Datum,
    PartialCache, QueryOptions, QueryOutput, ResultCache,
};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;
const SEGMENTS: i64 = 6;
const ROWS: i64 = 2000;
const TOTAL: i64 = SEGMENTS * ROWS + 1000;

fn tenant() -> TenantId {
    TenantId::new("topk").unwrap()
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// `user` of row `n`: a third of the rows belong to 8 users, the others to
/// one of 100,000.
fn user(n: i64) -> String {
    let r = mix(n as u64);
    if r.is_multiple_of(3) {
        format!("heavy-{}", (r >> 8) % 8)
    } else {
        format!("u{}", (r >> 8) % 100_000)
    }
}

/// `service`: 5 names with uneven counts (a dictionary column); `g` `n % 7`;
/// `num`: 0 to 11, integers on even rows and floats on odd ones; `trace_id`:
/// the user, as a plain string column.
fn event(n: i64) -> Event {
    let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
    let r = mix(n as u64 ^ 77);
    ev.service = Some(format!("svc-{}", (r % 25).isqrt()));
    ev.trace_id = Some(user(n));
    let a = &mut ev.attributes;
    a.insert("user".into(), Value::String(user(n)));
    a.insert("g".into(), Value::Int(n % 7));
    let k = (r >> 9) % 12;
    a.insert(
        "num".into(),
        if n % 2 == 0 {
            Value::Int(k as i64)
        } else {
            Value::Float(k as f64)
        },
    );
    ev
}

fn engine(dir: &std::path::Path) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.compaction.min_inputs = 2;
    o.old_segments_lifetime = Duration::ZERO;
    Engine::open(o).unwrap()
}

fn table(dir: &std::path::Path) -> Engine {
    let e = engine(dir);
    for s in 0..SEGMENTS {
        e.write_batch(&tenant(), (s * ROWS..(s + 1) * ROWS).map(event).collect())
            .unwrap();
        e.flush().unwrap();
    }
    e.write_batch(&tenant(), (SEGMENTS * ROWS..TOTAL).map(event).collect())
        .unwrap();
    e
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

fn parallel(n: usize) -> QueryOptions {
    QueryOptions {
        parallelism: n,
        target_ms_per_worker: 0.0,
        ..QueryOptions::default()
    }
}

/// Ways to run a query that must give the same rows, estimates included.
fn variants(cache: &Arc<PartialCache>) -> Vec<(&'static str, QueryOptions)> {
    let cached = |n| QueryOptions {
        partial_cache: Some(Arc::clone(cache)),
        ..parallel(n)
    };
    vec![
        ("2 workers", parallel(2)),
        ("5 workers", parallel(5)),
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
                enable_pruning: false,
                ..sequential()
            },
        ),
        (
            "no text columns",
            QueryOptions {
                enable_text_columns: false,
                enable_dense_groups: false,
                ..parallel(3)
            },
        ),
        ("cache miss", cached(4)),
        ("cache hit", cached(4)),
        ("cache hit, 1 worker", cached(1)),
    ]
}

/// `(value, count, error)` of each entry.
fn list(d: &Datum) -> Vec<(Value, i64, i64)> {
    let Some(Value::List(l)) = d else {
        panic!("expected a list, got {d:?}")
    };
    l.iter()
        .map(|o| {
            let Value::Map(m) = o else { panic!("{o:?}") };
            assert_eq!(m.keys().collect::<Vec<_>>(), ["count", "error", "value"]);
            let int = |k: &str| match m[k] {
                Value::Int(i) => i,
                ref v => panic!("{v:?}"),
            };
            (m["value"].clone(), int("count"), int("error"))
        })
        .collect()
}

/// The model: every value with its count, most frequent first, ties by value.
fn counts(vals: &[Datum]) -> Vec<(Value, i64, i64)> {
    let mut v: Vec<&Datum> = vals
        .iter()
        .filter(|d| !matches!(d, None | Some(Value::Null | Value::List(_) | Value::Map(_))))
        .collect();
    v.sort_by(|a, b| sort_cmp(a, b));
    let mut out: Vec<(Datum, i64)> = Vec::new();
    for d in v {
        match out.last_mut() {
            Some((last, n)) if sort_cmp(last, d).is_eq() => *n += 1,
            _ => out.push((d.clone(), 1)),
        }
    }
    out.sort_by_key(|(_, n)| std::cmp::Reverse(*n)); // stable: ties by value
    out.into_iter().map(|(d, n)| (d.unwrap(), n, 0)).collect()
}

fn same(got: &[(Value, i64, i64)], want: &[(Value, i64, i64)]) -> bool {
    got.len() == want.len()
        && got.iter().zip(want).all(|(a, b)| {
            sort_cmp(&Some(a.0.clone()), &Some(b.0.clone())).is_eq() && (a.1, a.2) == (b.1, b.2)
        })
}

fn attr() -> impl Strategy<Value = Option<Value>> {
    prop_oneof![
        1 => Just(None),
        1 => Just(Some(Value::Null)),
        4 => (0i64..8).prop_map(|i| Some(Value::Int(i))),
        3 => (0i64..8).prop_map(|i| Some(Value::Float(i as f64))),
        1 => (0i64..8).prop_map(|i| Some(Value::Float(i as f64 / 2.0))),
        1 => any::<bool>().prop_map(|b| Some(Value::Bool(b))),
        4 => "[a-c]{0,2}".prop_map(|s| Some(Value::String(s))),
        1 => Just(Some(Value::List(vec![Value::Int(1)]))),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Few different values: exactly the model's list, on every path.
    #[test]
    fn small_sets_equal_the_model(
        rows in proptest::collection::vec((attr(), attr(), 0u8..4, 0i64..5), 0..400),
        parts in 0usize..5,
        k in 1i64..12,
        grouped in any::<bool>(),
    ) {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        let events: Vec<Event> = rows
            .iter()
            .enumerate()
            .map(|(n, (x, body, service, g))| {
                let mut ev = Event::new(tenant(), BASE + n as i64, BASE);
                ev.service = (*service > 0).then(|| format!("s{service}"));
                ev.body = body.clone();
                ev.attributes.insert("g".into(), Value::Int(*g));
                if let Some(x) = x {
                    ev.attributes.insert("x".into(), x.clone());
                }
                ev
            })
            .collect();
        let size = events.len().div_ceil(parts + 1).max(1);
        for (i, c) in events.chunks(size).enumerate() {
            e.write_batch(&tenant(), c.to_vec()).unwrap();
            if i < parts {
                e.flush().unwrap();
            }
        }
        let args = ["attributes['x']", "body", "service"];
        let g = if grouped { "attributes['g']" } else { "tenant_id" };
        let mut groups: BTreeMap<String, Vec<Vec<Datum>>> = BTreeMap::new();
        for mut r in run(&e, &format!("SELECT {g}, {} FROM logs", args.join(", ")), &sequential()).rows {
            let key = format!("{:?}", r.remove(0));
            groups.entry(key).or_default().push(r);
        }
        let calls = args.map(|a| format!("approx_top_k({a}, {k})")).join(", ");
        let sql = format!("SELECT {g}, {calls} FROM logs GROUP BY {g}");
        let cache = Arc::new(PartialCache::new(64 << 20, None));
        let mut all = variants(&cache);
        all.push(("sequential", sequential()));
        for (name, o) in all {
            let out = run(&e, &sql, &o);
            prop_assert_eq!(out.stats.top_k_estimated, 0);
            prop_assert_eq!(out.rows.len(), groups.len());
            for r in &out.rows {
                let rows = &groups[&format!("{:?}", r[0])];
                for j in 0..args.len() {
                    let col: Vec<Datum> = rows.iter().map(|r| r[j].clone()).collect();
                    let mut want = counts(&col);
                    want.truncate(k as usize);
                    let got = list(&r[j + 1]);
                    prop_assert!(same(&got, &want), "{name}: {} {:?}: {got:?}, not {want:?}", args[j], r[0]);
                }
            }
        }
    }
}

/// More different values than counters: every count within its error, the
/// error within the documented share, the heavy values first, and the same
/// rows on every path.
#[test]
fn estimates_are_bounded_and_do_not_depend_on_the_path() {
    let d = tempfile::tempdir().unwrap();
    let e = table(d.path());
    let k = TopKSize::new(10).unwrap();
    assert_eq!(
        (approx_top_k_capacity(k), approx_top_k_kept(k)),
        (1024, 512)
    );
    let sql = "SELECT approx_top_k(attributes['user'], 10), approx_top_k(trace_id, 10), \
               approx_top_k(service, 10), approx_top_k(attributes['num'], 3), count(*) FROM logs";
    let base = run(&e, sql, &sequential());
    assert_eq!(base.stats.top_k_estimated, 2, "user and trace_id");
    let mut truth: BTreeMap<String, i64> = BTreeMap::new();
    for n in 0..TOTAL {
        *truth.entry(user(n)).or_default() += 1;
    }
    assert!(truth.len() > 5000);
    let r = &base.rows[0];
    for d in &r[..2] {
        let got = list(d);
        assert_eq!(got.len(), 10);
        for (v, count, error) in &got {
            let t = truth[v.as_str().unwrap()];
            assert!(
                count - error <= t && t <= *count,
                "{v:?} {count} {error} {t}"
            );
            assert!(*error <= TOTAL / 513, "{error}");
        }
        let mut heavy: Vec<&str> = got[..8].iter().map(|x| x.0.as_str().unwrap()).collect();
        heavy.sort_unstable();
        let want: Vec<String> = (0..8).map(|i| format!("heavy-{i}")).collect();
        assert_eq!(heavy, want);
        assert!(got.iter().any(|x| x.2 > 0), "some counts are estimates");
    }
    assert_eq!(r[0], r[1], "the same values in a column and an attribute");
    let col = |f: &dyn Fn(i64) -> Datum| (0..TOTAL).map(f).collect::<Vec<_>>();
    let services = counts(&col(&|n| event(n).service.map(Value::String)));
    assert!(same(&list(&r[2]), &services), "{:?}", r[2]);
    let mut nums = counts(&col(&|n| event(n).attributes.remove("num")));
    nums.truncate(3);
    assert!(same(&list(&r[3]), &nums), "{:?} {nums:?}", r[3]);
    // A number is shown in one form, whichever of its forms came first.
    assert!(list(&r[3]).iter().all(|x| matches!(x.0, Value::Int(_))));

    let grouped = "SELECT attributes['g'], approx_top_k(attributes['user'], 5) AS top FROM logs \
                   GROUP BY attributes['g'] ORDER BY attributes['g']";
    let by_top = "SELECT attributes['g'], approx_top_k(attributes['user'], 5) AS top FROM logs \
                  WHERE service != 'svc-1' GROUP BY attributes['g'] ORDER BY top DESC LIMIT 4";
    for sql in [sql, grouped, by_top] {
        let base = run(&e, sql, &sequential());
        assert!(base.stats.top_k_estimated > 0, "{sql}");
        let cache = Arc::new(PartialCache::new(64 << 20, None));
        for (name, o) in variants(&cache) {
            let out = run(&e, sql, &o);
            assert_eq!(out.rows, base.rows, "{name}: {sql}");
            assert_eq!(out.stats.top_k_estimated, base.stats.top_k_estimated);
            assert_eq!(
                out.stats.partials_from_cache > 0,
                name.starts_with("cache hit"),
                "{name}"
            );
        }
        // New data: old segments from the cache, the new one read.
        e.write_batch(&tenant(), (TOTAL..TOTAL + 500).map(event).collect())
            .unwrap();
        e.flush().unwrap();
        let fresh = run(&e, sql, &sequential()).rows;
        let partly = run(&e, sql, &variants(&cache)[4].1);
        assert_eq!(
            partly.stats.partials_from_cache,
            SEGMENTS as u64 + cached_extra(&e)
        );
        assert_eq!(partly.rows, fresh, "partly cached: {sql}");
    }
}

/// Values that lose their counter and come back, with all counts equal when
/// they are dropped: any count left out (of an eviction, of either side of a
/// merge, or by a remembered dictionary code) makes a count too low.
#[test]
fn values_that_return_are_counted_in_full() {
    // Per segment 1100 values 4 times each, one after the other, then 40 of
    // them (others in each segment) 10 times more. The last names are the
    // first to be dropped among equals.
    let name = |n: i64| {
        let (s, p) = (n / 4800, n % 4800);
        let i = if p < 4400 {
            p / 4 * 577 % 1100
        } else {
            1060 - 40 * s + p % 40
        };
        format!("v{i:04}")
    };
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let mut truth: BTreeMap<String, i64> = BTreeMap::new();
    for s in 0..4 {
        let events = (s * 4800..(s + 1) * 4800).map(|n| {
            *truth.entry(name(n)).or_default() += 1;
            let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
            ev.service = Some(name(n));
            ev.trace_id = Some(name(n));
            ev
        });
        e.write_batch(&tenant(), events.collect()).unwrap();
        if s < 3 {
            e.flush().unwrap(); // the last ones stay in the memtable
        }
    }
    // `service` is a dictionary column, `trace_id` is not.
    let sql = "SELECT approx_top_k(service, 200), approx_top_k(trace_id, 200) FROM logs";
    let base = run(&e, sql, &sequential());
    assert_eq!(base.stats.top_k_estimated, 2);
    assert_eq!(base.rows[0][0], base.rows[0][1]);
    let got = list(&base.rows[0][0]);
    assert_eq!(got.len(), 200);
    let mut tight = 0;
    for (v, count, error) in &got {
        let t = truth.remove(v.as_str().unwrap()).unwrap();
        assert!(
            count - error <= t && t <= *count,
            "{v:?} {count} {error} {t}"
        );
        assert!(*error <= 4 * 4800 / 513, "{error}");
        tight += usize::from(t == *count && *error > 0);
    }
    assert!(tight > 0, "one missing count would go unnoticed");
    // A value left out occurs at most as often as the last one listed.
    let last = got[199].1;
    assert!(truth.values().all(|t| *t <= last), "{last}");
    let cache = Arc::new(PartialCache::new(64 << 20, None));
    for (name, o) in variants(&cache) {
        assert_eq!(run(&e, sql, &o).rows, base.rows, "{name}");
    }
}

/// Segments flushed by earlier rounds of the test above, already cached.
fn cached_extra(e: &Engine) -> u64 {
    // Each round starts with a cache of its own, filled by its variants
    // before the round's flush: all segments but the newest are cached.
    e.snapshot(&tenant()).sources().len() as u64 - SEGMENTS as u64 - 1
}

#[test]
fn counters_and_lists_are_charged() {
    let d = tempfile::tempdir().unwrap();
    let e = table(d.path());
    let grouped =
        |agg: &str| format!("SELECT attributes['g'], {agg} FROM logs GROUP BY attributes['g']");
    let top = grouped("approx_top_k(attributes['user'], 100)");
    let whole = run(&e, &top, &sequential());
    let counted = run(&e, &grouped("count(attributes['user'])"), &sequential());
    // 7 groups of at least 512 counters, and 7 lists of 100 objects.
    let least = 7 * (512 * 40 + 100 * 500);
    assert!(
        whole.stats.peak_memory_bytes >= counted.stats.peak_memory_bytes + least,
        "{}",
        whole.stats.peak_memory_bytes
    );
    // Lists are charged for the rows that are built: with `LIMIT` that is not
    // every group's (more than 5000 users here, a list of 400 bytes or more
    // each).
    let users = "SELECT attributes['user'], count(*) AS n, approx_top_k(service, 5) FROM logs \
                 GROUP BY attributes['user'] ORDER BY n DESC";
    let all = run(&e, users, &sequential());
    assert!(all.rows.len() > 5000);
    let few = run(&e, &format!("{users} LIMIT 3"), &sequential());
    assert_eq!(few.rows.len(), 3);
    assert!(
        few.stats.peak_memory_bytes + 5000 * 400 < all.stats.peak_memory_bytes,
        "{} {}",
        few.stats.peak_memory_bytes,
        all.stats.peak_memory_bytes
    );
    let (mut failed, mut passed) = (0, 0);
    for par in [1, 4] {
        for limit in (64 << 10..=6 << 20).step_by(128 << 10) {
            let tracker = MemoryTracker::root("query", 0);
            let o = QueryOptions {
                max_memory_bytes: limit,
                memory: Some(Arc::clone(&tracker)),
                ..parallel(par)
            };
            match execute(&e.snapshot(&tenant()), &top, &o) {
                Ok(out) => {
                    passed += 1;
                    assert_eq!(out.rows, whole.rows);
                    assert!(tracker.peak() <= limit as u64);
                }
                Err(err) => {
                    failed += 1;
                    assert_eq!(err.kind(), ErrorKind::ResourceExhausted, "{err}");
                    assert!(err.to_string().contains("MEMORY_LIMIT_EXCEEDED"), "{err}");
                }
            }
            assert_eq!(tracker.used(), 0);
        }
    }
    assert!(failed > 0 && passed > 0, "{failed} {passed}");
}

#[test]
fn syntax_names_caches_and_plans() {
    let d = tempfile::tempdir().unwrap();
    let e = table(d.path());
    for bad in [
        "SELECT approx_top_k(service) FROM logs",
        "SELECT approx_top_k(service, 0) FROM logs",
        "SELECT approx_top_k(service, -1) FROM logs",
        "SELECT approx_top_k(service, 1001) FROM logs",
        "SELECT approx_top_k(service, 1.5) FROM logs",
        "SELECT approx_top_k(service, '5') FROM logs",
        "SELECT approx_top_k(service, attributes['g']) FROM logs",
        "SELECT approx_top_k(*, 5) FROM logs",
        "SELECT approx_top_k(count(*), 5) FROM logs",
        "SELECT approx_top_k(DISTINCT service, 5) FROM logs",
    ] {
        let err = execute(&e.snapshot(&tenant()), bad, &sequential()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "{bad}: {err}");
    }
    let err = execute(
        &e.snapshot(&tenant()),
        "SELECT approx_top_k(service, 1001) FROM logs",
        &sequential(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("from 1 to 1000"), "{err}");
    let out = run(
        &e,
        "select APPROX_TOP_K(service, 2), approx_top_k(service, 1), approx_top_k(attributes['no'], 3) \
         from logs",
        &sequential(),
    );
    assert_eq!(
        out.columns,
        [
            "approx_top_k(service, 2)",
            "approx_top_k(service, 1)",
            "approx_top_k(attributes['no'], 3)"
        ]
    );
    assert_eq!(list(&out.rows[0][0])[..1], list(&out.rows[0][1])[..]);
    assert_eq!(out.rows[0][2], Some(Value::List(Vec::new())), "no values");
    let none = run(
        &e,
        "SELECT approx_top_k(service, 2) FROM logs WHERE service = 'none'",
        &sequential(),
    );
    assert_eq!(none.rows, [[Some(Value::List(Vec::new()))]]);
    // One shape whatever `k` is, as for other literals.
    assert_eq!(
        fingerprint("SELECT approx_top_k(service, 2) FROM logs"),
        fingerprint("select approx_top_k(service, 50) from logs")
    );
    // Neither cache mixes up two sizes. (Two entries can be in one shard.)
    let o = QueryOptions {
        partial_cache: Some(Arc::new(PartialCache::new(64 << 20, None))),
        result_cache: Some(Arc::new(ResultCache::new(64 << 20, None))),
        result_cache_ttl: Some(Duration::from_secs(60)),
        ..sequential()
    };
    for (k, cached) in [(3, false), (4, false), (3, true), (4, true)] {
        let sql = format!("SELECT approx_top_k(attributes['num'], {k}) FROM logs");
        let out = run(&e, &sql, &o);
        assert_eq!(out.stats.result_from_cache, cached);
        assert_eq!(out.stats.partials_from_cache, 0);
        assert_eq!(list(&out.rows[0][0]).len(), k);
    }
    let sql = "SELECT approx_top_k(attributes['user'], 5), approx_top_k(service, 300) FROM logs";
    let text = run(&e, &format!("EXPLAIN {sql}"), &sequential())
        .explain
        .unwrap();
    for part in [
        "approx_top_k exact up to 1024 different values, then Space-Saving",
        "at most 1/513 of the group's values",
        "exact up to 1200 different values",
        "at most 1/601",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("results estimated"), "{text}");
    let text = run(&e, &format!("EXPLAIN ANALYZE {sql}"), &sequential())
        .explain
        .unwrap();
    assert!(text.contains("approx_top_k: 1 results estimated"), "{text}");
}
