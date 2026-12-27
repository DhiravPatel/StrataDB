//! What only shows when the parts meet: retention steps (ADR-0071), rewrites
//! under a new data key (ADR-0070), clean starts (ADR-0072), and the memory
//! and idempotency keys of ingest (ADR-0073), one after the other on the same
//! database. The same under power cuts: `power_cut.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use stratadb_common::memory::{MemoryTracker, Reservation};
use stratadb_common::TenantId;
use stratadb_crypto::{KeyProvider, SecretKey, StaticKeyProvider};
use stratadb_schema::budget::MemoryBudget;
use stratadb_schema::{Event, Value};
use stratadb_storage::{
    files_by_key, remove_unused_data_keys, rotate_data_keys, Durability, Engine, EngineOptions,
    FileKey, IdempotencyKey, RetentionPolicy,
};

const HOUR_MS: i64 = 3_600_000;
/// Retention runs as of hour 1000 and keeps two hours.
const NOW_MS: i64 = 1000 * HOUR_MS;
const POLICY: RetentionPolicy = RetentionPolicy {
    max_age_ms: 2 * HOUR_MS,
    hold: false,
};

fn tenant(name: &str) -> TenantId {
    TenantId::new(name).unwrap()
}

fn key() -> Arc<dyn KeyProvider> {
    Arc::new(StaticKeyProvider(SecretKey::from_bytes([5; 32])))
}

fn options(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.encryption = Some(key());
    o.wal.durability = Durability::Sync;
    o.background = false;
    o.flush_on_close = false;
    o.compaction.min_inputs = 2;
    o.old_segments_lifetime = Duration::ZERO;
    o.disk_reserve_bytes = 0;
    o.disk_reserve_ratio = 0.0;
    o
}

/// The database, and what each committed batch was answered.
struct Db {
    e: Option<Engine>,
    o: EngineOptions,
    /// By (tenant, batch): sequence number.
    acked: BTreeMap<(TenantId, u64), u64>,
}

impl Db {
    fn open(o: EngineOptions) -> Self {
        let e = Some(Engine::open(o.clone()).unwrap());
        let acked = BTreeMap::new();
        Self { e, o, acked }
    }

    fn engine(&self) -> &Engine {
        self.e.as_ref().unwrap()
    }

    /// Batch `n` with an event for each of `hours`, under a key of its own.
    /// True if it was stored before.
    fn write(&mut self, t: &TenantId, n: u64, hours: &[i64]) -> bool {
        let events = (hours.iter())
            .map(|h| {
                let at = h * HOUR_MS * 1_000_000 + n as i64;
                let mut e = Event::new(t.clone(), at, at);
                e.body = Some(Value::from("x".repeat(200)));
                e
            })
            .collect();
        let key = IdempotencyKey::new(format!("batch-{n}"), [n as u8; 32]).unwrap();
        let e = self.engine();
        let r = e.write_batch_idempotent(t, events, Some(key)).unwrap();
        let known = self.acked.insert((t.clone(), n), r.commit_seq);
        if r.duplicate {
            assert_eq!(known, Some(r.commit_seq), "the receipt of the first one");
        } else {
            let used = self.acked.values().filter(|s| **s >= r.commit_seq).count();
            assert_eq!(used, 1, "sequence number {} was used before", r.commit_seq);
        }
        r.duplicate
    }

    /// The batches whose retry is recognised.
    fn known(&mut self, of: &[(&TenantId, u64)]) -> Vec<u64> {
        let mut known = Vec::new();
        for (t, n) in of {
            let e = self.engine();
            let key = IdempotencyKey::new(format!("batch-{n}"), [*n as u8; 32]).unwrap();
            // The digest is of the request, so any event will do for a retry
            // that is expected to be one; others are not sent.
            let ev = Event::new((*t).clone(), 1, 1);
            let r = e.write_batch_idempotent(t, vec![ev], Some(key)).unwrap();
            assert!(r.duplicate, "{t} {n}");
            assert_eq!(self.acked[&((*t).clone(), *n)], r.commit_seq);
            known.push(*n);
        }
        known
    }

    fn rows(&self, t: &TenantId) -> usize {
        self.engine().snapshot(t).scan_all().unwrap().len()
    }

    /// Close cleanly, let `at_rest` change the directory, and open again.
    fn restart(&mut self, at_rest: impl FnOnce(&Path)) -> bool {
        self.e.take().unwrap().close().unwrap();
        at_rest(&self.o.data_dir);
        self.e = Some(Engine::open(self.o.clone()).unwrap());
        self.engine().open_report().clean
    }
}

