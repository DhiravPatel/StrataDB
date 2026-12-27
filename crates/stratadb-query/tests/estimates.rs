//! Cardinality estimates (spec STRATA-SYS-12-003/004, IV.45; ADR-0049),
//! against synthetic data with known distributions:
//! - skewed values (`service`: 50/25/12.5/...; `status`: 80/15/5 %);
//! - a column fully determined by another (`region` by `service`);
//! - near-unique values (`user`), uniform ranges (`latency`), severities.
//!
//! Checks: q-errors stay within stated bounds with value distributions,
//! and are worse without them where defaults must guess; group counts;
//! memtable rows use table-wide averages; results never depend on
//! estimates; an index rebuild adds distributions to older segments.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use stratadb_common::TenantId;
use stratadb_query::exec::q_error;
use stratadb_query::{execute, QueryOptions, QueryOutput};
use stratadb_schema::{Event, Severity, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

fn tenant() -> TenantId {
    TenantId::new("est").unwrap()
}

const BASE: i64 = 1_795_170_600_000_000_000;
const SEGMENTS: i64 = 8;
const ROWS: i64 = 2500;

fn open(dir: &std::path::Path, sketches: bool) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.column_sketches = sketches;
    Engine::open(o).unwrap()
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Row `n` (global ordinal): one event per millisecond.
fn event(n: i64) -> Event {
    let r = mix(n as u64);
    let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
    // Geometric: svc-0 50%, svc-1 25%, svc-2 12.5%, ..., svc-7 ~0.8%
    // (bits independent of the other columns').
    let svc = (r >> 32).trailing_zeros().min(7);
    ev.service = Some(format!("svc-{svc}"));
    ev.severity = match r % 20 {
        0 => Severity::Error,
        1..=3 => Severity::Warn,
        _ => Severity::Info,
    };
    let status = match (r >> 8) % 100 {
        0..=79 => 200,
        80..=94 => 404,
        _ => 500,
    };
    ev.attributes.insert("status".into(), Value::Int(status));
    ev.attributes
        .insert("latency".into(), Value::Int(((r >> 16) % 10_000) as i64));
    // Fully determined by the service: a correlated pair.
    ev.attributes
        .insert("region".into(), Value::String(format!("r{}", svc % 4)));
    // Near-unique, plus one heavy value (20%).
    let user = if n % 5 == 0 {
        "guest".to_owned()
    } else {
        format!("u{}", (r >> 24) % 15_000)
    };
    ev.attributes.insert("user".into(), Value::String(user));
    if n % 10 == 0 {
        ev.attributes.insert("opt".into(), Value::Null);
    } else if n % 10 < 4 {
        ev.attributes.insert("opt".into(), Value::Int(1));
    }
    ev
}

fn load(e: &Engine, flushed: i64, memtable: i64) {
    for s in 0..flushed {
        e.write_batch(&tenant(), (s * ROWS..(s + 1) * ROWS).map(event).collect())
            .unwrap();
        e.flush().unwrap();
    }
    let start = flushed * ROWS;
    if memtable > 0 {
        e.write_batch(&tenant(), (start..start + memtable).map(event).collect())
            .unwrap();
    }
}

struct Fx {
    _d: tempfile::TempDir,
    with: Engine,
    _d2: tempfile::TempDir,
    without: Engine,
}

fn fixture() -> &'static Fx {
    static F: std::sync::OnceLock<Fx> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let (d, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let with = open(d.path(), true);
        let without = open(d2.path(), false);
        load(&with, SEGMENTS, 0);
        load(&without, SEGMENTS, 0);
        Fx {
            _d: d,
            with,
            _d2: d2,
            without,
        }
    })
}

fn opts() -> QueryOptions {
    QueryOptions {
        // Count by scanning, so `rows_matched` is the actual filter output.
        enable_metadata_aggregates: false,
        ..QueryOptions::default()
    }
}

fn run(e: &Engine, sql: &str) -> QueryOutput {
    execute(&e.snapshot(&tenant()), sql, &opts()).unwrap()
}

fn filter_q(e: &Engine, cond: &str) -> f64 {
    let out = run(e, &format!("SELECT count(*) FROM logs WHERE {cond}"));
    let est = out.stats.est_rows_matched.expect("estimated");
    q_error(est, out.stats.rows_matched)
}

