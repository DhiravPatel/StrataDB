//! Group tables sized from the estimated group count (ADR-0055): results
//! are identical with presizing on and off, the reservation is bounded by
//! the memory limit, and a query whose limit cannot cover it still runs.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use stratadb_common::TenantId;
use stratadb_query::{execute, QueryOptions, QueryOutput};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;

fn tenant() -> TenantId {
    TenantId::new("presize").unwrap()
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// `users` distinct users; 8 services; 5,000 `bucket`s.
fn event(n: i64, users: u64) -> Event {
    let r = mix(n as u64);
    let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
    ev.service = Some(format!("svc-{}", r % 8));
    let a = &mut ev.attributes;
    a.insert(
        "user".into(),
        Value::String(format!("u{}", (r >> 8) % users)),
    );
    a.insert("bucket".into(), Value::Int(((r >> 24) % 5_000) as i64));
    a.insert("lat".into(), Value::Float((r % 10_000) as f64 / 7.0));
    ev
}

fn engine(dir: &std::path::Path, segs: i64, per: i64, users: u64) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    for s in 0..segs {
        e.write_batch(
            &tenant(),
            (s * per..(s + 1) * per).map(|n| event(n, users)).collect(),
        )
        .unwrap();
        e.flush().unwrap();
    }
    e
}

const HIGH: &str = "SELECT attributes['user'], count(*), avg(attributes['lat']) FROM logs \
                    GROUP BY attributes['user']";
const MEDIUM: &str = "SELECT attributes['bucket'], service, count(*) FROM logs \
                      GROUP BY attributes['bucket'], service";
const LOW: &str = "SELECT service, count(*) FROM logs GROUP BY service";
const GLOBAL: &str = "SELECT count(*) FROM logs";

fn opts(presize: bool, parallelism: usize) -> QueryOptions {
    QueryOptions {
        enable_group_presize: presize,
        parallelism,
        target_ms_per_worker: 0.0,
        ..QueryOptions::default()
    }
}

fn run(e: &Engine, sql: &str, o: &QueryOptions) -> QueryOutput {
    execute(&e.snapshot(&tenant()), sql, o).unwrap_or_else(|err| panic!("{sql}: {err}"))
}

#[test]
fn presized_tables_give_identical_results() {
    let d = tempfile::tempdir().unwrap();
    // 6 segments × 3,000 rows over 10,000 users: ~8,400 groups.
    let e = engine(d.path(), 6, 3_000, 10_000);
    for sql in [HIGH, MEDIUM, LOW, GLOBAL] {
        for par in [1usize, 3] {
            let on = run(&e, sql, &opts(true, par));
            let off = run(&e, sql, &opts(false, par));
            // `{:?}` so float averages compare bit for bit.
            assert_eq!(
                format!("{:?}", on.rows),
                format!("{:?}", off.rows),
                "{sql} par {par}"
            );
            assert_eq!(off.stats.groups_presized, 0, "{sql}");
            let t = on.stats.group_table.as_ref().unwrap();
            match sql {
                HIGH | MEDIUM => {
                    // The final table is sized for the estimate; with
                    // workers, each segment's partial too.
                    let est = on.stats.est_groups.unwrap();
                    assert!(
                        on.stats.groups_presized >= est.min(1 << 22),
                        "{sql}: {:?}",
                        on.stats
                    );
                    assert!(t.groups > 1024, "{sql}");
                    if par > 1 {
                        // Each segment's partial is sized for its share,
                        // and the merge destination is not presized, so
                        // the peak is no higher than growing.
                        assert!(on.stats.groups_presized > est, "{sql}: {:?}", on.stats);
                        assert!(
                            on.stats.peak_memory_bytes <= off.stats.peak_memory_bytes,
                            "{sql}: {} > {}",
                            on.stats.peak_memory_bytes,
                            off.stats.peak_memory_bytes
                        );
                    }
                    if par == 1 {
                        // No partials: only the final table. An estimate
                        // within a few percent leaves at most one doubling
                        // (MEDIUM's is 6% low).
                        assert!(t.resizes <= 1, "{sql}: {t:?} est {est}");
                    }
                }
                // Too few groups to be worth it.
                _ => assert_eq!(on.stats.groups_presized, 0, "{sql}"),
            }
        }
    }
}

#[test]
fn the_reservation_is_bounded_by_the_memory_limit() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path(), 6, 3_000, 10_000);
    let want = run(&e, HIGH, &opts(false, 1));
    // Limits whose eighth cannot hold the estimated groups (3 MiB is about
    // the least this query runs in, presized or not): the table is sized
    // for fewer, and the query still answers.
    for limit in [3usize << 20, 4 << 20, 8 << 20] {
        let o = QueryOptions {
            max_memory_bytes: limit,
            ..opts(true, 1)
        };
        let got = run(&e, HIGH, &o);
        assert_eq!(
            format!("{:?}", got.rows),
            format!("{:?}", want.rows),
            "{limit}"
        );
        let est = got.stats.est_groups.unwrap();
        // ~56 bytes a group (hash index, span, hash, 2 states) at the least.
        assert!(
            got.stats.groups_presized as usize * 56 <= limit / 8,
            "{limit}: {} groups presized",
            got.stats.groups_presized
        );
        if limit == 3 << 20 {
            assert!(got.stats.groups_presized < est, "{limit}: {:?}", got.stats);
        }
    }
}