/// Keys and sequence numbers through retention steps, a new data key, the
/// rewrite under it and the removal of the old one, with restarts in between;
/// and only what was dropped with its whole segment is forgotten, by a restart.
#[test]
fn keys_and_sequence_numbers_outlive_retention_rewrites_and_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::open(options(dir.path()));
    let (a, b) = (tenant("a"), tenant("b"));
    // Segments of `a`: expired as a whole, in part, not at all.
    db.write(&a, 0, &[1, 2]);
    db.engine().flush().unwrap();
    db.write(&a, 1, &[3, 999]);
    db.engine().flush().unwrap();
    db.write(&a, 2, &[999]);
    db.write(&b, 3, &[1, 999]);
    db.engine().flush().unwrap();
    // Only in the WAL.
    db.write(&a, 4, &[999]);
    db.write(&b, 5, &[1]);

    let all = [(&a, 0), (&a, 1), (&a, 2), (&b, 3), (&a, 4), (&b, 5)];
    db.engine().set_retention(&a, Some(POLICY)).unwrap();
    let r = db.engine().enforce_retention(NOW_MS).unwrap();
    assert_eq!((r.segments_dropped, r.segments_rewritten), (1, 1));
    assert_eq!((db.rows(&a), db.rows(&b)), (3, 3));
    assert_eq!(db.known(&all).len(), 6, "the running engine knows all");

    let rotate = |d: &Path| {
        rotate_data_keys(&[d], &*key()).unwrap();
    };
    assert!(!db.restart(rotate), "a new key takes the mark");
    let known = &all[1..];
    db.known(known);
    let r = db.engine().rewrite_to_active_key(&mut |_| {}).unwrap();
    assert_eq!(r.segments_rewritten, 3);
    db.known(known);
    let remove = |d: &Path| {
        let r = remove_unused_data_keys(d, &*key()).unwrap();
        assert_eq!((r.removed.len(), r.kept.len()), (1, 0));
    };
    assert!(!db.restart(remove));
    assert!(db.restart(|_| ()), "nothing was changed since the shutdown");
    db.known(known);
    assert_eq!((db.rows(&a), db.rows(&b)), (3, 3));
    // Merged after all that, and once more from the merged segment.
    db.engine().compact().unwrap();
    assert!(db.restart(|_| ()));
    db.known(known);

    // The batch that is gone with its segment is stored again, under the next
    // number; so is a new one.
    let last = *db.acked.values().max().unwrap();
    assert!(!db.write(&a, 0, &[1, 2]));
    assert_eq!(db.acked[&(a.clone(), 0)], last + 1);
    assert!(!db.write(&b, 6, &[999]));
    assert_eq!(db.acked[&(b, 6)], last + 2);
}

/// Temporary files of queries (ADR-0066) are sealed under keys that exist only
/// in memory. So no data key is kept for them, no backup has them, and neither
/// they nor what a killed process left of them make a start an unclean one.
#[test]
fn temporary_files_of_queries_need_no_data_key_and_no_clean_up() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let spill = data.join("spill");
    let left = |n: u64| spill.join(format!("spill-{n:016x}.tmp"));
    #[allow(clippy::disallowed_methods)] // behind the engine's back
    let killed = |n: u64| std::fs::write(left(n), "a customer's words").unwrap();
    let files = || stratadb_common::fsutil::list_files(&spill).unwrap();

    // Left by a process that had no key: gone before anything is encrypted.
    let mut plain = options(&data);
    plain.encryption = None;
    let e = Engine::open(plain).unwrap();
    drop(e.spill_area().query(1 << 20, 1 << 20).create().unwrap());
    e.close().unwrap();
    killed(1);
    let mut db = Db::open(options(&data));
    assert!(files().is_empty());
    assert_eq!(db.engine().open_report().tmp_files_removed, 1);

    let t = tenant("a");
    for n in 0..2 {
        db.write(&t, n, &[999]);
        db.engine().flush().unwrap();
    }
    let query = |db: &Db| db.engine().spill_area().query(1 << 20, 1 << 20);
    let early = query(&db);
    let old = early.create().unwrap();
    old.append(b"groups").unwrap();
    // A query that outlives its engine; the next one takes its file.
    let mut straggler = None;
    assert!(!db.restart(|d| {
        straggler = Some(early.create().unwrap());
        rotate_data_keys(&[d], &*key()).unwrap();
    }));
    assert!(files().is_empty());
    assert_eq!(db.engine().open_report().tmp_files_removed, 2);

    // In use while everything is rewritten and copied.
    let running = query(&db);
    let f = running.create().unwrap();
    let at = f.append(b"more groups").unwrap();
    drop((old, straggler));
    let r = db.engine().rewrite_to_active_key(&mut |_| {}).unwrap();
    assert_eq!(r.segments_rewritten, 2);
    assert!(under_one_key(&data), "nothing is said of a spill file");
    let backup = dir.path().join("backup");
    db.engine().backup(&backup).unwrap();
    assert!(!backup.join("spill").exists());
    stratadb_storage::verify_backup(&backup, Some(&*key())).unwrap();
    assert_eq!(files().len(), 1);
    assert_eq!(f.read(at).unwrap(), b"more groups");
    drop(f);
    assert!(files().is_empty());

    // A file nobody can say a data key of does not keep the old one.
    assert!(!db.restart(|d| {
        killed(2);
        let r = remove_unused_data_keys(d, &*key()).unwrap();
        assert_eq!((r.removed.len(), r.kept.len()), (1, 0), "{r:?}");
        assert!(left(2).exists(), "not its business");
    }));
    assert!(files().is_empty());
    // Nothing relies on them, so the start is as quick as without, and clean.
    assert!(db.restart(|_| killed(3)));
    assert!(files().is_empty());
    assert_eq!(db.engine().open_report().tmp_files_removed, 1);
    assert_eq!(db.rows(&t), 2);
    db.known(&[(&t, 0), (&t, 1)]);
}

