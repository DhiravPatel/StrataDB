//! Flushes go before background rewrites (ADR-0059). One background thread
//! runs automatic flushes, compaction and retention, so a flush that becomes
//! due during a rewrite cannot wait for the manifest lock like an explicit
//! one: the rewrite has to notice it, stop pacing, and let it run before the
//! next rewrite. In `Async` durability the WAL sync interval holds meanwhile.
//!
//! Every test paces the merge so slowly that it would take minutes, longer
//! than any deadline here; only the behaviour under test can end it.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use stratadb_common::io::{Fault, FaultyIo, PreadEngine};
use stratadb_common::memory::MemoryTracker;
use stratadb_common::{time, TenantId};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions, WriteReceipt};

/// Six 1 MiB inputs leave about 2 MiB to pace beyond the 4 MiB burst: over
/// four minutes at this rate.
const RATE: u64 = 8 << 10;
const SEGMENTS: usize = 6;
/// Unpaced, a merge and a flush take seconds in a debug build under load.
const DEADLINE: Duration = Duration::from_secs(120);
const DAY_NS: i64 = 86_400_000_000_000;

fn tenant(name: &str) -> TenantId {
    TenantId::new(name).unwrap()
}

/// `n` incompressible events of about 1 KiB; every second one is two days old.
fn batch(t: &TenantId, n: usize) -> Vec<Event> {
    let now = time::now_unix_millis() * 1_000_000;
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    (0..n)
        .map(|i| {
            let age = if i % 2 == 0 { 2 * DAY_NS } else { 0 };
            let mut ev = Event::new(t.clone(), now - age + i as i64, 1);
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
    o.wal.durability = Durability::Async;
    o.merge_max_write_bytes_per_sec = Some(RATE);
    o.write_stall_timeout = DEADLINE;
    // By default a memtable is flushed for its age after a minute: within the
    // deadline, so that would release a stalled writer, too.
    o.memtable_max_age = Duration::from_secs(3600);
    // Only the rewrite's pacing matters here: keep segments cheap to build.
    o.bloom_enabled = false;
    o.ngram_enabled = false;
    o.column_stats = false;
    o.column_sketches = false;
    o
}

/// Flush `segs` segments of `rows` events without compacting them.
fn fill(dir: &Path, t: &TenantId, segs: usize, rows: usize) {
    let mut o = options(dir);
    o.background = false;
    let e = Engine::open(o).unwrap();
    for _ in 0..segs {
        e.write_batch(t, batch(t, rows)).unwrap();
        e.flush().unwrap();
    }
    e.close().unwrap();
}

/// Open with the background thread, whose compaction starts at once, and
/// wait until that is waiting for tokens.
fn open_in_a_paced_merge(o: EngineOptions) -> Engine {
    let e = Engine::open(o).unwrap();
    wait_until(&e, "a paced merge", |e| e.stats().merge_throttle.waits > 0);
    assert_eq!(e.stats().compactions, 0);
    e
}

fn wait_until(e: &Engine, what: &str, done: impl Fn(&Engine) -> bool) {
    let t0 = Instant::now();
    while !done(e) {
        assert!(t0.elapsed() < DEADLINE, "no {what}: {:?}", e.stats());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A write that finds the ingest region full, so that it stalls until a
/// flush releases memory.
fn stalled_write(e: &Engine, ingest: &MemoryTracker, t: &TenantId) -> WriteReceipt {
    e.write_batch(t, batch(t, 50)).unwrap();
    ingest.set_limit(ingest.used() * 3 / 2);
    let r = e
        .write_batch(t, batch(t, 50))
        .unwrap_or_else(|err| panic!("{err}: {:?}", e.stats()));
    assert!(r.timings.throttled > Duration::ZERO, "it did stall");
    r
}

#[test]
fn a_stalled_writer_ends_the_pacing_of_the_background_merge() {
    let dir = tempfile::tempdir().unwrap();
    let t = tenant("a");
    fill(dir.path(), &t, SEGMENTS, 1000);
    let ingest = MemoryTracker::root("ingest", 0);
    let mut o = options(dir.path());
    o.memory = Some(Arc::clone(&ingest));
    let e = open_in_a_paced_merge(o);
    // Far below the memtable thresholds: the write only requests the flush,
    // and the thread that would run it is in the merge.
    stalled_write(&e, &ingest, &t);
    let s = e.stats();
    assert_eq!((s.write_stalls, s.write_rejections), (1, 0));
    assert_eq!(s.compactions, 1, "the merge finished, unpaced");
    assert_eq!(s.merge_throttle.bypassed_for_foreground, 1);
    assert_eq!(
        e.snapshot(&t).scan_all().unwrap().len(),
        SEGMENTS * 1000 + 100
    );
    e.close().unwrap();
}

/// With several tenants to merge and retention due, a stalled writer waits
/// for the merge in progress, not for the rest of the pass or retention.
#[test]
fn a_due_flush_runs_before_the_next_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let (small, large) = (tenant("a"), tenant("z"));
    fill(dir.path(), &small, SEGMENTS, 500);
    fill(dir.path(), &large, SEGMENTS + 2, 1000);
    let ingest = MemoryTracker::root("ingest", 0);
    let mut o = options(dir.path());
    o.memory = Some(Arc::clone(&ingest));
    o.retention_interval = Duration::from_millis(1);
    o.default_retention = Some(Duration::from_secs(86_400));
    // Both tenants fill a merge group, so only the backlog tells them apart.
    o.compaction.max_inputs = SEGMENTS;
    let e = open_in_a_paced_merge(o);
    stalled_write(&e, &ingest, &small);
    // Once the writer is released, the next rewrite is paced again (the
    // bucket is empty): these stay as they are for half a minute.
    let s = e.stats();
    assert_eq!(s.compactions, 1, "the pass ended after one merge: {s:?}");
    assert_eq!(
        s.retention_rows_deleted, 0,
        "the flush went before retention"
    );
    // The tenant with the longest backlog goes first: six of eight merged.
    assert_eq!(e.snapshot(&large).segments().len(), 3);
    e.close().unwrap();
}

/// A retention pass ends after the segment in progress, too, and the next one
/// goes on where it stopped.
#[test]
fn a_due_flush_runs_before_the_next_segment_of_a_retention_pass() {
    let dir = tempfile::tempdir().unwrap();
    let t = tenant("a");
    // Half of each segment is expired: outputs of 2 MiB, so the third is
    // paced after a burst of 4 MiB.
    fill(dir.path(), &t, 5, 4000);
    let ingest = MemoryTracker::root("ingest", 0);
    let mut o = options(dir.path());
    o.memory = Some(Arc::clone(&ingest));
    o.compaction.enabled = false;
    o.retention_interval = Duration::from_millis(1);
    o.default_retention = Some(Duration::from_secs(86_400));
    let e = Engine::open(o).unwrap();
    wait_until(&e, "a paced rewrite", |e| {
        e.stats().merge_throttle.waits > 0
    });
    let before = e.stats().retention_rows_deleted;
    stalled_write(&e, &ingest, &t);
    // The rewrite in progress finished; the one after the flush is paced
    // again and does not finish within any deadline here.
    let s = e.stats();
    assert_eq!(s.retention_rows_deleted, before + 2000, "{s:?}");
    assert_eq!(s.maintenance.paused, 1);
    assert!(before + 2000 < 5 * 2000, "some segments were left");
    wait_until(&e, "the next rewrite", |e| {
        e.stats().merge_throttle.waits > s.merge_throttle.waits
    });
    e.close().unwrap();
}

/// No request flag here: the active memtable is over a threshold (its age).
#[test]
fn a_memtable_over_its_threshold_ends_the_pacing() {
    let dir = tempfile::tempdir().unwrap();
    let t = tenant("a");
    fill(dir.path(), &t, SEGMENTS, 1000);
    let mut o = options(dir.path());
    o.memtable_max_age = Duration::from_secs(1);
    let e = open_in_a_paced_merge(o);
    e.write_batch(&t, batch(&t, 1)).unwrap();
    wait_until(&e, "flush", |e| e.stats().flushes == 1);
    assert_eq!(e.stats().merge_throttle.bypassed_for_foreground, 1);
    e.close().unwrap();
}

/// A failed flush leaves its memtable frozen: the merge that follows does
/// not delay the retry.
#[test]
fn a_waiting_frozen_memtable_ends_the_pacing() {
    let dir = tempfile::tempdir().unwrap();
    let t = tenant("a");
    fill(dir.path(), &t, SEGMENTS, 1000);
    {
        // Rows for the first background flush, left in the WAL.
        let mut o = options(dir.path());
        o.background = false;
        let e = Engine::open(o).unwrap();
        e.write_batch(&t, batch(&t, 10)).unwrap();
    }
    let io = Arc::new(FaultyIo::new(Arc::new(PreadEngine::new(64))));
    io.inject(Some(".sseg.tmp"), Fault::Enospc, 1);
    let mut o = options(dir.path());
    o.io = Some(io);
    o.memtable_max_rows = 10;
    let e = Engine::open(o).unwrap();
    wait_until(&e, "flush", |e| e.stats().flushes == 1);
    let s = e.stats();
    assert_eq!((s.flush_failures, s.compactions), (1, 1));
    assert_eq!(s.merge_throttle.bypassed_for_foreground, 1);
    assert_eq!(e.snapshot(&t).memory_row_count(), 0);
    e.close().unwrap();
}

/// `Async` durability promises an fsync every `async_sync_interval`, also
/// while the background thread is in a long rewrite.
#[test]
fn the_wal_sync_interval_holds_during_a_long_merge() {
    let dir = tempfile::tempdir().unwrap();
    let t = tenant("a");
    fill(dir.path(), &t, SEGMENTS, 1000);
    let mut o = options(dir.path());
    o.async_sync_interval = Duration::from_millis(100);
    let e = open_in_a_paced_merge(o);
    for _ in 0..3 {
        let seq = e.write_batch(&t, batch(&t, 1)).unwrap().commit_seq;
        wait_until(&e, "WAL sync", |e| e.stats().wal.durable_seq >= seq);
    }
    let s = e.stats();
    assert_eq!(s.compactions, 0, "the merge is still running");
    assert_eq!(
        s.merge_throttle.bypassed_for_foreground, 0,
        "and still paced: no flush is due"
    );
    e.close().unwrap();
}
