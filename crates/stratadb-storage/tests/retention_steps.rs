//! Retention works in bounded steps (ADR-0071): segments that are expired
//! entirely are dropped by the manifest alone, whatever memory is free; one
//! tenant's problem does not stop the others; a due flush goes first.

#![allow(clippy::disallowed_methods)] // tests read and corrupt files on purpose, bypassing the I/O engine
#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use stratadb_common::memory::MemoryTracker;
use stratadb_common::TenantId;
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions, IdempotencyKey, RetentionPolicy};

const HOUR_NS: i64 = 3_600_000_000_000;
/// Hour 1000; the policy keeps two hours.
const NOW_MS: i64 = 1_000 * 3_600_000;
const POLICY: RetentionPolicy = RetentionPolicy {
    max_age_ms: 2 * 3_600_000,
    hold: false,
};

fn tenant(name: &str) -> TenantId {
    TenantId::new(name).unwrap()
}

fn options(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.flush_on_close = false;
    o.old_segments_lifetime = Duration::ZERO;
    o
}

/// One segment of `n` events at `hours`, in turn.
fn segment(e: &Engine, t: &TenantId, n: usize, hours: &[i64]) {
    let batch = (0..n)
        .map(|i| {
            let at = hours[i % hours.len()] * HOUR_NS + i as i64;
            let mut ev = Event::new(t.clone(), at, at);
            ev.body = Some(Value::String(format!("event {i} {}", "x".repeat(200))));
            ev
        })
        .collect();
    e.write_batch(t, batch).unwrap();
    e.flush().unwrap();
}

fn rows(e: &Engine, t: &TenantId) -> usize {
    e.snapshot(t).scan_all().unwrap().len()
}

/// A backlog larger than the background region (a first policy on old data)
/// was refused as one rewrite: nothing was deleted, for no tenant, and the
/// same plan failed again a minute later.
#[test]
fn an_expired_backlog_larger_than_background_memory_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let background = MemoryTracker::root("background", 1 << 20);
    let mut o = options(dir.path());
    o.background_memory = Some(Arc::clone(&background));
    let e = Engine::open(o).unwrap();
    let (a, b) = (tenant("a"), tenant("b"));
    for _ in 0..12 {
        segment(&e, &a, 300, &[900]);
    }
    segment(&e, &b, 10, &[900]);
    for t in [&a, &b] {
        e.set_retention(t, Some(POLICY)).unwrap();
    }
    let r = e.enforce_retention(NOW_MS);
    assert_eq!((rows(&e, &a), rows(&e, &b)), (0, 0), "{r:?}");
    let r = r.unwrap();
    assert_eq!((r.segments_dropped, r.rows_deleted), (13, 3610), "{r:?}");
}

/// What dropping expired segments does to idempotency keys and sequence
/// numbers: the running engine still knows the keys, and sequence numbers go
/// on after a restart. After a restart the keys of deleted batches are gone
/// (ADR-0020), whether the engine read the segments or not.
#[test]
fn dropping_expired_segments_keeps_sequence_numbers_and_known_keys() {
    let dir = tempfile::tempdir().unwrap();
    let a = tenant("a");
    let key = || Some(IdempotencyKey::new("k", [7; 32]).unwrap());
    let old = || vec![Event::new(a.clone(), 900 * HOUR_NS, 1)];
    let last = {
        let e = Engine::open(options(dir.path())).unwrap();
        e.write_batch_idempotent(&a, old(), key()).unwrap();
        e.flush().unwrap();
        e.set_retention(&a, Some(POLICY)).unwrap();
        assert_eq!(e.enforce_retention(NOW_MS).unwrap().segments_dropped, 1);
        let r = e.write_batch_idempotent(&a, old(), key()).unwrap();
        assert!(r.duplicate, "the running engine forgot the key");
        assert_eq!(e.stats().segments, 0);
        r.commit_seq
    };
    let e = Engine::open(options(dir.path())).unwrap();
    let r = e.write_batch_idempotent(&a, old(), key()).unwrap();
    assert!(!r.duplicate, "ADR-0020: forgotten after a restart");
    assert!(r.commit_seq > last, "sequence numbers go on");
}