/// Every file of the directory is under the active data key.
fn under_one_key(dir: &Path) -> bool {
    let files = files_by_key(dir).unwrap();
    let newest = files.iter().map(|f| f.key).max();
    files.iter().all(|f| Some(f.key) == newest) && matches!(newest, Some(FileKey::DataKey(_)))
}

/// Nothing that must go on waits for memory of the background region: not a
/// flush, not dropping expired segments, not a rewrite under a new key. What
/// a request holds of the ingest region passes to the memtable, and a flush
/// gives all of it back.
#[test]
fn full_memory_regions_stop_neither_flushes_nor_key_rewrites() {
    let dir = tempfile::tempdir().unwrap();
    let process = MemoryTracker::root("process", 0);
    let (ingest, background) = (
        process.child("ingest", 1 << 20),
        process.child("background", 4 << 20),
    );
    let mut o = options(dir.path());
    o.memory = Some(Arc::clone(&ingest));
    o.background_memory = Some(Arc::clone(&background));
    let mut db = Db::open(o);
    // Whatever asks for more is refused from now on.
    let others = Reservation::new(&background, 4 << 20, Duration::ZERO).unwrap();
    let t = tenant("a");
    for (n, hours) in [&[1_i64][..], &[2], &[3, 999], &[999]].iter().enumerate() {
        db.write(&t, n as u64, hours);
        db.engine().flush().unwrap();
        assert_eq!(ingest.used(), 0, "a flush gives the memory back");
        assert_eq!(background.used(), others.bytes());
    }
    let e = db.engine();
    assert!(e.compact().unwrap().deferred_for_memory > 0);
    e.set_retention(&t, Some(POLICY)).unwrap();
    let r = e.enforce_retention(NOW_MS).unwrap();
    assert_eq!((r.segments_dropped, r.deferred_for_memory), (2, 1), "{r:?}");

    let rotate = |d: &Path| {
        rotate_data_keys(&[d], &*key()).unwrap();
    };
    db.restart(rotate);
    db.write(&t, 4, &[999]);
    assert!(!under_one_key(dir.path()));
    let r = db.engine().rewrite_to_active_key(&mut |_| {}).unwrap();
    assert_eq!(r.segments_rewritten, 2);
    assert!(under_one_key(dir.path()));
    assert_eq!((ingest.used(), background.used()), (0, others.bytes()));

    // A request's own reservation, from mapping to memtable to flush.
    let e = db.engine();
    let mut held = e.ingest_budget();
    held.hold_body(1000).unwrap();
    assert!(held.hold(100_000).unwrap() >= 100_000);
    assert!(ingest.used() >= 101_000);
    let ev = Event::new(t.clone(), 1, 1);
    let held = held.into_reservation();
    e.write_batch_reserved(&t, vec![ev], None, held).unwrap();
    assert_eq!(ingest.used(), e.stats().active_bytes as u64);
    e.flush().unwrap();
    assert_eq!(ingest.used(), 0);

    // With room again, what was put off is done, and nothing is lost.
    drop(others);
    let r = db.engine().enforce_retention(NOW_MS).unwrap();
    assert_eq!(
        (r.segments_rewritten, r.deferred_for_memory),
        (1, 0),
        "{r:?}"
    );
    assert_eq!(db.rows(&t), 3);
    assert_eq!(background.used(), 0);
    db.restart(|_| ());
    db.known(&[(&t, 2), (&t, 3), (&t, 4)]);
}
