//! Caches are the first victims under memory pressure (ADR-0058,
//! STRATA-SYS-05-008, 02-029), with a real engine and its decoded column
//! cache charged to the server's cache region:
//! - a query reservation that does not fit beside the full cache succeeds
//!   because the cache shrinks, never below its minimum;
//! - only beyond that does a query fail with `MEMORY_LIMIT_EXCEEDED`;
//! - query results are unchanged, and the cache refills once memory is
//!   free and pressure is gone;
//! - cgroup pressure shrinks the caches to the minimum before any request.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::Arc;
use std::time::Duration;

use stratadb_common::cachepool::Reclaimable;
use stratadb_common::cgroup::MemoryUse;
use stratadb_common::TenantId;
use stratadb_query::{execute, QueryOptions, QueryOutput};
use stratadb_schema::{Event, Value};
use stratadb_server::memory::{MemoryPlan, ServerMemory, RELAX_AFTER_TICKS};
use stratadb_server::Quotas;
use stratadb_storage::{Durability, Engine, EngineOptions};

const MIB: u64 = 1 << 20;

fn tenant() -> TenantId {
    TenantId::new("elastic").unwrap()
}

/// A 64 MiB budget: cache 24 MiB (minimum 6 MiB), query pool 19 MiB plus
/// the 18 MiB the caches can give back.
fn plan() -> MemoryPlan {
    MemoryPlan {
        budget: 64 * MIB,
        source: "test",
        control: MIB,
        ingest: 16 * MIB,
        cache: 24 * MIB,
        background: 4 * MIB,
        query: 19 * MIB,
        cache_min: 6 * MIB,
        query_elastic: 37 * MIB,
        per_query: 37 * MIB,
        wait: Duration::ZERO,
        untracked_warn_ratio: 0.1,
        pressure_watermark: 0.9,
    }
}

fn setup(dir: &std::path::Path) -> (Arc<ServerMemory>, Engine, Arc<dyn Reclaimable>) {
    let mem = ServerMemory::new(plan(), Quotas::default());
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.memory = Some(Arc::clone(&mem.ingest));
    o.cache_memory = Some(Arc::clone(&mem.cache));
    o.background_memory = Some(Arc::clone(&mem.background));
    o.column_cache_bytes = 24 * MIB as usize;
    let e = Engine::open(o).unwrap();
    for s in 0..120i64 {
        let evs: Vec<Event> = (0..1500i64)
            .map(|i| {
                let n = s * 1500 + i;
                let mut ev = Event::new(tenant(), 1_795_170_600_000_000_000 + n * 1_000_000, 1);
                ev.service = Some(["api", "db", "web"][(i % 3) as usize].to_owned());
                ev.body = Some(Value::String(format!(
                    "request {n} handled by worker {} after a fairly long wait{}",
                    n % 97,
                    if n % 50 == 0 { " TIMEOUT" } else { "" }
                )));
                ev
            })
            .collect();
        e.write_batch(&tenant(), evs).unwrap();
        e.flush().unwrap();
    }
    let cache = e.column_cache_reclaimable().unwrap();
    mem.register_cache("column", &cache);
    (mem, e, cache)
}

fn run(e: &Engine, mem: &ServerMemory, q: &str) -> QueryOutput {
    let opts = QueryOptions {
        memory: Some(mem.query_parent(&tenant(), "q")),
        parallelism: 1,
        ..QueryOptions::default()
    };
    execute(&e.snapshot(&tenant()), q, &opts).unwrap_or_else(|err| panic!("{q}: {err}"))
}

const SCAN: &str = "SELECT count(*) FROM logs WHERE body LIKE '%TIMEOUT%'";