/// Flip a byte in the first data chunk of the only segment file of `t`; the
/// engine, which has it open, reads the same file.
fn damage(dir: &Path, t: &TenantId) {
    let files = std::fs::read_dir(dir.join("segments").join(t.as_str())).unwrap();
    let file = files.last().unwrap().unwrap().path();
    let mut b = std::fs::read(&file).unwrap();
    b[24] ^= 0xFF;
    std::fs::write(file, b).unwrap();
}

/// A segment that cannot be rewritten stopped retention for its tenant and
/// all that sort after it, at every pass.
#[test]
fn one_tenants_damaged_segment_does_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open(options(dir.path())).unwrap();
    let (a, b) = (tenant("a"), tenant("b"));
    // Half expired; and for `a` one that is dropped, damaged or not.
    segment(&e, &a, 100, &[900, 999]);
    damage(dir.path(), &a);
    segment(&e, &a, 100, &[900]);
    segment(&e, &b, 100, &[900, 999]);
    for t in [&a, &b] {
        e.set_retention(t, Some(POLICY)).unwrap();
    }
    let r = e.enforce_retention(NOW_MS).unwrap();
    assert_eq!(
        (r.segments_dropped, r.segments_rewritten, r.failed),
        (1, 1, 1)
    );
    assert_eq!(r.rows_deleted, 150);
    let why = r.first_error.unwrap();
    assert!(why.contains("checksum"), "{why}");
    assert_eq!(rows(&e, &b), 50);
    assert_eq!(
        e.snapshot(&a).segments().len(),
        1,
        "the damaged one is kept"
    );
    assert_eq!(e.stats().maintenance.retention_failures, 1);
    assert!(e.stats().failed.is_none());
}

/// The same for a merge that fails.
#[test]
fn one_tenants_damaged_segment_does_not_stop_the_merges_of_others() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open(options(dir.path())).unwrap();
    let (a, b) = (tenant("a"), tenant("b"));
    segment(&e, &a, 100, &[900]);
    damage(dir.path(), &a);
    // The longer backlog goes first.
    for (t, n) in [(&a, 5), (&b, 4)] {
        for _ in 0..n {
            segment(&e, t, 100, &[900]);
        }
    }
    let why = e.compact().unwrap_err().to_string();
    assert!(why.contains("checksum"), "{why}");
    let segments = |t| e.snapshot(t).segments().len();
    assert_eq!((segments(&a), segments(&b)), (6, 1));
    assert_eq!((rows(&e, &b), e.stats().compactions), (400, 1));
    assert!(e.stats().failed.is_none());
}

/// A segment too large to be rewritten in the background region waits, and
/// only this one; it goes when all its rows are expired.
#[test]
fn a_segment_that_does_not_fit_waits_until_it_is_expired() {
    let dir = tempfile::tempdir().unwrap();
    let background = MemoryTracker::root("background", 0);
    let mut o = options(dir.path());
    o.background_memory = Some(Arc::clone(&background));
    let e = Engine::open(o).unwrap();
    let (a, b) = (tenant("a"), tenant("b"));
    segment(&e, &a, 5000, &[900, 999]);
    segment(&e, &b, 100, &[900, 999]);
    background.set_limit(8 << 20);
    for t in [&a, &b] {
        e.set_retention(t, Some(POLICY)).unwrap();
    }
    let r = e.enforce_retention(NOW_MS).unwrap();
    assert_eq!(
        (r.segments_rewritten, r.deferred_for_memory),
        (1, 1),
        "{r:?}"
    );
    assert_eq!((rows(&e, &a), rows(&e, &b)), (5000, 50));
    assert_eq!(e.stats().maintenance.deferred_for_memory, 1);
    // Four hours later.
    let r = e.enforce_retention(NOW_MS + 4 * 3_600_000).unwrap();
    assert_eq!((r.segments_dropped, r.deferred_for_memory), (2, 0), "{r:?}");
    assert_eq!((rows(&e, &a), rows(&e, &b)), (0, 0));
    assert_eq!(e.stats().maintenance.segments_dropped, 2);
}