#[test]
fn estimates_drive_the_size_and_off_switch_restores_growth() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path(), 6, 3_000, 10_000);
    let on = run(&e, HIGH, &opts(true, 1));
    let off = run(&e, HIGH, &opts(false, 1));
    let (a, b) = (
        on.stats.group_table.as_ref().unwrap(),
        off.stats.group_table.as_ref().unwrap(),
    );
    assert_eq!(a.groups, b.groups);
    assert!(b.resizes >= 8, "grown by doubling: {b:?}");
    assert_eq!(a.resizes, 0, "{a:?}");
    // An estimate that rounds to the same power of two as the truth costs
    // no memory: the arrays are reserved to the power of two growing
    // reaches. And the reservation is charged: the same final sizes give
    // exactly the same accounted peak.
    let est = on.stats.est_groups.unwrap();
    assert_eq!(
        est.next_power_of_two(),
        (a.groups as u64).next_power_of_two(),
        "{est} vs {}",
        a.groups
    );
    assert_eq!(on.stats.peak_memory_bytes, off.stats.peak_memory_bytes);
    // Without estimates there is nothing to size from.
    let none = run(
        &e,
        HIGH,
        &QueryOptions {
            enable_estimates: false,
            ..opts(true, 1)
        },
    );
    assert_eq!(none.stats.groups_presized, 0);
    assert_eq!(format!("{:?}", none.rows), format!("{:?}", off.rows));
}

/// Timing for the report (`benchmarks/reports/2026-12-04-group-presize.md`):
/// `cargo test --release -p stratadb-query --test group_presize group_presize_timing -- --ignored --nocapture`.
/// Presizing on and off alternate within each round.
#[test]
#[ignore = "benchmark; run in release"]
fn group_presize_timing() {
    let d = tempfile::tempdir().unwrap();
    // 20 segments × 20,000 rows; 100,000 users (~98,000 groups).
    let e = engine(d.path(), 20, 20_000, 100_000);
    let queries = [
        ("high", HIGH),
        ("high2", "SELECT attributes['user'], service, count(*) FROM logs GROUP BY attributes['user'], service"),
        ("medium", MEDIUM),
        ("low", LOW),
    ];
    for par in [1usize, 4] {
        for (name, sql) in queries {
            let mut t = [Vec::new(), Vec::new()];
            let mut cpu = [Vec::new(), Vec::new()];
            let mut peak = [0u64; 2];
            let mut info = String::new();
            for _ in 0..15 {
                for (k, presize) in [(0usize, true), (1, false)] {
                    let o = QueryOptions {
                        enable_group_presize: presize,
                        parallelism: par,
                        max_memory_bytes: 1 << 30,
                        max_result_rows: 1 << 20,
                        ..QueryOptions::default()
                    };
                    let start = std::time::Instant::now();
                    let out = run(&e, sql, &o);
                    t[k].push(start.elapsed().as_secs_f64() * 1e3);
                    cpu[k].push(out.stats.cpu.as_secs_f64() * 1e3);
                    peak[k] = peak[k].max(out.stats.peak_memory_bytes as u64);
                    if presize {
                        let g = out.stats.group_table.as_ref().unwrap();
                        info = format!(
                            "est={:?} groups={} presized={} resizes={}",
                            out.stats.est_groups, g.groups, out.stats.groups_presized, g.resizes
                        );
                    }
                }
            }
            // Per-pair ratios: each pair ran back to back, under the same load.
            let mut pairs: Vec<f64> = t[1].iter().zip(&t[0]).map(|(off, on)| off / on).collect();
            pairs.sort_by(f64::total_cmp);
            let mut cpairs: Vec<f64> = cpu[1]
                .iter()
                .zip(&cpu[0])
                .map(|(off, on)| off / on)
                .collect();
            cpairs.sort_by(f64::total_cmp);
            for v in &mut cpu {
                v.sort_by(f64::total_cmp);
            }
            for v in &mut t {
                v.sort_by(f64::total_cmp);
            }
            println!(
                "RESULT par={par} q={name} on={:.2} [{:.2}-{:.2}] off={:.2} [{:.2}-{:.2}] pairs={:.2} [{:.2}-{:.2}] cpu_on={:.2} cpu_off={:.2} cpu_pairs={:.2} [{:.2}-{:.2}] peak_on={} peak_off={} {info}",
                t[0][7], t[0][0], t[0][14], t[1][7], t[1][0], t[1][14], pairs[7], pairs[0], pairs[14],
                cpu[0][7], cpu[1][7], cpairs[7], cpairs[0], cpairs[14], peak[0], peak[1]
            );
        }
    }
}