#[test]
fn caches_give_way_before_queries_fail() {
    let dir = tempfile::tempdir().unwrap();
    let (mem, e, cache) = setup(dir.path());
    let expected = run(&e, &mem, SCAN).rows;
    run(&e, &mem, SCAN);
    let held = cache.held_bytes();
    assert!(held > 12 * MIB, "the scan filled the cache: {held}");
    // The region also holds the segments' index filters, which are not
    // evictable.
    let filters = mem.cache.used() - held;
    assert!(filters < 2 * MIB, "{filters}");
    assert_eq!(mem.query.used(), 0);

    // Memtables and a compaction fill their regions: what is left of the
    // budget is the query pool plus what the cache holds above its share.
    mem.ingest.try_reserve(16 * MIB).unwrap();
    mem.background.try_reserve(4 * MIB).unwrap();

    // A query needing 36 MiB does not fit beside the full cache: the cache
    // shrinks by the shortfall, and no further.
    let shortfall = mem.root.used() + 36 * MIB - 64 * MIB;
    let q = mem.query_parent(&tenant(), "big");
    q.try_reserve(36 * MIB).unwrap();
    let after = cache.held_bytes();
    let freed = held - after;
    assert!(
        freed >= shortfall && freed < shortfall + MIB,
        "freed about the shortfall: {freed} vs {shortfall}"
    );
    assert!(after >= 6 * MIB, "not below the minimum: {after}");
    assert!(mem.root.used() <= 64 * MIB);
    let (stats, list) = mem.cache_pool();
    assert_eq!((stats.reclaims, stats.reclaimed_bytes), (1, freed));
    assert_eq!(list[0].name, "column");
    assert!(list[0].budget_bytes < list[0].capacity_bytes);

    // Queries still answer the same while the cache is small, and it
    // stays within its lowered budget.
    assert_eq!(run(&e, &mem, SCAN).rows, expected);
    assert!(cache.held_bytes() <= cache.budget_bytes());

    // The query pool's own limit (19 + 18 = 37 MiB) is not the caches' to
    // fix: a reservation past it fails without evicting anything.
    // (The scan above needed memory too, and took it from the cache.)
    let (at, reclaims) = (cache.held_bytes(), mem.cache_pool().0.reclaims);
    let err = q.try_reserve(2 * MIB).unwrap_err().to_string();
    assert!(
        err.contains("MEMORY_LIMIT_EXCEEDED: process/query"),
        "{err}"
    );
    assert_eq!(cache.held_bytes(), at);
    assert_eq!(mem.cache_pool().0.reclaims, reclaims);

    // With the control region in use too, the budget cannot hold the full
    // query pool even with the caches at their minimum: the caches shrink
    // to it, and only then does the query fail.
    q.release(36 * MIB);
    mem.control.try_reserve(MIB).unwrap();
    let err = q.try_reserve(37 * MIB).unwrap_err().to_string();
    assert!(
        err.contains("MEMORY_LIMIT_EXCEEDED: process would exceed"),
        "{err}"
    );
    let at_min = cache.held_bytes();
    assert!((5 * MIB..=6 * MIB).contains(&at_min), "{at_min}");
    assert!(mem.root.used() <= 64 * MIB);
    mem.control.release(MIB);
    mem.ingest.release(16 * MIB);
    mem.background.release(4 * MIB);

    // Memory is freed and pressure is calm: budgets grow back step by
    // step, and the cache refills.
    for _ in 0..RELAX_AFTER_TICKS + 8 {
        assert!(!mem.pressure_tick(MemoryUse::default(), None));
    }
    assert_eq!(cache.budget_bytes(), cache.capacity_bytes());
    run(&e, &mem, SCAN);
    assert!(cache.held_bytes() > 12 * MIB, "{}", cache.held_bytes());
    assert_eq!(run(&e, &mem, SCAN).rows, expected);
    assert_eq!(mem.query.used(), 0);
    drop((e, cache));
    assert_eq!(
        mem.cache.used(),
        0,
        "every cached byte and filter was released"
    );
    assert_eq!(
        mem.cache_pool().0.caches,
        0,
        "the pool holds weak references"
    );
}

#[test]
fn cgroup_pressure_shrinks_caches_to_the_minimum() {
    let dir = tempfile::tempdir().unwrap();
    let (mem, e, cache) = setup(dir.path());
    run(&e, &mem, SCAN);
    assert!(cache.held_bytes() > 12 * MIB);
    let limit = Some(1 << 30);

    // Lots of clean page cache is not pressure.
    let files = MemoryUse {
        current: Some(1000 << 20),
        inactive_file: Some(400 << 20),
        psi_some_avg10: Some(0.5),
    };
    assert!(!mem.pressure_tick(files, limit));
    assert!(cache.held_bytes() > 12 * MIB);
    // Below the watermark: nothing happens.
    let calm = MemoryUse {
        current: Some(800 << 20),
        inactive_file: None,
        psi_some_avg10: Some(0.5),
    };
    assert!(!mem.pressure_tick(calm, limit));
    assert!(cache.held_bytes() > 12 * MIB);

    // At 90% of memory.high: shrink to the minimum and stay there.
    let near = MemoryUse {
        current: Some(970 << 20),
        inactive_file: Some(10 << 20),
        psi_some_avg10: Some(0.5),
    };
    assert!(mem.pressure_tick(near, limit));
    assert!(cache.held_bytes() <= 6 * MIB, "{}", cache.held_bytes());
    assert!(mem.pressure().under_pressure);
    run(&e, &mem, SCAN);
    assert!(cache.held_bytes() <= 6 * MIB, "held while under pressure");
    let mut text = String::new();
    mem.render(&mut text);
    assert!(text.contains("strata_memory_pressure 1\n"), "{text}");
    assert!(text.contains("strata_cache_pool_shrinks_total{reason=\"pressure\"} 1\n"));
    assert!(text.contains("strata_cgroup_memory_current_bytes 1017118720\n"));
    assert!(text.contains("strata_cgroup_memory_working_set_bytes 1006632960\n"));

    // Stalls alone (PSI) count as pressure too.
    let stalls = MemoryUse {
        current: None,
        inactive_file: None,
        psi_some_avg10: Some(25.0),
    };
    assert!(mem.pressure_tick(stalls, None));

    // Calm again: no regrowth for the first ticks, then step by step.
    assert!(!mem.pressure_tick(calm, limit));
    assert!(cache.budget_bytes() <= 6 * MIB);
    for _ in 0..RELAX_AFTER_TICKS + 8 {
        mem.pressure_tick(calm, limit);
    }
    assert_eq!(cache.budget_bytes(), cache.capacity_bytes());
    let mut text = String::new();
    mem.render(&mut text);
    assert!(text.contains("strata_memory_pressure 0\n"));
    assert!(text.contains("strata_cache_pool_bytes{kind=\"min\"} 6291456\n"));
}

