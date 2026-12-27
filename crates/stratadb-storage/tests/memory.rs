//! Engine memory regions (spec VIII.5.2, STRATA-ARCH-01-006):
//! - ingest: memtable bytes are reserved before the WAL append and released
//!   by flush; a full region refuses a write before it is durable;
//! - cache: decoded filters are tracked;
//! - background: compaction reserves its input rows and index builders, is
//!   made small enough to fit, and is postponed when the region is full; the
//!   index builders of a flush are tracked here but never refused;
//! - regions are independent, and an engine never leaks reservations.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use stratadb_common::memory::MemoryTracker;
use stratadb_common::{ErrorKind, TenantId};
use stratadb_schema::budget::MemoryBudget;
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

fn tenant() -> TenantId {
    TenantId::new("t").unwrap()
}

fn events(n: i64, from: i64) -> Vec<Event> {
    (0..n)
        .map(|j| {
            let mut e = Event::new(tenant(), 1_795_170_600_000_000_000 + from + j, 1);
            e.trace_id = Some(format!("{:032x}", from + j));
            e.body = Some(Value::String(format!("event {j} with some body text")));
            e
        })
        .collect()
}

struct Regions {
    root: Arc<MemoryTracker>,
    ingest: Arc<MemoryTracker>,
    cache: Arc<MemoryTracker>,
    background: Arc<MemoryTracker>,
    query: Arc<MemoryTracker>,
}

fn regions(ingest_limit: u64, background_limit: u64) -> Regions {
    let root = MemoryTracker::root("process", 0);
    Regions {
        ingest: root.child("ingest", ingest_limit),
        cache: root.child("cache", 0),
        background: root.child("background", background_limit),
        query: root.child("query", 1 << 20),
        root,
    }
}

fn open(dir: &Path, r: &Regions) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Sync;
    o.write_stall_timeout = Duration::from_millis(100);
    o.memory = Some(Arc::clone(&r.ingest));
    o.cache_memory = Some(Arc::clone(&r.cache));
    o.background_memory = Some(Arc::clone(&r.background));
    o.compaction.small_segment_bytes = u64::MAX;
    Engine::open(o).unwrap()
}

#[test]
fn ingest_memory_is_reserved_before_the_wal_and_released_by_flush() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let e = open(dir.path(), &r);
    e.write_batch(&tenant(), events(100, 0)).unwrap();
    e.write_batch(&tenant(), events(50, 100)).unwrap();
    let held = r.ingest.used();
    assert!(held > 0);
    assert_eq!(
        held,
        e.stats().active_bytes as u64,
        "reservation equals memtable bytes"
    );
    e.flush().unwrap();
    assert_eq!(r.ingest.used(), 0, "flush released the memtable's memory");
    assert!(r.ingest.peak() >= held);

    // A full region refuses the write before the WAL append.
    r.ingest.set_limit(held / 2);
    let seq_before = e
        .write_batch(&tenant(), events(30, 1000))
        .unwrap()
        .commit_seq;
    let used = r.ingest.used();
    let err = e.write_batch(&tenant(), events(60, 2000)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ResourceExhausted, "{err}");
    assert!(err.is_retryable());
    assert!(err.to_string().contains("ingest memory is full"), "{err}");
    assert!(err.to_string().contains("process/ingest"), "{err}");
    assert_eq!(r.ingest.used(), used, "a refused write holds nothing");
    let s = e.stats();
    assert!(s.write_stalls >= 1 && s.write_rejections >= 1, "{s:?}");
    // Nothing of the refused batch was committed.
    let seq_after = e
        .write_batch(&tenant(), events(1, 3000))
        .unwrap()
        .commit_seq;
    assert_eq!(seq_after, seq_before + 1);
    assert_eq!(
        e.snapshot(&tenant()).scan_all().unwrap().len(),
        150 + 30 + 1
    );
    // After a flush the same write fits.
    e.flush().unwrap();
    e.write_batch(&tenant(), events(40, 4000)).unwrap();
    drop(e);
    assert_eq!(
        r.ingest.used(),
        0,
        "dropping the engine releases its reservations"
    );
}