#[test]
fn filter_estimates_are_accurate_with_distributions() {
    let f = fixture();
    let t = |ms: i64| {
        format!(
            "TIMESTAMP '{}'",
            stratadb_common::time::format_rfc3339(BASE + ms * 1_000_000)
        )
    };
    // (condition, bound with distributions)
    let cases: Vec<(String, f64)> = vec![
        ("service = 'svc-0'".into(), 1.1),
        ("service = 'svc-6'".into(), 1.6),
        ("service = 'nope'".into(), 1.0),
        ("service IN ('svc-0', 'svc-1')".into(), 1.1),
        ("service <> 'svc-0'".into(), 1.1),
        ("attributes['status'] = 500".into(), 1.15),
        ("attributes['status'] = 404".into(), 1.15),
        ("attributes['latency'] < 2500".into(), 1.15),
        ("attributes['latency'] >= 9000".into(), 1.25),
        ("attributes['user'] = 'u123'".into(), 4.0),
        // A heavy value of a high-NDV field: its counted occurrences, not
        // the share of distinct values a segment holds.
        ("attributes['user'] = 'guest'".into(), 1.1),
        ("severity = 'ERROR'".into(), 1.0),
        ("severity_number >= 13".into(), 1.0),
        ("attributes['opt'] IS NULL".into(), 1.0),
        ("attributes['opt'] IS MISSING".into(), 1.0),
        // Null and missing values are unknown under NOT IN: none match.
        ("attributes['opt'] NOT IN (1)".into(), 1.0),
        ("attributes['status'] NOT IN (200)".into(), 1.15),
        (format!("event_time >= {}", t(15_000)), 1.05),
        (
            format!("event_time < {} AND attributes['status'] = 200", t(5000)),
            1.4,
        ),
        // Fully correlated: independence would square the selectivity.
        (
            "service = 'svc-0' AND attributes['region'] = 'r0'".into(),
            1.6,
        ),
        (
            "attributes['status'] = 500 OR severity = 'ERROR'".into(),
            1.3,
        ),
        ("NOT (attributes['status'] = 200)".into(), 1.15),
    ];
    let mut failures = Vec::new();
    for (cond, bound) in &cases {
        let q = filter_q(&f.with, cond);
        if q > *bound {
            failures.push(format!("{cond}: q-error {q:.3} > {bound}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn distributions_beat_defaults_where_defaults_guess() {
    let f = fixture();
    for cond in [
        "attributes['status'] = 500",
        "service = 'svc-0'",
        "attributes['latency'] >= 9000",
        "attributes['user'] = 'u123'",
    ] {
        let (with, without) = (filter_q(&f.with, cond), filter_q(&f.without, cond));
        assert!(
            with < without && without >= 2.0,
            "{cond}: with {with:.2}, without {without:.2}"
        );
    }
}

#[test]
fn coverage_reports_where_estimates_came_from() {
    let f = fixture();
    let out = run(&f.with, "SELECT count(*) FROM logs WHERE service = 'svc-1'");
    assert_eq!(out.stats.est_coverage, 1.0);
    let out = run(
        &f.without,
        "SELECT count(*) FROM logs WHERE service = 'svc-1'",
    );
    assert_eq!(out.stats.est_coverage, 0.0);
    // Severity and time come from the footer: covered either way.
    let out = run(
        &f.without,
        "SELECT count(*) FROM logs WHERE severity = 'WARN'",
    );
    assert_eq!(out.stats.est_coverage, 1.0);
    // No filter: exact.
    let out = run(&f.with, "SELECT count(*) FROM logs");
    assert_eq!(out.stats.est_rows_matched, Some((SEGMENTS * ROWS) as u64));
    assert_eq!(out.stats.est_coverage, 1.0);
}

#[test]
fn group_estimates() {
    let f = fixture();
    let cases = [
        ("SELECT count(*) FROM logs", 1.0),
        ("SELECT service, count(*) FROM logs GROUP BY service", 1.15),
        ("SELECT attributes['user'], count(*) FROM logs GROUP BY attributes['user']", 1.2),
        ("SELECT attributes['status'], count(*) FROM logs GROUP BY attributes['status']", 1.0),
        // Correlated keys: the backoff keeps this near the true 8 groups.
        (
            "SELECT service, attributes['region'], count(*) FROM logs GROUP BY service, attributes['region']",
            2.0,
        ),
        ("SELECT severity, count(*) FROM logs GROUP BY severity", 1.0),
        (
            "SELECT time_bucket(INTERVAL '1 second', event_time), count(*) FROM logs GROUP BY time_bucket(INTERVAL '1 second', event_time)",
            1.05,
        ),
        // Filtered: the thinning formula.
        (
            "SELECT attributes['user'], count(*) FROM logs WHERE attributes['status'] = 404 GROUP BY attributes['user']",
            1.3,
        ),
    ];
    let mut failures = Vec::new();
    for (sql, bound) in cases {
        let out = run(&f.with, sql);
        let (_, q) = out.stats.estimate_q_errors();
        match q {
            Some(q) if q <= bound => {}
            other => failures.push(format!(
                "{sql}: q-error {other:?} (est {:?}, actual {:?})",
                out.stats.est_groups,
                out.stats.group_table.as_ref().map(|h| h.groups)
            )),
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    // Keys that cannot be estimated give no estimate rather than a guess.
    let out = run(&f.with, "SELECT body, count(*) FROM logs GROUP BY body");
    assert_eq!(out.stats.est_groups, None);
    let out = run(
        &f.without,
        "SELECT service, count(*) FROM logs GROUP BY service",
    );
    assert_eq!(out.stats.est_groups, None);
}

#[test]
fn memtable_rows_use_table_wide_averages() {
    let d = tempfile::tempdir().unwrap();
    let e = open(d.path(), true);
    load(&e, 4, 2 * ROWS);
    let out = run(
        &e,
        "SELECT count(*) FROM logs WHERE attributes['status'] = 500",
    );
    assert!(out.stats.memory_rows_scanned > 0);
    let cov = out.stats.est_coverage;
    assert!((cov - 4.0 / 6.0).abs() < 1e-9, "coverage {cov}");
    let q = q_error(out.stats.est_rows_matched.unwrap(), out.stats.rows_matched);
    assert!(q <= 1.15, "q-error {q}");
}

#[test]
fn results_never_depend_on_estimates() {
    let f = fixture();
    let off = QueryOptions {
        enable_estimates: false,
        ..opts()
    };
    let no_priors = QueryOptions {
        enable_filter_priors: false,
        ..opts()
    };
    for sql in [
        "SELECT event_time, service, attributes['latency'] FROM logs WHERE attributes['status'] = 500 AND attributes['latency'] < 3000 AND service <> 'svc-0' ORDER BY event_time LIMIT 200",
        "SELECT service, count(*), sum(attributes['latency']) FROM logs WHERE attributes['user'] = 'u7' OR attributes['status'] = 404 GROUP BY service ORDER BY service",
        "SELECT count(*) FROM logs WHERE NOT (attributes['opt'] IS NULL) AND attributes['region'] IN ('r1', 'r2')",
    ] {
        let snap = f.with.snapshot(&tenant());
        let a = execute(&snap, sql, &opts()).unwrap();
        let b = execute(&snap, sql, &off).unwrap();
        let c = execute(&snap, sql, &no_priors).unwrap();
        assert_eq!(a.rows, b.rows, "{sql}");
        assert_eq!(a.rows, c.rows, "{sql}");
        assert!(a.stats.est_rows_matched.is_some());
        assert_eq!(b.stats.est_rows_matched, None);
        assert_eq!(b.stats.est_groups, None);
    }
}

#[test]
fn limits_and_caches_do_not_report_misleading_q_errors() {
    let f = fixture();
    let out = run(
        &f.with,
        "SELECT body FROM logs WHERE service = 'svc-0' LIMIT 5",
    );
    assert!(out.stats.early_stop);
    assert!(out.stats.est_rows_matched.is_some());
    assert_eq!(out.stats.estimate_q_errors(), (None, None));
}

#[test]
fn explain_shows_estimates_and_actuals() {
    let f = fixture();
    let sql =
        "SELECT service, count(*) FROM logs WHERE attributes['status'] = 500 GROUP BY service";
    let plan = run(&f.with, &format!("EXPLAIN {sql}")).explain.unwrap();
    assert!(plan.contains("Estimate: rows matched "), "{plan}");
    assert!(plan.contains(", groups "), "{plan}");
    assert!(
        plan.contains("100% of rows from their own statistics"),
        "{plan}"
    );
    let analyzed = run(&f.with, &format!("EXPLAIN ANALYZE {sql}"))
        .explain
        .unwrap();
    assert!(
        analyzed.contains("Estimate vs actual: rows matched "),
        "{analyzed}"
    );
    assert!(analyzed.contains("q-error"), "{analyzed}");
}

#[test]
fn an_index_rebuild_adds_distributions_to_older_segments() {
    let d = tempfile::tempdir().unwrap();
    {
        let old = open(d.path(), false);
        load(&old, 2, 0);
    }
    let e = open(d.path(), true);
    let cond = "attributes['status'] = 500";
    let before = filter_q(&e, cond);
    assert!(e
        .indexes(false)
        .unwrap()
        .iter()
        .all(|s| s.sketch_fields == 0));
    assert!(e
        .indexes(true)
        .unwrap()
        .iter()
        .all(|s| s.check.as_ref().is_some_and(|c| !c.current)));
    let report = e.rebuild_indexes(false).unwrap();
    assert_eq!(report.segments_rebuilt, 2, "{report:?}");
    let idx = e.indexes(true).unwrap();
    assert!(idx.iter().all(|s| s.sketch_fields > 0
        && s.sketch_bytes > 0
        && s.check
            .as_ref()
            .is_some_and(|c| c.current && c.false_negatives.is_empty())));
    let after = filter_q(&e, cond);
    assert!(
        after < before && after <= 1.15,
        "before {before}, after {after}"
    );
}

/// Estimate quality and costs, with and without distributions. Run with
/// `cargo test --release -p stratadb-query --test estimates estimates_ab
/// -- --ignored --nocapture`.
#[test]
#[ignore = "measurement; run explicitly"]
fn estimates_ab() {
    use std::time::Instant;
    // Flush cost: the same rows, interleaved, 5 rounds.
    let rows: Vec<Vec<Event>> = (0..8)
        .map(|s| (s * 20_000..(s + 1) * 20_000).map(event).collect())
        .collect();
    let mut flush = [Vec::new(), Vec::new()];
    for round in 0..5 {
        for (i, sk) in [(0, false), (1, true)] {
            let sk = if round % 2 == 0 { sk } else { !sk };
            let i = if round % 2 == 0 { i } else { 1 - i };
            let d = tempfile::tempdir().unwrap();
            let e = open(d.path(), sk);
            let mut total = std::time::Duration::ZERO;
            for b in &rows {
                e.write_batch(&tenant(), b.clone()).unwrap();
                let t = Instant::now();
                e.flush().unwrap();
                total += t.elapsed();
            }
            flush[i].push(total.as_secs_f64() * 1000.0);
        }
    }
    let med = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let (f0, f1) = (med(&mut flush[0]), med(&mut flush[1]));
    println!(
        "flush 8 x 20000 rows: without {f0:.1} ms, with {f1:.1} ms ({:+.1}%)",
        (f1 / f0 - 1.0) * 100.0
    );
    let d = tempfile::tempdir().unwrap();
    let e = open(d.path(), true);
    for b in &rows {
        e.write_batch(&tenant(), b.clone()).unwrap();
        e.flush().unwrap();
    }
    let idx = e.indexes(false).unwrap();
    let sk: usize = idx.iter().map(|s| s.sketch_bytes).sum();
    println!("sketch bytes (decoded) per segment: {}", sk / idx.len());
    // Estimation time against the number of segments (cold: first query
    // decodes the distributions; warm: decoded).
    for n in [100i64, 1000] {
        let d = tempfile::tempdir().unwrap();
        let e = open(d.path(), true);
        for s in 0..n {
            e.write_batch(&tenant(), (s * 50..(s + 1) * 50).map(event).collect())
                .unwrap();
            e.flush().unwrap();
        }
        let sql = "SELECT service, count(*) FROM logs WHERE service = 'svc-1' AND attributes['status'] = 500 GROUP BY service";
        let us = |o: QueryOutput| o.stats.estimate_time.as_secs_f64() * 1e6;
        let cold = us(run(&e, sql));
        let mut warm: Vec<f64> = (0..9).map(|_| us(run(&e, sql))).collect();
        let w = med(&mut warm);
        println!(
            "{n} segments: estimate cold {cold:.0} us, warm {w:.0} us ({:.2} us per segment)",
            w / n as f64
        );
    }
    let f = fixture();
    let conds = [
        "service = 'svc-0'",
        "service = 'svc-6'",
        "attributes['status'] = 500",
        "attributes['latency'] < 2500",
        "attributes['user'] = 'u123'",
        "service = 'svc-0' AND attributes['region'] = 'r0'",
        "attributes['status'] = 500 OR severity = 'ERROR'",
    ];
    for c in conds {
        let (w, wo) = (filter_q(&f.with, c), filter_q(&f.without, c));
        let us = run(&f.with, &format!("SELECT count(*) FROM logs WHERE {c}"))
            .stats
            .estimate_time
            .as_secs_f64()
            * 1e6;
        println!("{c:55} q-error with {w:6.3} without {wo:8.3}  estimate {us:.0} us");
    }
}

/// With metadata aggregates on (the default), a segment or memtable window
/// that metadata answers is not scanned, but its rows are in the count: the
/// estimates know both.
#[test]
fn estimates_cover_what_metadata_answers() {
    let d = tempfile::tempdir().unwrap();
    let e = open(d.path(), true);
    load(&e, 4, 600);
    let snap = e.snapshot(&tenant());
    let at = |n: i64| {
        let t = stratadb_common::time::format_rfc3339(BASE + n * 1_000_000);
        format!("TIMESTAMP '{t}'")
    };
    let o = QueryOptions::default();
    let run = |sql: &str| {
        let p = stratadb_query::parse(sql, &o).unwrap().plan().unwrap();
        let est = p.estimate(&snap).unwrap();
        let out = stratadb_query::execute_prepared(&snap, &p, &o).unwrap();
        (est, out)
    };
    // (condition, rows left to scan)
    let cases = [
        (String::new(), 0),
        (format!("WHERE event_time >= {}", at(0)), 0),
        // Whole segments, and all of the memtable or none of it.
        (format!("WHERE event_time >= {}", at(2 * ROWS)), 0),
        (format!("WHERE event_time < {}", at(4 * ROWS)), 0),
        // One segment is cut in half.
        (
            format!("WHERE event_time < {}", at(ROWS + ROWS / 2)),
            ROWS as u64,
        ),
        // Severities are counted per segment, not per memtable window.
        ("WHERE severity = 'WARN'".into(), 600),
        // Nothing is left after pruning.
        (format!("WHERE event_time < {}", at(-5)), 0),
        (
            format!("WHERE event_time > {} AND severity = 'WARN'", at(1 << 30)),
            0,
        ),
    ];
    for (cond, scan) in cases {
        let sql = format!("SELECT count(*) FROM logs {cond}");
        let (est, out) = run(&sql);
        let s = &out.stats;
        let scanned = execute(&snap, &sql, &opts()).unwrap();
        assert_eq!(out.rows, scanned.rows, "{cond}");
        assert_eq!(s.rows_matched, scanned.stats.rows_matched, "{cond}");
        // The plan-time estimate is the rows that are scanned, exactly.
        assert_eq!(
            (est.rows + est.memory_rows, s.rows_scanned),
            (scan, scan),
            "{cond}"
        );
        assert_eq!(s.scan_q_error(scan), Some(1.0), "{cond}");
        assert_eq!(est.est_cpu_ms > 0.0, scan > 0, "{cond}");
        let (q, groups) = s.estimate_q_errors();
        let most = if scan > 0 { 1.25 } else { 1.0 };
        assert!(q.unwrap() <= most, "{cond}: q-error {q:?}, {s:?}");
        assert_eq!(groups, Some(1.0), "{cond}");
        let known = if scan > 0 { 0.9 } else { 1.0 };
        assert!(s.est_coverage >= known, "{cond}: {}", s.est_coverage);
        let plan = run(&format!("EXPLAIN SELECT count(*) FROM logs {cond}")).1;
        let line = format!(
            "Estimate: rows matched {}, groups 1",
            s.est_rows_matched.unwrap()
        );
        assert!(plan.explain.unwrap().contains(&line), "{cond}: {line}");
        // Never run: there is nothing to compare with.
        assert_eq!(plan.stats.estimate_q_errors(), (None, None), "{cond}");
        assert_eq!(plan.stats.scan_q_error(scan), None, "{cond}");
    }
    // Grouped and row queries of which every source is pruned.
    for q in [
        "SELECT service, count(*) FROM logs WHERE event_time < TIMESTAMP '1970-01-02T00:00:00Z' GROUP BY service",
        "SELECT body, max(event_time) FROM logs WHERE event_time < TIMESTAMP '1970-01-02T00:00:00Z' GROUP BY body",
        "SELECT body FROM logs WHERE event_time < TIMESTAMP '1970-01-02T00:00:00Z'",
    ] {
        let (est, out) = run(q);
        assert_eq!((est.rows, est.memory_rows, est.est_cpu_ms), (0, 0, 0.0), "{q}");
        assert_eq!(est.segments_pruned, 4, "{q}");
        let s = &out.stats;
        assert_eq!(s.scan_q_error(0), Some(1.0), "{q}");
        assert_eq!(s.est_rows_matched, Some(0), "{q}");
        let grouped = q.contains("GROUP BY");
        assert_eq!(s.est_groups, grouped.then_some(0), "{q}");
        assert_eq!(s.estimate_q_errors(), (Some(1.0), grouped.then_some(1.0)), "{q}");
    }
}
