//! Read and CPU budgets of compaction and retention (ADR-0071): they hold on
//! average, nothing waits for them while holding the manifest lock, a flush
//! goes first, and they are suspended while merges are behind.
//!
//! Where a budget must not be what a test waits for, it is so low that it
//! would take minutes, longer than any deadline here.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use stratadb_common::TenantId;
use stratadb_schema::{Event, Value};
use stratadb_storage::budget::{CPU_BURST, READ_BURST};
use stratadb_storage::{CompactionReport, Durability, Engine, EngineOptions, RetentionPolicy};

const MIB: u64 = 1 << 20;
const DEADLINE: Duration = Duration::from_secs(60);
const HOUR_NS: i64 = 3_600_000_000_000;

fn tenant(name: &str) -> TenantId {
    TenantId::new(name).unwrap()
}

/// `n` incompressible events of about 1 KiB, one per `step` ns from `from`.
fn batch(t: &TenantId, n: usize, from: i64, step: i64) -> Vec<Event> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    (0..n)
        .map(|i| {
            let mut ev = Event::new(t.clone(), from + i as i64 * step, 1);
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

fn options(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.merge_max_write_bytes_per_sec = Some(0);
    // Only the budgets matter here: keep segments cheap to build.
    o.bloom_enabled = false;
    o.ngram_enabled = false;
    o.column_stats = false;
    o.column_sketches = false;
    o
}

/// Six segments of about 1 MiB each for `a` and `b`.
fn fill(e: &Engine) {
    for t in [tenant("a"), tenant("b")] {
        for _ in 0..6 {
            e.write_batch(&t, batch(&t, 1000, 0, 1)).unwrap();
            e.flush().unwrap();
        }
    }
}

fn wait_until(e: &Engine, what: &str, done: impl Fn(&Engine) -> bool) {
    let t0 = Instant::now();
    while !done(e) {
        assert!(t0.elapsed() < DEADLINE, "no {what}: {:?}", e.stats());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_read_budget_holds_between_merges() {
    const RATE: u64 = MIB / 4;
    let dir = tempfile::tempdir().unwrap();
    let mut o = options(dir.path());
    o.merge_max_read_bytes_per_sec = RATE;
    let e = Engine::open(o).unwrap();
    fill(&e);
    let t0 = Instant::now();
    let r = e.compact().unwrap();
    let took = t0.elapsed().as_secs_f64();
    assert_eq!((r.groups, r.inputs, r.paused), (2, 12, false));
    // The first merge is paid for before the second starts.
    let floor = (r.bytes_in / 2 - READ_BURST) as f64 / RATE as f64;
    assert!(floor > 4.0 && took >= floor * 0.95, "{took} s < {floor} s");
    let m = e.stats().maintenance;
    assert_eq!((m.read_rate, m.read_bytes), (RATE, r.bytes_in));
    // On a slow machine the first merge itself can take that long.
    assert!(m.read_wait_seconds > 0.0 || took > 2.0 * floor, "{m:?}");
    assert_eq!((m.cpu_percent, m.cpu_wait_seconds), (0, 0.0));
}

/// A merge pass that waits for its budget after the first of two merges, and
/// a flush meanwhile: it does not wait, and the pass ends.
fn a_flush_does_not_wait(o: EngineOptions) -> (CompactionReport, Engine) {
    let e = Arc::new(Engine::open(o).unwrap());
    fill(&e);
    let c = Arc::clone(&e);
    let pass = std::thread::spawn(move || c.compact().unwrap());
    wait_until(&e, "merge", |e| e.stats().compactions == 1);
    let t = tenant("c");
    e.write_batch(&t, batch(&t, 1, 0, 1)).unwrap();
    let t0 = Instant::now();
    // These need the manifest lock, which the waiting pass does not hold. The
    // pass may see the waiter only when it is there for a moment.
    while !pass.is_finished() {
        assert!(t0.elapsed() < DEADLINE, "{:?}", e.stats());
        e.flush().unwrap();
        e.retention_policies();
    }
    let r = pass.join().unwrap();
    assert_eq!((r.groups, r.paused), (1, true), "{r:?}");
    let m = e.stats().maintenance;
    assert_eq!((m.paused, m.budget_suspended), (1, 0), "{m:?}");
    (r, Arc::into_inner(e).unwrap())
}

#[test]
fn a_flush_does_not_wait_for_the_read_budget() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = options(dir.path());
    // Four minutes for what the first merge read beyond the burst.
    o.merge_max_read_bytes_per_sec = 8 << 10;
    let (r, e) = a_flush_does_not_wait(o);
    let m = e.stats().maintenance;
    assert_eq!(m.read_bytes, r.bytes_in);
    assert!(m.read_wait_seconds > 0.0);
}

/// Four minutes of debt, and the engine closes: the background thread stops.
#[test]
fn closing_ends_the_wait() {
    let dir = tempfile::tempdir().unwrap();
    fill(&Engine::open(options(dir.path())).unwrap());
    let mut o = options(dir.path());
    o.background = true;
    o.merge_max_read_bytes_per_sec = 8 << 10;
    let e = Engine::open(o).unwrap();
    wait_until(&e, "wait", |e| e.stats().maintenance.read_bytes > 0);
    let t0 = Instant::now();
    e.close().unwrap();
    assert!(t0.elapsed() < DEADLINE, "{:?}", t0.elapsed());
}

#[test]
fn a_flush_does_not_wait_for_the_cpu_budget() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = options(dir.path());
    // A hundred times what the merge took, less the burst: with the index
    // builders, seconds in any build.
    o.merge_max_cpu_percent = 1;
    o.ngram_enabled = true;
    o.column_sketches = true;
    let (_, e) = a_flush_does_not_wait(o);
    let m = e.stats().maintenance;
    assert!(m.cpu_seconds > CPU_BURST.as_secs_f64(), "{m:?}");
    assert_eq!((m.cpu_percent, m.read_wait_seconds), (1, 0.0));
    assert!(m.cpu_wait_seconds > 0.0, "{m:?}");
}

#[test]
fn budgets_are_suspended_while_merges_are_behind() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = options(dir.path());
    o.merge_max_read_bytes_per_sec = 8 << 10;
    o.merge_max_cpu_percent = 1;
    // Six small segments are more than one merge takes.
    o.compaction.max_inputs = 5;
    let e = Engine::open(o).unwrap();
    fill(&e);
    let r = e.compact().unwrap();
    assert_eq!((r.groups, r.inputs, r.paused), (2, 10, false));
    let m = e.stats().maintenance;
    assert_eq!(m.budget_suspended, 2);
    assert_eq!((m.read_wait_seconds, m.cpu_wait_seconds), (0.0, 0.0));
}

/// Retention pays between two segments as well, and a hold set while it waits
/// is respected.
#[test]
fn a_hold_set_while_retention_waits_is_respected() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = options(dir.path());
    o.merge_max_read_bytes_per_sec = 8 << 10;
    let e = Arc::new(Engine::open(o).unwrap());
    let a = tenant("a");
    let policy = RetentionPolicy {
        max_age_ms: 3_600_000,
        hold: false,
    };
    // Two segments of 5 MiB over two hours each: half of it is expired.
    for _ in 0..2 {
        e.write_batch(&a, batch(&a, 5000, 0, 2 * HOUR_NS / 5000))
            .unwrap();
        e.flush().unwrap();
    }
    e.set_retention(&a, Some(policy)).unwrap();
    let r = Arc::clone(&e);
    let pass = std::thread::spawn(move || r.enforce_retention(2 * 3_600_000).unwrap());
    wait_until(&e, "rewrite", |e| e.stats().maintenance.read_bytes > 0);
    let hold = RetentionPolicy {
        hold: true,
        ..policy
    };
    e.set_retention(&a, Some(hold)).unwrap();
    let t0 = Instant::now();
    while !pass.is_finished() {
        assert!(t0.elapsed() < DEADLINE, "{:?}", e.stats());
        e.retention_policies();
    }
    let r = pass.join().unwrap();
    assert_eq!(r.segments_rewritten, 1, "{r:?}");
    assert_eq!(e.snapshot(&a).scan_all().unwrap().len(), 7500);
}