/// A batch larger than the region, or than a region above it, never fits,
/// whatever a flush releases: refused at once and not retryable.
#[test]
fn a_batch_larger_than_the_ingest_region_is_not_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let e = open(dir.path(), &r);
    e.write_batch(&tenant(), events(150, 0)).unwrap();
    let limit = r.ingest.used() / 2;
    e.flush().unwrap();
    for (ingest, process) in [(limit, 0), (0, limit)] {
        r.ingest.set_limit(ingest);
        r.root.set_limit(process);
        let err = e.write_batch(&tenant(), events(150, 1000)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ResourceExhausted, "{err}");
        assert!(!err.is_retryable(), "{err}");
        assert!(err.to_string().contains("send smaller batches"), "{err}");
        assert_eq!(r.ingest.used(), 0, "a refused write holds nothing");
        e.write_batch(&tenant(), events(40, 2000)).unwrap();
        e.flush().unwrap();
    }
    let s = e.stats();
    assert_eq!((s.write_stalls, s.write_rejections), (0, 2), "no waiting");
    assert_eq!(
        e.snapshot(&tenant()).scan_all().unwrap().len(),
        150 + 2 * 40
    );
}

/// What a request reserved for its events before they were a batch becomes the
/// memtable's reservation: never counted twice, never lost (ADR-0073).
#[test]
fn a_requests_reservation_becomes_the_memtables() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let e = open(dir.path(), &r);
    let active = |e: &Engine| e.stats().active_bytes as u64;
    let mut b = e.ingest_budget();
    assert!(b.hold(1 << 20).unwrap() >= 1 << 20);
    b.hold_body(5000).unwrap();
    assert!(r.ingest.used() >= (1 << 20) + 5000);
    b.hold_body(0).unwrap();
    let peak = r.ingest.peak();
    let held = b.into_reservation();
    assert_eq!(r.ingest.used(), 1 << 20, "no slack is passed on");
    e.write_batch_reserved(&tenant(), events(100, 0), None, held)
        .unwrap();
    assert_eq!(r.ingest.used(), active(&e));
    assert_eq!(r.ingest.peak(), peak, "the batch took the place");
    // Too little is topped up.
    let mut b = e.ingest_budget();
    b.hold(10).unwrap();
    e.write_batch_reserved(&tenant(), events(100, 100), None, b.into_reservation())
        .unwrap();
    let used = r.ingest.used();
    assert_eq!(used, active(&e));

    // Refused, at whatever point: everything is given back.
    let mut b = e.ingest_budget();
    b.hold(100).unwrap();
    let held = b.into_reservation();
    let err = e.write_batch_reserved(&tenant(), Vec::new(), None, held);
    assert_eq!(err.unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(r.ingest.used(), used);
    r.ingest.set_limit(used + 1000);
    for (n, retryable) in [(30, true), (400, false)] {
        let mut b = e.ingest_budget();
        b.hold(500).unwrap();
        let held = b.into_reservation();
        let err = e
            .write_batch_reserved(&tenant(), events(n, 200), None, held)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ResourceExhausted, "{err}");
        assert_eq!(err.is_retryable(), retryable, "{err}");
        assert_eq!(r.ingest.used(), used);
    }
    let mut b = e.ingest_budget();
    let err = b.hold(used as usize + 1001).unwrap_err();
    assert!(!err.is_retryable() && b.shortage().is_none(), "{err}");
    let err = b.hold(1001).unwrap_err();
    assert!(err.is_retryable(), "{err}");
    let short = b.shortage().unwrap();
    drop(b);
    assert_eq!(r.ingest.used(), used);
    assert!(!short.is_over());
    e.flush().unwrap();
    assert!(short.is_over());
}

