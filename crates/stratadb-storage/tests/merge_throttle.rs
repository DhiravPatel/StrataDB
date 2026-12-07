//! Background rewrite throttling (spec STRATA-SYS-04-022, ADR-0059):
//! compaction output is written at the configured rate; a flush that waits
//! for the manifest lock, closing the engine, or a live rate change ends
//! the pacing at once; flushes are never throttled and measure the device.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::Arc;
use std::time::{Duration, Instant};

use stratadb_common::TenantId;
use stratadb_schema::{Event, Value};
use stratadb_storage::throttle::{BURST, DEFAULT_RATE};
use stratadb_storage::{Durability, Engine, EngineOptions};

const MIB: u64 = 1 << 20;

fn tenant() -> TenantId {
    TenantId::new("throttle").unwrap()
}

/// About 1 MiB of incompressible events.
fn batch(seg: i64) -> Vec<Event> {
    (0..1000i64)
        .map(|i| {
            let n = seg * 1000 + i;
            let mut ev = Event::new(tenant(), 1_795_170_600_000_000_000 + n * 1_000_000, 1);
            let mut x = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let body: String = (0..1000)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    char::from(b'!' + (x % 90) as u8)
                })
                .collect();
            ev.body = Some(Value::String(body));
            ev
        })
        .collect()
}

fn options(dir: &std::path::Path, rate: Option<u64>, background: bool) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = background;
    o.wal.durability = Durability::Async;
    o.merge_max_write_bytes_per_sec = rate;
    o
}

/// `segs` flushed segments of about 1 MiB each.
fn fill(e: &Engine, segs: i64) {
    for s in 0..segs {
        e.write_batch(&tenant(), batch(s)).unwrap();
        e.flush().unwrap();
    }
}

fn rows(e: &Engine) -> u64 {
    e.stats().segment_rows + e.stats().active_rows as u64
}

/// Wait until a throttled write is waiting for tokens.
fn wait_for_throttle(e: &Engine) {
    let t0 = Instant::now();
    while e.stats().merge_throttle.waits == 0 {
        assert!(t0.elapsed() < Duration::from_secs(60), "no throttled write");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn compaction_is_paced_at_the_configured_rate() {
    let dir = tempfile::tempdir().unwrap();
    let rate = 4 * MIB;
    let e = Engine::open(options(dir.path(), Some(rate), false)).unwrap();
    fill(&e, 8);
    let before = e.stats().merge_throttle;
    assert_eq!(before.bytes, 0, "flushes are not throttled");
    let t0 = Instant::now();
    let r = e.compact().unwrap();
    let took = t0.elapsed().as_secs_f64();
    assert_eq!((r.groups, r.inputs, r.outputs), (1, 8, 1));
    // Beyond the 4 MiB burst, the output was paced at 4 MiB/s.
    let floor = (r.bytes_out.saturating_sub(BURST)) as f64 / rate as f64;
    assert!(r.bytes_out > 7 * MIB, "{}", r.bytes_out);
    assert!(took >= floor * 0.95, "{took} s < {floor} s");
    let s = e.stats().merge_throttle;
    assert_eq!(
        s.bytes, r.bytes_out,
        "every output byte went through the bucket"
    );
    assert!(s.waits > 0 && s.wait_seconds >= floor * 0.9, "{s:?}");
    assert_eq!((s.bypassed_for_foreground, s.bypassed_for_close), (0, 0));
    assert_eq!(rows(&e), 8000);
}

#[test]
fn a_waiting_flush_ends_the_pacing() {
    let dir = tempfile::tempdir().unwrap();
    // 64 KiB/s: the output beyond the burst alone would take about 64 s;
    // an unpaced compaction takes seconds (slow debug builds under load
    // take up to about 12 s).
    let e = Arc::new(Engine::open(options(dir.path(), Some(64 << 10), false)).unwrap());
    fill(&e, 8);
    let c = Arc::clone(&e);
    let t0 = Instant::now();
    let compaction = std::thread::spawn(move || c.compact().unwrap());
    wait_for_throttle(&e);
    // A flush needs the manifest lock the rewrite holds.
    e.write_batch(&tenant(), batch(100)).unwrap();
    e.flush().unwrap();
    let r = compaction.join().unwrap();
    let took = t0.elapsed().as_secs_f64();
    assert_eq!(r.outputs, 1);
    assert!(took < 45.0, "the flush ended the pacing: {took} s");
    let s = e.stats().merge_throttle;
    assert_eq!(s.bypassed_for_foreground, 1, "{s:?}");
    assert!(s.bytes < r.bytes_out, "the rest was not paced");
    assert_eq!(rows(&e), 9000);
}

/// Metrics never wait for a paced rewrite: `stats()` reads cached manifest
/// fields when the lock is busy.
#[test]
fn stats_do_not_wait_for_a_paced_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let e = Arc::new(Engine::open(options(dir.path(), Some(64 << 10), false)).unwrap());
    fill(&e, 8);
    let version = e.stats().manifest_version;
    let c = Arc::clone(&e);
    let compaction = std::thread::spawn(move || c.compact().unwrap());
    wait_for_throttle(&e);
    let t0 = Instant::now();
    for _ in 0..20 {
        assert_eq!(e.stats().manifest_version, version, "cached while busy");
    }
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    // A retention read (an API call) needs the lock: it ends the pacing
    // too, instead of waiting a minute.
    let t0 = Instant::now();
    assert!(e.retention_policies().is_empty());
    assert!(t0.elapsed() < Duration::from_secs(45), "{:?}", t0.elapsed());
    compaction.join().unwrap();
    assert_eq!(e.stats().merge_throttle.bypassed_for_foreground, 1);
    assert!(e.stats().manifest_version > version, "fresh when free");
}

#[test]
fn a_live_rate_change_applies_to_a_waiting_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let e = Arc::new(Engine::open(options(dir.path(), Some(64 << 10), false)).unwrap());
    fill(&e, 8);
    let c = Arc::clone(&e);
    let t0 = Instant::now();
    let compaction = std::thread::spawn(move || c.compact().unwrap());
    wait_for_throttle(&e);
    assert_eq!(e.stats().merge_throttle.rate, 64 << 10);
    e.set_merge_write_rate(Some(0));
    let r = compaction.join().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(45), "{:?}", t0.elapsed());
    assert_eq!(r.outputs, 1);
    let s = e.stats().merge_throttle;
    assert_eq!((s.configured, s.rate), (Some(0), 0));
    assert_eq!(s.bypassed_for_foreground + s.bypassed_for_close, 0);
    // Back to automatic.
    e.set_merge_write_rate(None);
    assert_eq!(e.stats().merge_throttle.configured, None);
}