/// Costs for the report (ADR-0058). Run with `cargo test --release -p
/// stratadb-server --test elastic_cache elastic_cache_costs -- --ignored
/// --nocapture`.
#[test]
#[ignore = "timing measurement"]
fn elastic_cache_costs() {
    use std::time::Instant;
    use stratadb_common::memory::MemoryTracker;

    fn median(mut v: Vec<f64>) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }

    // 1. The reservation hot path: a tree with the reclaimer (and its
    //    exempt cache region) against a plain tree, alternating.
    let plain = MemoryTracker::root("process", 1 << 40);
    let plain_q = plain.child("query", 0).child("t", 0).child("q", 0);
    let mem = ServerMemory::new(plan(), Quotas::default());
    let q = mem.query_parent(&tenant(), "hot");
    let n = 2_000_000u32;
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for _ in 0..9 {
        for (t, out) in [(&plain_q, &mut a), (&q, &mut b)] {
            let s = Instant::now();
            for _ in 0..n {
                t.try_reserve(4096).unwrap();
                t.release(4096);
            }
            out.push(s.elapsed().as_nanos() as f64 / f64::from(n));
        }
    }
    let ratios: Vec<f64> = a.iter().zip(&b).map(|(x, y)| y / x).collect();
    println!(
        "reserve+release, 4 levels: plain {:.1} ns, with reclaimer {:.1} ns, ratio {:.3}",
        median(a.clone()),
        median(b.clone()),
        median(ratios)
    );

    // 2. A demand reclaim and query time with a full cache vs at minimum.
    let dir = tempfile::tempdir().unwrap();
    let (mem, e, cache) = setup(dir.path());
    let (mut full, mut small, mut reclaim_ms, mut freed) = (vec![], vec![], vec![], vec![]);
    for _ in 0..7 {
        while mem.pressure_tick(MemoryUse::default(), None) {}
        for _ in 0..RELAX_AFTER_TICKS + 8 {
            mem.pressure_tick(MemoryUse::default(), None);
        }
        run(&e, &mem, SCAN);
        let s = Instant::now();
        run(&e, &mem, SCAN);
        full.push(s.elapsed().as_secs_f64() * 1e3);
        let held = cache.held_bytes();
        mem.ingest.try_reserve(16 * MIB).unwrap();
        mem.background.try_reserve(4 * MIB).unwrap();
        let big = mem.query_parent(&tenant(), "big");
        let s = Instant::now();
        big.try_reserve(34 * MIB).unwrap();
        reclaim_ms.push(s.elapsed().as_secs_f64() * 1e3);
        freed.push((held - cache.held_bytes()) as f64 / MIB as f64);
        let s = Instant::now();
        run(&e, &mem, SCAN);
        small.push(s.elapsed().as_secs_f64() * 1e3);
        big.release(34 * MIB);
        mem.ingest.release(16 * MIB);
        mem.background.release(4 * MIB);
    }
    println!(
        "demand reclaim of {:.1} MiB: {:.2} ms (median of 7)",
        median(freed),
        median(reclaim_ms)
    );
    println!(
        "scan with the column cache full: {:.1} ms; with it at its minimum: {:.1} ms",
        median(full),
        median(small)
    );
}