/// The events live until they are in the memtable, and with them all that the
/// request reserved: not only what the memtable will need.
#[test]
fn a_reservation_lasts_until_the_batch_is_committed() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let mut o = EngineOptions::new(dir.path());
    o.background = false;
    o.wal.durability = Durability::GroupCommit {
        max_delay: Duration::from_millis(300),
    };
    o.wal.adaptive_group_delay = false; // every commit takes that long
    o.memory = Some(Arc::clone(&r.ingest));
    let e = Engine::open(o).unwrap();
    let mut b = e.ingest_budget();
    b.hold(1 << 20).unwrap();
    let held = b.into_reservation();
    std::thread::scope(|s| {
        let write = s.spawn(|| e.write_batch_reserved(&tenant(), events(10, 0), None, held));
        while !write.is_finished() {
            let used = r.ingest.used();
            // In this order: what is released was in the memtable before.
            let committed = e.stats().active_bytes > 0;
            assert!(used >= 1 << 20 || committed, "{used} during the commit");
            std::thread::sleep(Duration::from_millis(5));
        }
        write.join().unwrap().unwrap();
    });
    assert_eq!(r.ingest.used(), e.stats().active_bytes as u64);
}

#[test]
fn replayed_rows_are_tracked_and_regions_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    {
        let e = open(dir.path(), &r);
        e.write_batch(&tenant(), events(200, 0)).unwrap();
        // Dropped without a flush: rows stay in the WAL.
    }
    assert_eq!(r.ingest.used(), 0);
    let e = open(dir.path(), &r);
    let replayed = e.stats().active_bytes as u64;
    assert!(replayed > 0);
    assert_eq!(r.ingest.used(), replayed, "replayed rows are tracked");
    // A full query pool does not affect ingest (ARCH-01-006).
    r.query.try_reserve(1 << 20).unwrap();
    assert!(r.query.try_reserve(1).is_err());
    e.write_batch(&tenant(), events(10, 500)).unwrap();
    r.query.release(1 << 20);
    e.flush().unwrap();
    assert_eq!(r.ingest.used(), 0);
}

#[test]
fn decoded_filters_are_tracked_on_the_cache_region() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let e = open(dir.path(), &r);
    e.write_batch(&tenant(), events(300, 0)).unwrap();
    e.flush().unwrap();
    assert_eq!(r.cache.used(), 0, "filters are decoded on first use");
    let snap = e.snapshot(&tenant());
    assert!(snap.segments()[0].bloom().is_some());
    let charged = r.cache.used();
    assert!(charged > 0);
    drop(snap);
    drop(e);
    assert_eq!(r.cache.used(), 0, "released with the segment");
    assert_eq!(r.root.used(), 0);
}

#[test]
fn compaction_is_postponed_while_background_memory_is_full() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 1024);
    let e = open(dir.path(), &r);
    for i in 0..4 {
        e.write_batch(&tenant(), events(100, i * 100)).unwrap();
        e.flush().unwrap();
    }
    let rep = e.compact().unwrap();
    assert_eq!((rep.groups, rep.deferred_for_memory), (0, 1), "{rep:?}");
    assert_eq!(e.snapshot(&tenant()).segments().len(), 4);
    assert_eq!(r.background.used(), 0);
    r.background.set_limit(0);
    let rep = e.compact().unwrap();
    assert_eq!((rep.groups, rep.deferred_for_memory), (1, 0), "{rep:?}");
    assert_eq!(e.snapshot(&tenant()).segments().len(), 1);
    assert!(r.background.peak() > 1024);
    assert_eq!(r.background.used(), 0);
}

/// Flushes `segs` segments of 300 events, distinct in every id.
fn fill(e: &Engine, segs: i64) {
    for i in 0..segs {
        e.write_batch(&tenant(), events(300, i * 1000)).unwrap();
        e.flush().unwrap();
    }
}

/// The index builders of a flush are tracked on the background region, but a
/// flush never waits for room there: ingest would stop until merges finish.
#[test]
fn a_flush_tracks_its_index_builders_and_ignores_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let e = open(dir.path(), &r);
    fill(&e, 1);
    let index = r.background.peak();
    // At least the pointers to 300 ids and their filter.
    assert!(index > 300 * 32, "{index}");
    assert_eq!(r.background.used(), 0, "released after the flush");
    // The region is full, and what it has is far from enough.
    r.background.set_limit(1000);
    r.background.try_reserve(1000).unwrap();
    fill(&e, 1);
    assert!(r.background.peak() >= 1000 + index);
    assert_eq!(r.background.used(), 1000);
    assert_eq!(r.ingest.used(), 0);
    r.background.release(1000);
    // Without indexes there is nothing to track.
    let r = regions(0, 0);
    let dir = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(dir.path());
    o.background = false;
    o.background_memory = Some(Arc::clone(&r.background));
    o.bloom_enabled = false;
    o.ngram_enabled = false;
    o.column_stats = false;
    o.column_sketches = false;
    let e = Engine::open(o).unwrap();
    fill(&e, 1);
    assert_eq!(r.background.peak(), 0);
}