#[test]
fn closing_ends_the_pacing_and_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    {
        // Eight segments, no compaction yet.
        let e = Engine::open(options(dir.path(), Some(0), false)).unwrap();
        fill(&e, 8);
        e.close().unwrap();
    }
    {
        // Background compaction at 64 KiB/s: the output beyond the burst
        // would take about 64 s. Nothing else runs, so the first wait is
        // this compaction's, and nothing but closing can end it.
        let e = Engine::open(options(dir.path(), Some(64 << 10), true)).unwrap();
        wait_for_throttle(&e);
        let t0 = Instant::now();
        e.close().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(45), "{:?}", t0.elapsed());
    }
    let e = Engine::open(options(dir.path(), None, false)).unwrap();
    assert_eq!(rows(&e), 8000);
    assert_eq!(e.open_report().segments_quarantined, 0);
}

#[test]
fn flushes_measure_the_device_and_set_the_automatic_rate() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open(options(dir.path(), None, false)).unwrap();
    let s = e.stats().merge_throttle;
    assert_eq!((s.configured, s.rate, s.samples), (None, DEFAULT_RATE, 0));
    // One flush of about 5 MiB: a sample.
    for s in 0..5 {
        e.write_batch(&tenant(), batch(s)).unwrap();
    }
    e.flush().unwrap();
    let s = e.stats().merge_throttle;
    assert_eq!(s.samples, 1, "{s:?}");
    assert!(s.device_write_bandwidth > 0);
    assert_eq!(
        s.rate,
        (s.device_write_bandwidth / 2).max(stratadb_storage::throttle::MIN_RATE)
    );
    e.set_merge_boost(4.0);
    assert_eq!(e.stats().merge_throttle.rate, s.rate * 4);
}

/// A/B for the report (ADR-0059): commit latency of small synchronous
/// writes while a large compaction runs unthrottled vs throttled. Run with
/// `cargo test --release -p stratadb-storage --test merge_throttle
/// merge_throttle_ab -- --ignored --nocapture`.
#[test]
#[ignore = "timing measurement"]
fn merge_throttle_ab() {
    fn pct(v: &mut [f64], p: f64) -> f64 {
        v.sort_by(f64::total_cmp);
        v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
    }
    let rounds: usize = std::env::var("AB_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let segs: i64 = std::env::var("AB_SEGS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64);
    for round in 0..rounds {
        for (label, rate) in [("unthrottled", Some(0u64)), ("throttled", Some(32 * MIB))] {
            let dir = tempfile::tempdir().unwrap();
            let mut o = options(dir.path(), rate, false);
            o.wal.durability = Durability::Sync;
            o.compaction.small_segment_bytes = 64 * MIB;
            o.compaction.target_segment_bytes = 1 << 40;
            o.compaction.max_inputs = 1024;
            let e = Arc::new(Engine::open(o).unwrap());
            for s in 0..segs {
                let mut b = batch(s * 4);
                for k in 1..4 {
                    b.extend(batch(s * 4 + k));
                }
                e.write_batch(&tenant(), b).unwrap();
                e.flush().unwrap();
            }
            let one = |i: i64| {
                let mut ev = Event::new(tenant(), 1_800_000_000_000_000_000 + i, 1);
                ev.body = Some(Value::String(format!("probe {i}")));
                vec![ev]
            };
            // Baseline: 200 commits with no compaction.
            let mut idle = Vec::new();
            for i in 0..200 {
                let t = Instant::now();
                e.write_batch(&tenant(), one(i)).unwrap();
                idle.push(t.elapsed().as_secs_f64() * 1e3);
            }
            let c = Arc::clone(&e);
            let t0 = Instant::now();
            let h = std::thread::spawn(move || c.compact().unwrap());
            let mut busy = Vec::new();
            let mut i = 1_000;
            while !h.is_finished() {
                let t = Instant::now();
                e.write_batch(&tenant(), one(i)).unwrap();
                busy.push(t.elapsed().as_secs_f64() * 1e3);
                i += 1;
            }
            let r = h.join().unwrap();
            let took = t0.elapsed().as_secs_f64();
            println!(
                "round {round} {label:>11}: compaction {:.0} MiB in {took:.2} s; commit ms idle p50 {:.2} p99 {:.2}; during compaction n={} p50 {:.2} p99 {:.2} max {:.2}",
                r.bytes_out as f64 / MIB as f64,
                pct(&mut idle, 0.5),
                pct(&mut idle, 0.99),
                busy.len(),
                pct(&mut busy, 0.5),
                pct(&mut busy, 0.99),
                pct(&mut busy, 1.0),
            );
        }
    }
}