/// Verifying and rebuilding indexes takes the same memory, tracked.
#[test]
fn verifying_indexes_is_tracked() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let e = open(dir.path(), &r);
    fill(&e, 1);
    let flush = r.background.peak();
    e.indexes(false).unwrap();
    assert_eq!(r.background.peak(), flush, "nothing is read");
    e.indexes(true).unwrap();
    assert!(r.background.peak() > flush, "the rows and the builders");
    assert_eq!(r.background.used(), 0);
}

/// A merge group that needs more than the whole region was postponed forever.
/// It is made smaller, and passes go on until everything is merged that fits.
#[test]
fn a_merge_group_is_cut_to_fit_the_region() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let e = open(dir.path(), &r);
    fill(&e, 12);
    // What all twelve need, from an engine that has it.
    let whole = {
        let dir = tempfile::tempdir().unwrap();
        let r = regions(0, 0);
        let e = open(dir.path(), &r);
        fill(&e, 12);
        assert_eq!(e.compact().unwrap().inputs, 12);
        r.background.peak()
    };
    let limit = whole / 2;
    r.background.set_limit(limit);
    let rep = e.compact().unwrap();
    assert_eq!((rep.groups, rep.deferred_for_memory), (1, 0), "{rep:?}");
    assert_eq!(rep.split_for_memory, 1);
    assert!((2..12).contains(&rep.inputs), "{rep:?}");
    assert!(r.background.peak() <= limit, "within the region");
    assert_eq!(e.stats().maintenance.split_for_memory, 1);
    assert_eq!(e.snapshot(&tenant()).scan_all().unwrap().len(), 12 * 300);
}

/// The oldest segment has few rows with many keys, the others many rows: each
/// needs less than half of the region, but not the oldest with any other. The
/// others are merged without it.
#[test]
fn two_segments_that_need_more_together_do_not_block_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let e = open(dir.path(), &r);
    let mut wide = Event::new(tenant(), 1, 1);
    for k in 0..130 {
        wide.attributes.insert(format!("key.{k}"), Value::Int(k));
    }
    e.write_batch(&tenant(), vec![wide]).unwrap();
    e.flush().unwrap();
    fill(&e, 4);
    // What the largest of the five needs to be read and indexed.
    e.indexes(true).unwrap();
    r.background.set_limit(2 * r.background.peak());
    let rep = e.compact().unwrap();
    assert_eq!((rep.groups, rep.deferred_for_memory), (1, 0), "{rep:?}");
    let s = e.snapshot(&tenant());
    assert!(s.segments().iter().any(|s| s.entry.id == 1), "the oldest");
    assert_eq!(s.scan_all().unwrap().len(), 1201);
}

/// One segment that can never be merged in this region, the oldest of all,
/// does not stop the merges of the others.
#[test]
fn a_segment_too_large_for_the_region_does_not_block_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let r = regions(0, 0);
    let e = open(dir.path(), &r);
    e.write_batch(&tenant(), events(6000, -10_000)).unwrap();
    e.flush().unwrap();
    let mut o = r.background.peak();
    fill(&e, 4);
    // Room for the four small ones, not for half of the large one.
    o /= 2;
    r.background.set_limit(o);
    let rep = e.compact().unwrap();
    assert_eq!((rep.groups, rep.inputs), (1, 4), "{rep:?}");
    assert_eq!(e.snapshot(&tenant()).segments().len(), 2);
    assert_eq!(e.snapshot(&tenant()).scan_all().unwrap().len(), 6000 + 1200);
}
