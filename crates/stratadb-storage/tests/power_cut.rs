//! Power cuts while everything runs at once (spec §26.5).
//!
//! Four writers of two tenants (two with idempotency keys), flushes, merges,
//! retention, backups, a reader and queries with temporary files (ADR-0066)
//! work on one engine from their own threads
//! while `stratadb_common::simfs::journal` records every write, fsync, rename
//! and removal in order. Then the engine is closed, and the same goes on in the
//! next one: after a clean start, which leaves out fsyncs (ADR-0072), or with a
//! new data key, to which everything is rewritten meanwhile before the old key
//! is removed (ADR-0070). Every second seed has small memory regions, so that
//! merges are put off and writes wait for flushes (ADR-0071, ADR-0073).
//!
//! The power is then cut after any step of the record:
//! what an fsync covered is on the disk, everything else is kept, lost or torn
//! ([`Survival`]). Each such disk is recovered by the real engine, and compared
//! with what the threads knew at that step ([`Expect`]):
//!
//! 1. the engine opens, sets no file aside, and finds every row as written;
//! 2. an acknowledged batch is there whole, once, under its sequence number
//!    (with `async`: a batch that a completed flush, WAL sync or backup
//!    covers); so is a batch a reader saw (not with `async`);
//! 3. a batch without an acknowledgement is there whole or not at all, and no
//!    sequence number below the last one is missing without a reason;
//! 4. rows that retention deleted stay deleted, rows it must not touch are
//!    there, and the retention policy is the one set;
//! 5. a published backup is complete, and restores to what it had to hold; an
//!    unfinished one is not taken for a backup and does not block the next;
//! 6. a second recovery finds the same and has nothing left to clean up;
//! 7. a retry with an idempotency key gets the original receipt, and new
//!    writes, a flush, a merge, retention, a rewrite under a new data key and
//!    more restarts work.
//!
//! Then the workload goes on from one of these disks, or from a process killed
//! at some step (whose unsynced writes the power cut can still take), and the
//! power is cut again.
//!
//! `STRATADB_POWER_CUT_SECONDS=<n>` makes each test go on with new seeds for
//! that long, `STRATADB_CRASH_SEED=<n>` starts at another seed. A failure
//! prints the seed, the step and the disk's choices, and keeps the disk it
//! happened on. The seed fixes the workload and the cuts, not how the threads
//! interleave: rerunning it is a new attempt, the kept disk is the exact case.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::{Duration, Instant};

use stratadb_common::memory::MemoryTracker;
use stratadb_common::simfs::journal::{self, Disk, Log, Recorder, Survival};
use stratadb_common::TenantId;
use stratadb_crypto::{KeyProvider, SecretKey, StaticKeyProvider};
use stratadb_schema::{Event, Value};
use stratadb_storage::{
    read_backup_manifest, remove_unused_data_keys, restore_backup, rotate_data_keys, verify_backup,
    Durability, Engine, EngineOptions, IdempotencyKey, RetentionPolicy, WriteReceipt,
};

// ---------------------------------------------------------------------------
// The workload: what writer `w` sends as its batch `b`

/// (writer, batch).
type Id = (usize, u64);
/// Batches in a database and their sequence numbers.
type Found = BTreeMap<Id, u64>;

const WRITERS: usize = 4;
/// Retention runs as of this time and keeps a day.
const NOW_MS: i64 = 1_795_170_600_000;
const HOUR_MS: i64 = 3_600_000;
const POLICY: RetentionPolicy = RetentionPolicy {
    max_age_ms: 24 * HOUR_MS,
    hold: false,
};

/// Tenant 0 has a retention policy, tenant 1 none.
fn tenant(t: usize) -> TenantId {
    TenantId::new(["expiring", "kept"][t]).unwrap()
}

fn tenant_of(w: usize) -> usize {
    w % 2
}

fn keyed(w: usize) -> bool {
    w < 2
}

/// Both tenants write old rows; only one of them lets them expire.
fn old(b: u64) -> bool {
    b.is_multiple_of(3)
}

fn expires((w, b): Id) -> bool {
    tenant_of(w) == 0 && old(b)
}

fn batch((w, b): Id) -> Vec<Event> {
    let age = if old(b) { 48 * HOUR_MS } else { HOUR_MS };
    (0..1 + (w as u64 + b) % 4)
        .map(|k| {
            let row = (w as u64) << 32 | b << 8 | k;
            let t = (NOW_MS - age) * 1_000_000 + row as i64;
            let mut e = Event::new(tenant(tenant_of(w)), t, t);
            e.event_id = Some(format!("{w}.{b}.{k}"));
            // Up to three sectors, and different in each.
            let mut rng = Rng(row);
            let words = rng.below(100);
            let text: Vec<String> = (0..words)
                .map(|_| format!("{:x}", rng.next() >> 8))
                .collect();
            e.body = Some(Value::from(text.join(" ")));
            e
        })
        .collect()
}

fn key((w, b): Id) -> Option<IdempotencyKey> {
    // Both tenants use the same names for different content.
    keyed(w).then(|| IdempotencyKey::new(format!("batch-{b}"), [w as u8; 32]).unwrap())
}

fn write(e: &Engine, id: Id) -> Result<WriteReceipt, String> {
    let r = e
        .write_batch_idempotent(&tenant(tenant_of(id.0)), batch(id), key(id))
        .map_err(|err| format!("writing batch {id:?} failed: {err}"))?;
    if r.accepted != batch(id).len() {
        return Err(format!("batch {id:?}: {r:?}"));
    }
    Ok(r)
}

#[derive(Debug, Clone, Copy)]
struct Config {
    seed: u64,
    durability: Durability,
    encrypted: bool,
    wal_version: u16,
}

impl Config {
    fn key(&self) -> Option<Arc<dyn KeyProvider>> {
        self.encrypted.then(|| {
            Arc::new(StaticKeyProvider(SecretKey::from_bytes([42; 32]))) as Arc<dyn KeyProvider>
        })
    }

    fn opts(&self, dir: &Path) -> EngineOptions {
        let mut o = EngineOptions::new(dir);
        o.encryption = self.key();
        o.wal.durability = self.durability;
        o.wal.format_version = self.wal_version;
        o.wal.segment_max_bytes = 4096 << (self.seed % 3);
        o.background = false;
        o.memtable_max_rows = 30; // a flush by the background thread as often
        o.async_sync_interval = Duration::from_millis(10);
        o.compaction.min_inputs = 2;
        o.old_segments_lifetime = Duration::ZERO; // delete replaced files at once
        o.merge_max_write_bytes_per_sec = Some(0);
        o.flush_on_close = false;
        // A busy machine or a small volume must not refuse writes.
        o.write_stall_timeout = Duration::from_secs(100);
        o.disk_reserve_bytes = 0;
        o.disk_reserve_ratio = 0.0;
        if self.seed.is_multiple_of(2) {
            // A few batches fill the ingest region, and not every merge fits
            // the other one.
            let process = MemoryTracker::root("process", 0);
            o.memory = Some(process.child("ingest", 64 << 10));
            o.background_memory = Some(process.child("background", 1 << 20));
        }
        o
    }

    fn volatile(&self) -> bool {
        self.durability == Durability::Async
    }
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pause(&mut self, max_us: u64) {
        std::thread::sleep(Duration::from_micros(self.below(max_us)));
    }
}

// ---------------------------------------------------------------------------
// What the threads knew

/// Something a thread did, noted in the record of the disk.
#[derive(Debug, Clone)]
enum Mark {
    /// The engine opened and holds these batches.
    Opened {
        found: Found,
        last_seq: u64,
    },
    Writing(Id),
    Acked(Id, u64),
    /// A reader got these batches.
    Seen(Found),
    /// Thread `n` starts, or finished, a flush.
    Flushing(usize),
    Flushed(usize),
    Syncing,
    WalSynced,
    PolicySet,
    Retaining,
    /// Everything there was to delete is gone, or some of it was put off.
    Retained {
        all: bool,
    },
    BackingUp(String),
    BackedUp(String),
}

#[derive(Debug, Clone, Default)]
struct Batch {
    seq: Option<u64>,
    /// Its place in the order of acknowledgements.
    ack: Option<usize>,
    durable: bool,
    /// Retention may have deleted it.
    may_be_gone: bool,
}

#[derive(Debug, Clone, Default)]
struct Backup {
    /// Must be in it.
    holds: Found,
    /// Acknowledgements before it started.
    acks: usize,
    done: bool,
}

/// What must be found after a power cut.
#[derive(Debug, Clone, Default)]
struct Expect {
    volatile: bool,
    /// Every batch that can be there.
    batches: BTreeMap<Id, Batch>,
    /// The batch each writer sends next.
    next: [u64; WRITERS],
    /// Sequence numbers in no use although later ones are.
    holes: BTreeSet<u64>,
    acks: usize,
    /// Flushes in progress: acknowledgements before they started.
    flushing: BTreeMap<usize, usize>,
    syncing: usize,
    /// Acknowledged batches up to here are in segments.
    flushed: usize,
    /// Retention in progress: `flushed` when it started.
    retaining: Option<usize>,
    policy: bool,
    backups: BTreeMap<String, Backup>,
}

impl Expect {
    fn apply(&mut self, m: &Mark) {
        match m {
            Mark::Opened { found, last_seq } => {
                self.acks += 1;
                self.flushing.clear();
                self.retaining = None;
                self.backups.retain(|_, b| b.done);
                let last = found.values().max().copied().unwrap_or(0).max(*last_seq);
                let used: BTreeSet<u64> = found.values().copied().collect();
                self.holes = (1..=last).filter(|s| !used.contains(s)).collect();
                self.batches = (found.iter())
                    .map(|(id, seq)| {
                        let b = Batch {
                            seq: Some(*seq),
                            ack: Some(self.acks),
                            durable: true,
                            may_be_gone: false,
                        };
                        (*id, b)
                    })
                    .collect();
            }
            Mark::Writing(id) => {
                self.next[id.0] = id.1 + 1;
                let b = self.batches.entry(*id).or_default();
                b.may_be_gone = expires(*id) && self.retaining.is_some();
            }
            Mark::Acked(id, seq) => {
                self.acks += 1;
                self.holes.remove(seq);
                let b = self.batches.get_mut(id).unwrap();
                b.seq = Some(*seq);
                b.ack = Some(self.acks);
                b.durable |= !self.volatile;
            }
            Mark::Seen(found) => {
                for (id, seq) in found {
                    // Retention may have finished since.
                    if let Some(b) = self.batches.get_mut(id) {
                        b.seq = Some(*seq);
                        b.durable |= !self.volatile;
                    }
                }
            }
            Mark::Flushing(n) => {
                self.flushing.insert(*n, self.acks);
            }
            Mark::Flushed(n) => {
                let acks = self.flushing.remove(n).unwrap();
                self.flushed = self.flushed.max(acks);
                self.covered(acks);
            }
            Mark::Syncing => self.syncing = self.acks,
            Mark::WalSynced => self.covered(self.syncing),
            Mark::PolicySet => self.policy = true,
            Mark::Retaining => {
                self.retaining = Some(self.flushed);
                for (id, b) in &mut self.batches {
                    b.may_be_gone |= expires(*id);
                }
            }
            Mark::Retained { all: false } => self.retaining = None,
            Mark::Retained { all: true } => {
                let flushed = self.retaining.take().unwrap();
                let holes = &mut self.holes;
                self.batches.retain(|id, b| {
                    let gone = expires(*id) && b.ack.is_some_and(|a| a <= flushed);
                    holes.extend(b.seq.filter(|_| gone));
                    !gone
                });
            }
            Mark::BackingUp(name) => {
                let holds = (self.batches.iter())
                    .filter(|(id, b)| b.ack.is_some() && !expires(**id))
                    .map(|(id, b)| (*id, b.seq.unwrap()))
                    .collect();
                let b = Backup {
                    holds,
                    acks: self.acks,
                    done: false,
                };
                self.backups.insert(name.clone(), b);
            }
            Mark::BackedUp(name) => {
                let b = self.backups.get_mut(name).unwrap();
                b.done = true;
                let acks = b.acks;
                self.flushed = self.flushed.max(acks);
                self.covered(acks);
            }
        }
    }

    fn covered(&mut self, acks: usize) {
        for b in self.batches.values_mut() {
            b.durable |= b.ack.is_some_and(|a| a <= acks);
        }
    }

    /// `found` is what a recovery may find now.
    fn check(&self, found: &Found) -> Result<(), String> {
        for (id, seq) in found {
            match self.batches.get(id) {
                None => {
                    return Err(format!(
                        "batch {id:?} (seq {seq}) is back: it was deleted by retention, lost \
                         in an earlier crash, or not written yet"
                    ))
                }
                Some(Batch { seq: Some(s), .. }) if s != seq => {
                    return Err(format!("batch {id:?} has seq {seq}, but {s} was reported"))
                }
                Some(_) => {}
            }
        }
        let missing = |id: &Id| !found.contains_key(id);
        for (id, b) in &self.batches {
            if b.durable && !b.may_be_gone && missing(id) {
                return Err(format!("batch {id:?} is lost: {b:?}"));
            }
        }
        let used: BTreeSet<u64> = found.values().copied().collect();
        if used.len() < found.len() {
            return Err(format!("two batches have one sequence number: {found:?}"));
        }
        let gone: BTreeSet<u64> = (self.batches.values())
            .filter(|b| b.may_be_gone)
            .filter_map(|b| b.seq)
            .collect();
        let unexplained: Vec<u64> = (1..used.last().copied().unwrap_or(0))
            .filter(|s| !used.contains(s) && !self.holes.contains(s) && !gone.contains(s))
            .collect();
        let unknown = (self.batches.iter())
            .filter(|(id, b)| b.may_be_gone && b.seq.is_none() && missing(id))
            .count();
        if unexplained.len() > unknown {
            return Err(format!(
                "nothing has the sequence numbers {unexplained:?}, but later ones exist"
            ));
        }
        Ok(())
    }
}

/// The batches a tenant has, after checking that each is whole, unaltered,
/// there once, and in the order its writer sent it.
fn rows_of(e: &Engine, t: usize, hold_us: u64) -> Result<Found, String> {
    let snapshot = e.snapshot(&tenant(t));
    std::thread::sleep(Duration::from_micros(hold_us));
    let mut rows: BTreeMap<Id, Vec<(u64, u32, Event)>> = BTreeMap::new();
    for (seq, idx, ev) in snapshot
        .scan_all()
        .map_err(|err| format!("scan failed: {err}"))?
    {
        let id: Vec<u64> = (ev.event_id.iter())
            .flat_map(|id| id.split('.'))
            .filter_map(|n| n.parse().ok())
            .collect();
        let [w, b, _] = id[..] else {
            return Err(format!("unknown row: {ev:?}"));
        };
        rows.entry((w as usize, b))
            .or_default()
            .push((seq, idx, ev));
    }
    let mut found = Found::new();
    for (id, mut got) in rows {
        got.sort_unstable_by_key(|r| (r.0, r.1));
        let seq = got[0].0;
        let sent = batch(id).into_iter().enumerate();
        let whole = got == sent.map(|(k, ev)| (seq, k as u32, ev)).collect::<Vec<_>>();
        if !whole || tenant_of(id.0) != t {
            let got: Vec<_> = got.iter().map(|r| (r.0, r.1, &r.2.event_id)).collect();
            return Err(format!(
                "tenant {t}: batch {id:?} is not there whole, unaltered and once: {got:?}"
            ));
        }
        let before = (found.range((id.0, 0)..id)).next_back();
        if before.is_some_and(|(_, s)| *s >= seq) {
            return Err(format!("batch {id:?} (seq {seq}) is before {before:?}"));
        }
        found.insert(id, seq);
    }
    Ok(found)
}

fn audit(e: &Engine) -> Result<Found, String> {
    let mut found = rows_of(e, 0, 0)?;
    found.extend(rows_of(e, 1, 0)?);
    Ok(found)
}

// ---------------------------------------------------------------------------
// One recording

/// What the threads share.
struct Live<'a> {
    e: &'a Engine,
    recorder: &'a Recorder,
    log: &'a Mutex<(Vec<Mark>, Expect)>,
    /// Let retention drop a whole segment before the threads start: whether
    /// they leave it one is a matter of luck.
    drop_first: bool,
}

impl Live<'_> {
    fn note(&self, m: Mark) {
        let mut log = self.log.lock().unwrap();
        log.1.apply(&m);
        self.recorder.mark(log.0.len() as u64);
        log.0.push(m);
    }

    fn expect(&self) -> Expect {
        self.log.lock().unwrap().1.clone()
    }

    /// Batches from `first` on, one after the other.
    fn write_all(&self, w: usize, first: u64, n: u64, mut rng: Rng) {
        for b in first..first + n {
            let id = (w, b);
            self.note(Mark::Writing(id));
            let r = write(self.e, id).unwrap();
            assert!(!r.duplicate, "{id:?}: {r:?}");
            self.note(Mark::Acked(id, r.commit_seq));
            rng.pause(2_000);
        }
    }

    fn flush(&self, thread: usize) {
        self.note(Mark::Flushing(thread));
        self.e.flush().unwrap();
        self.note(Mark::Flushed(thread));
    }

    /// Merges and retention.
    fn maintain(&self, stop: &AtomicBool, mut rng: Rng) {
        if !self.expect().policy {
            rng.pause(3_000);
            self.e.set_retention(&tenant(0), Some(POLICY)).unwrap();
            self.note(Mark::PolicySet);
        }
        while !stop.load(Ordering::SeqCst) {
            if rng.below(3) > 0 {
                self.e.compact().unwrap();
            } else {
                self.retain();
            }
            rng.pause(4_000);
        }
    }

    fn retain(&self) {
        self.note(Mark::Retaining);
        let r = self.e.enforce_retention(NOW_MS).unwrap();
        assert_eq!(r.failed, 0, "{r:?}");
        let all = !r.paused && r.deferred_for_memory == 0;
        self.note(Mark::Retained { all });
    }

    /// The first batch of every writer is old: retention drops the segment of
    /// one tenant whole, and nothing of the other's.
    fn drop_first_batches(&self, rng: &mut Rng) {
        self.e.set_retention(&tenant(0), Some(POLICY)).unwrap();
        self.note(Mark::PolicySet);
        for w in 0..WRITERS {
            self.write_all(w, 0, 1, Rng(rng.next()));
        }
        self.flush(0);
        self.retain();
        assert!(self.e.stats().maintenance.segments_dropped > 0);
    }

    fn back_up(&self, root: &Path, name: &str, into_empty_dir: bool, mut rng: Rng) {
        rng.pause(20_000);
        let dest = root.join("backups").join(name);
        if into_empty_dir {
            stratadb_common::fsutil::create_dir_durable(&dest).unwrap();
        }
        self.note(Mark::BackingUp(name.to_owned()));
        self.e.backup(&dest).unwrap();
        self.note(Mark::BackedUp(name.to_owned()));
    }

    /// Queries that continue on disk (ADR-0066). Seldom, or most cuts would
    /// be in their files.
    fn spill(&self, stop: &AtomicBool, mut rng: Rng) {
        while !stop.load(Ordering::SeqCst) {
            let q = self.e.spill_area().query(1 << 20, 1 << 20);
            let files = [q.create().unwrap(), q.create().unwrap()];
            let blocks: Vec<_> = (0..1 + rng.below(3))
                .map(|i| {
                    let block = vec![i as u8; 1 + rng.below(6_000) as usize];
                    let f = &files[i as usize % 2];
                    (f, f.append(&block).unwrap(), block)
                })
                .collect();
            rng.pause(10_000);
            for (f, at, block) in blocks {
                assert_eq!(f.read(at).unwrap(), block);
            }
            drop(files);
            rng.pause(40_000);
        }
    }

    /// Everything acknowledged is visible, and stays so.
    fn read(&self, stop: &AtomicBool, mut rng: Rng) {
        while !stop.load(Ordering::SeqCst) {
            let t = rng.below(2) as usize;
            let before = self.expect();
            let hold = rng.below(3_000);
            let found = rows_of(self.e, t, hold).unwrap();
            let after = self.expect();
            for (id, b) in before.batches.iter().filter(|(id, _)| tenant_of(id.0) == t) {
                let expired = after.batches.get(id).is_none_or(|b| b.may_be_gone);
                let seen = found.get(id);
                assert!(
                    b.ack.is_none() || expired || seen == b.seq.as_ref(),
                    "a reader finds batch {id:?} as {seen:?}: {b:?}"
                );
            }
            let news = found.into_iter().filter(|(id, _)| {
                let known = before.batches.get(id);
                known.is_none_or(|b| b.seq.is_none())
            });
            let news: Found = news.collect();
            if !news.is_empty() {
                self.note(Mark::Seen(news));
            }
            rng.pause(1_000);
        }
    }
}

/// Temporary files that recovery found and removed.
static LEFTOVERS: AtomicUsize = AtomicUsize::new(0);

/// A thread whose name shows in the record.
fn spawn<'scope>(
    s: &'scope Scope<'scope, '_>,
    name: &str,
    f: impl FnOnce() + Send + 'scope,
) -> ScopedJoinHandle<'scope, ()> {
    let b = std::thread::Builder::new().name(name.to_owned());
    b.spawn_scoped(s, f).unwrap()
}

/// What a recording did besides writing.
#[derive(Debug, Default, Clone, Copy)]
struct Work {
    batches: u64,
    flushes: u64,
    merges: u64,
    /// Merges put off for memory, and writes that waited for it.
    deferred: u64,
    stalls: u64,
    expired_rows: u64,
    /// Segments that retention dropped whole.
    dropped: u64,
    backups: usize,
    /// Starts after a clean shutdown.
    clean: usize,
    /// Segments rewritten under a new data key, and keys removed after that.
    rewritten: usize,
    keys_removed: usize,
}

impl Work {
    fn add(&mut self, o: Work) {
        self.batches += o.batches;
        self.flushes += o.flushes;
        self.merges += o.merges;
        self.deferred += o.deferred;
        self.stalls += o.stalls;
        self.expired_rows += o.expired_rows;
        self.dropped += o.dropped;
        self.backups += o.backups;
        self.clean += o.clean;
        self.rewritten += o.rewritten;
        self.keys_removed += o.keys_removed;
    }
}

/// Everything at once on the database in `root`, which holds what `expect`
/// says, by one engine after the other: `n` more batches of each writer, then
/// half as many.
fn run(
    root: &Path,
    c: &Config,
    generation: usize,
    recorder: &Recorder,
    expect: &Expect,
    n: u64,
) -> Result<(Vec<Mark>, Work), String> {
    let mut rng = Rng(c.seed.wrapping_mul(1_000).wrapping_add(generation as u64));
    let data = root.join("data");
    let log = Mutex::new((Vec::new(), expect.clone()));
    let mut work = Work::default();
    let mut closed: Option<Found> = None;
    let mut rotated = false;
    for (shift, n) in [n, n / 2].into_iter().enumerate() {
        let mut o = c.opts(&data);
        // Half the engines flush and merge from the background thread, too.
        o.background = rng.below(2) == 0;
        let e = Engine::open(o).map_err(|err| format!("open failed: {err}"))?;
        // A rotation takes the directory's lock, and with it the mark.
        let clean = e.open_report().clean;
        if clean != (closed.is_some() && !rotated) {
            return Err(format!("engine {shift}: clean is {clean}"));
        }
        work.clean += usize::from(clean);
        let live = Live {
            e: &e,
            recorder,
            log: &log,
            drop_first: generation == 0 && shift == 0 && c.wal_version == 3,
        };
        let name = format!("{generation}-{shift}");
        let at_open = live.work(root, &name, n, rotated, &mut rng, &mut work)?;
        if closed.is_some_and(|before| before != at_open) {
            return Err("a clean restart changed the data".into());
        }
        closed = Some(audit(&e)?);
        e.close().map_err(|err| format!("close failed: {err}"))?;
        let Some(key) = c.key() else { continue };
        let failed = |what: &'static str| move |err| format!("{what} failed: {err}");
        if rotated {
            let keys =
                remove_unused_data_keys(&data, &*key).map_err(failed("removing data keys"))?;
            if !keys.kept.is_empty() {
                return Err(format!("the rewrite left files under an old key: {keys:?}"));
            }
            work.keys_removed += keys.removed.len();
        } else if shift == 0 && rng.below(3) > 0 {
            rotate_data_keys(&[&data], &*key).map_err(failed("a new data key"))?;
            rotated = true;
        }
    }
    Ok((log.into_inner().unwrap().0, work))
}

impl Live<'_> {
    /// Start all threads and wait for them. Returns what the engine held when
    /// it opened.
    fn work(
        &self,
        root: &Path,
        name: &str,
        n: u64,
        rewrite: bool,
        rng: &mut Rng,
        done: &mut Work,
    ) -> Result<Found, String> {
        let e = self.e;
        let expect = self.expect();
        let at_open = audit(e)?;
        expect.check(&at_open)?;
        // Each writer goes on. With a key, it sends a batch again that got no
        // answer (unless retention may have deleted it, but not the key).
        let mut next: Vec<u64> = (expect.next.iter().enumerate())
            .map(|(w, &next)| {
                let last = (w, next.saturating_sub(1));
                let lost = expect.batches.get(&last).is_some_and(|b| {
                    keyed(w) && b.ack.is_none() && !b.may_be_gone && !at_open.contains_key(&last)
                });
                next - u64::from(lost)
            })
            .collect();
        self.note(Mark::Opened {
            found: at_open.clone(),
            last_seq: e.stats().wal.last_seq,
        });
        if self.drop_first {
            self.drop_first_batches(rng);
            next = vec![1; WRITERS];
        }
        let (writers_done, others_done) = (AtomicBool::new(false), AtomicBool::new(false));
        let rewritten = AtomicUsize::new(0);
        std::thread::scope(|s| {
            let mut seeded = || Rng(rng.next());
            let mut work = Vec::new();
            for (w, &first) in next.iter().enumerate() {
                let rng = seeded();
                let f = move || self.write_all(w, first, n, rng);
                work.push(spawn(s, &format!("writer {w}"), f));
            }
            for i in 0..2 {
                let (r, name) = (seeded(), format!("{name}-{i}"));
                let f = move || self.back_up(root, &name, i == 1, r);
                work.push(spawn(s, "backup", f));
            }
            if rewrite {
                let (mut r, rewritten) = (seeded(), &rewritten);
                let f = move || {
                    r.pause(15_000);
                    let report = e.rewrite_to_active_key(&mut |_| {}).unwrap();
                    rewritten.store(report.segments_rewritten, Ordering::SeqCst);
                };
                work.push(spawn(s, "rewrite", f));
            }
            let mut others = Vec::new();
            let (r, stop) = (seeded(), &writers_done);
            others.push(spawn(s, "maintenance", move || self.maintain(stop, r)));
            let mut r = seeded();
            let flush = move || {
                while !stop.load(Ordering::SeqCst) {
                    r.pause(12_000);
                    if self.expect().volatile && r.below(2) == 0 {
                        self.note(Mark::Syncing);
                        self.e.sync_wal().unwrap();
                        self.note(Mark::WalSynced);
                    } else {
                        self.flush(0);
                    }
                }
            };
            others.push(spawn(s, "flush", flush));
            let r = seeded();
            others.push(spawn(s, "spill", move || self.spill(stop, r)));
            let (r, stop) = (seeded(), &others_done);
            let reader = spawn(s, "reader", move || self.read(stop, r));
            let mut results: Vec<_> = work.into_iter().map(|t| t.join()).collect();
            writers_done.store(true, Ordering::SeqCst);
            results.extend(others.into_iter().map(|t| t.join()));
            others_done.store(true, Ordering::SeqCst);
            results.push(reader.join());
            if results.iter().any(Result::is_err) {
                return Err("a thread failed (its panic is above)".to_owned());
            }
            Ok(())
        })?;
        done.rewritten += rewritten.into_inner();
        self.expect().check(&audit(e)?)?;
        // Nobody reads the files replaced last any more: delete them.
        e.compact()
            .map_err(|err| format!("a merge failed: {err}"))?;
        let s = e.stats();
        done.add(Work {
            batches: s.batches_written,
            flushes: s.flushes,
            merges: s.compactions,
            deferred: s.maintenance.deferred_for_memory,
            stalls: s.write_stalls,
            expired_rows: s.retention_rows_deleted,
            dropped: s.maintenance.segments_dropped,
            backups: 2,
            ..Work::default()
        });
        Ok(at_open)
    }
}

// ---------------------------------------------------------------------------
// After the power cut

/// Recover the disk in `root` and compare it with `x`; `deep` also uses the
/// database and the backups.
fn examine(root: &Path, c: &Config, x: &Expect, deep: bool) -> Result<(), String> {
    let data = root.join("data");
    let open = || Engine::open(c.opts(&data)).map_err(|err| format!("open failed: {err}"));
    let mut e = open()?;
    let report = e.open_report().clone();
    if report.segments_quarantined > 0 {
        return Err(format!("recovery set segments aside: {report:?}"));
    }
    let left = e.spill_area().stats().leftovers_removed;
    LEFTOVERS.fetch_add(left as usize, Ordering::SeqCst);
    let found = audit(&e)?;
    x.check(&found)?;
    let policy = e.retention_policies().get(&tenant(0)).copied();
    if x.policy && policy != Some(POLICY) {
        return Err(format!("the retention policy is {policy:?}"));
    }
    drop(e);

    // Recovery is finished: another one changes nothing.
    e = open()?;
    let again = e.open_report().clone();
    if again.orphan_segments_removed + again.tmp_files_removed + again.obsolete_deleted > 0
        || again.wal.truncation.is_some()
        || again.wal.removed_tmp_files > 0
    {
        return Err(format!("the second recovery had work left: {again:?}"));
    }
    if audit(&e)? != found {
        return Err("a second recovery found other batches".into());
    }
    for (name, b) in &x.backups {
        let dest = root.join("backups").join(name);
        let published = dest.join("BACKUP").exists();
        if published {
            verify_backup(&dest, c.key().as_deref())
                .map_err(|err| format!("backup {name} is published but broken: {err}"))?;
        } else if b.done {
            return Err(format!("backup {name} is lost"));
        } else if dest.exists() && std::fs::read_dir(&dest).unwrap().next().is_some() {
            return Err(format!("backup {name} is there in part"));
        }
        let tmp = root.join("backups").join(format!("{name}.tmp"));
        if read_backup_manifest(&tmp).is_ok() {
            return Err(format!("the unfinished backup {name} looks complete"));
        }
    }
    if !deep {
        return Ok(());
    }

    let retry = |e: &Engine, stored: &Found| -> Result<(), String> {
        for (&id, &seq) in stored.iter().filter(|(id, _)| keyed(id.0)) {
            let r = write(e, id)?;
            if (r.duplicate, r.commit_seq) != (true, seq) {
                return Err(format!(
                    "batch {id:?} is seq {seq}, but its retry got {r:?}"
                ));
            }
        }
        Ok(())
    };
    retry(&e, &found)?;
    if c.seed.is_multiple_of(2) {
        // What recovery replayed may fill the small region, and this engine has
        // no thread that would flush when a write waits.
        e.flush()
            .map_err(|err| format!("the first flush failed: {err}"))?;
    }
    let mut stored = found;
    let mut last = e.stats().wal.last_seq;
    for w in 0..WRITERS {
        let id = (w, 1_000); // not old
        let r = write(&e, id)?;
        if r.duplicate || r.commit_seq != last + 1 {
            return Err(format!("a new batch after seq {last} got {r:?}"));
        }
        last = r.commit_seq;
        stored.insert(id, last);
    }
    let failed = |what: &'static str| move |err| format!("{what} failed after recovery: {err}");
    e.flush().map_err(failed("a flush"))?;
    e.compact().map_err(failed("a merge"))?;
    e.set_retention(&tenant(0), Some(POLICY))
        .map_err(failed("setting retention"))?;
    let r = e.enforce_retention(NOW_MS).map_err(failed("retention"))?;
    if r.deferred_for_memory > 0 {
        // Expired rows stay where their segment does not fit the region
        // (ADR-0071), until there is one that is large enough.
        let got = audit(&e)?;
        if !got.iter().all(|(id, seq)| stored.get(id) == Some(seq))
            || !stored.keys().all(|id| expires(*id) || got.contains_key(id))
        {
            return Err(format!(
                "retention for a part ({r:?}): {stored:?} -> {got:?}"
            ));
        }
        drop(e);
        let mut o = c.opts(&data);
        (o.memory, o.background_memory) = (None, None);
        e = Engine::open(o).map_err(failed("opening with more memory"))?;
        let r = e.enforce_retention(NOW_MS).map_err(failed("retention"))?;
        if r.segments_rewritten == 0 || r.deferred_for_memory > 0 {
            return Err(format!("retention with enough memory: {r:?}"));
        }
    }
    stored.retain(|id, _| !expires(*id));
    let got = audit(&e)?;
    if got != stored {
        return Err(format!(
            "a flush, a merge and retention ({r:?}) made {got:?} of {stored:?}"
        ));
    }
    e.verify().map_err(failed("verification"))?;
    for (name, b) in &x.backups {
        let dest = root.join("backups").join(name);
        let (mut holds, mut all) = (&b.holds, &x.batches);
        let new;
        if !dest.join("BACKUP").exists() {
            // The operator runs it again.
            e.backup(&dest).map_err(failed("a repeated backup"))?;
            new = stored
                .iter()
                .map(|(id, seq)| {
                    let seq = Some(*seq);
                    let b = Batch {
                        seq,
                        ..Batch::default()
                    };
                    (*id, b)
                })
                .collect();
            (holds, all) = (&stored, &new);
        }
        let target = root.join(format!("restored-{name}"));
        restore_backup(&dest, &target, c.key())
            .map_err(|err| format!("backup {name} does not restore: {err}"))?;
        let r = Engine::open(c.opts(&target)).map_err(|err| format!("restored: {err}"))?;
        let got = audit(&r).map_err(|why| format!("restored from {name}: {why}"))?;
        for (id, seq) in holds {
            if got.get(id) != Some(seq) {
                return Err(format!("backup {name} lacks batch {id:?} (seq {seq})"));
            }
        }
        for (id, seq) in &got {
            let known = all.get(id).and_then(|b| b.seq);
            if known.is_some_and(|s| s != *seq) {
                return Err(format!("backup {name} has {id:?} as {seq}, not {known:?}"));
            }
        }
    }
    e.close().map_err(failed("a clean shutdown"))?;
    if let Some(key) = c.key() {
        // Goes on where an interrupted rewrite or rotation stopped.
        rotate_data_keys(&[&data], &*key).map_err(failed("a new data key"))?;
        let e = open()?;
        e.rewrite_to_active_key(&mut |_| {})
            .map_err(failed("the rewrite under a new data key"))?;
        e.close().map_err(failed("a clean shutdown"))?;
        let keys =
            remove_unused_data_keys(&data, &*key).map_err(failed("removing old data keys"))?;
        if !keys.kept.is_empty() {
            return Err(format!("files are left under an old key: {keys:?}"));
        }
        open()?.close().map_err(failed("a clean shutdown"))?;
    }
    let e = open()?;
    if !e.open_report().clean {
        return Err("the start after a clean shutdown was not one".into());
    }
    if audit(&e)? != stored {
        return Err("another restart changed the data".into());
    }
    retry(&e, &stored)
}

/// One disk to examine.
struct Case {
    disk: Arc<Disk>,
    expect: Arc<Expect>,
    survival: Survival,
    deep: bool,
    /// For the report: the step and what happened just before.
    at: String,
}

#[derive(Debug, Default)]
struct Tally {
    recordings: usize,
    steps: usize,
    cuts: usize,
    disks: usize,
    used: usize,
    work: Work,
}

/// Cut the power at `cuts` steps of `log` and examine the disks that can be
/// left. Returns the disk and the expectation at step `go_on`.
fn cut(
    work: &Path,
    c: &Config,
    (log, marks): (&Log, &[Mark]),
    expect: &Expect,
    (cuts, go_on): (&BTreeSet<usize>, usize),
    tally: &mut Tally,
) -> (Disk, Expect) {
    let mut disk = log.start();
    let mut x = expect.clone();
    let mut rng = Rng(c.seed ^ log.len() as u64);
    let mut chosen = None;
    let failures = Mutex::new(Vec::new());
    let next_dir = AtomicUsize::new(0);
    std::thread::scope(|s| {
        // Bounded: the cases hold copies of the disk.
        let (send, receive) = mpsc::sync_channel::<Case>(4);
        let receive = Arc::new(Mutex::new(receive));
        for _ in 0..2 {
            let (receive, failures, next_dir) = (Arc::clone(&receive), &failures, &next_dir);
            s.spawn(move || loop {
                let Ok(case) = receive.lock().unwrap().recv() else {
                    return;
                };
                let dir = work.join(format!("disk-{}", next_dir.fetch_add(1, Ordering::SeqCst)));
                case.disk.materialize(case.survival, &dir).unwrap();
                let why = examine(&dir, c, &case.expect, case.deep);
                let _ = std::fs::remove_dir_all(&dir);
                if let Err(why) = why {
                    let mut failures = failures.lock().unwrap();
                    let mut line = format!("{:?} {}: {why}", case.survival, case.at);
                    if failures.is_empty() {
                        line += &format!("\n  (this disk is kept in {})", keep(&case).display());
                    }
                    failures.push(line);
                }
            });
        }
        for step in 0..=log.len() {
            if step > 0 {
                log.advance(&mut disk, step - 1);
                if let Some(m) = log.mark(step - 1) {
                    x.apply(&marks[m as usize]);
                }
            }
            if step == go_on {
                chosen = Some((disk.clone(), x.clone()));
            }
            if !cuts.contains(&step) {
                continue;
            }
            tally.cuts += 1;
            let before = (step.saturating_sub(3)..step).map(|i| log.describe(i));
            let at = format!("at step {step} ({})", before.collect::<Vec<_>>().join("; "));
            let (shared, expect) = (Arc::new(disk.clone()), Arc::new(x.clone()));
            let mut survivals = vec![Survival::Random(rng.next()), Survival::Random(rng.next())];
            survivals.push(match rng.below(4) {
                0 => Survival::All,
                _ => Survival::Synced,
            });
            for survival in survivals {
                tally.disks += 1;
                let deep = tally.disks.is_multiple_of(9);
                tally.used += usize::from(deep);
                let case = Case {
                    disk: Arc::clone(&shared),
                    expect: Arc::clone(&expect),
                    survival,
                    deep,
                    at: at.clone(),
                };
                send.send(case).unwrap();
            }
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(
        failures.is_empty(),
        "STRATADB_CRASH_SEED={}, {c:?}: {} disks violate the invariants; first 10:\n{}",
        c.seed,
        failures.len(),
        failures[..failures.len().min(10)].join("\n")
    );
    chosen.unwrap()
}

/// Leave the disk of a failure for a closer look.
fn keep(case: &Case) -> PathBuf {
    let dir = tempfile::Builder::new()
        .prefix("strata-power-cut-")
        .tempdir();
    let dir = dir.unwrap().keep();
    case.disk.materialize(case.survival, &dir).unwrap();
    dir
}

/// A step of the record: half of the time just after one that `matters`, else
/// anywhere.
fn choose_step(log: &Log, matters: impl Fn(usize) -> bool, rng: &mut Rng) -> usize {
    let anywhere = rng.below(log.len() as u64 + 1) as usize;
    if rng.below(2) == 0 {
        return anywhere;
    }
    let back = (0..anywhere).rev().find(|i| matters(*i));
    back.map_or(anywhere, |i| i + 1)
}

/// Three recordings, each going on from a disk of the one before.
fn simulate(c: &Config, cuts: usize, tally: &mut Tally) {
    let work = tempfile::tempdir().unwrap();
    let mut rng = Rng(c.seed);
    let sync_delay = Duration::from_micros(200 + rng.below(1_500));
    let mut from: Option<(Disk, Expect)> = None;
    for generation in 0..3 {
        let root = work.path().join(format!("recorded-{generation}"));
        let mut expect = Expect {
            volatile: c.volatile(),
            ..Expect::default()
        };
        let mut how = "new".to_owned();
        let recorder = match from.take() {
            None => {
                std::fs::create_dir(&root).unwrap();
                Recorder::start(&root, sync_delay).unwrap()
            }
            Some((disk, x)) => {
                expect = x;
                if rng.below(2) == 0 {
                    how = "after a process crash".to_owned();
                    disk.resume(&root, sync_delay).unwrap()
                } else {
                    let survival = Survival::Random(rng.next());
                    how = format!("after a power cut, {survival:?}");
                    disk.materialize(survival, &root).unwrap();
                    Recorder::start(&root, sync_delay).unwrap()
                }
            }
        };
        let batches = 6 + rng.below(12);
        let (marks, did) =
            run(&root, c, generation, &recorder, &expect, batches).unwrap_or_else(|why| {
                panic!(
                    "STRATADB_CRASH_SEED={}, {c:?}, recording {generation} ({how}): {why}",
                    c.seed
                )
            });
        let missed = recorder.missed().unwrap();
        assert!(missed.is_empty(), "changed behind the recorder: {missed:?}");
        let log = recorder.stop();
        std::fs::remove_dir_all(&root).unwrap();
        tally.recordings += 1;
        tally.steps += log.len();
        tally.work.add(did);
        let mut points = BTreeSet::from([log.len()]);
        points.extend((0..cuts).map(|_| choose_step(&log, |i| log.is_transition(i), &mut rng)));
        if generation > 0 {
            // Recovery is short, and acts on what the crash left un-synced; what
            // it found counts from the moment it is done.
            let opened = (0..log.len()).find(|i| log.mark(*i).is_some());
            let end = (opened.unwrap_or(0) + 4).min(log.len());
            points.extend((0..cuts / 3).map(|_| rng.below(end as u64 + 1) as usize));
        }
        let go_on = choose_step(&log, |i| log.changes_names(i), &mut rng);
        from = Some(cut(
            work.path(),
            c,
            (&log, &marks),
            &expect,
            (&points, go_on),
            tally,
        ));
    }
}

/// Call before anything else. What is set stays for the whole process.
fn prepare() {
    journal::skip_os_syncs();
    // A run opens many thousand files. The engine's cache would keep half of
    // the process limit open, which may be most of what the machine has.
    // An error means that another test here was first.
    let _ = stratadb_common::io::configure_max_open_files(256);
}

/// A process killed between creating or renaming something and the fsync of the
/// directory leaves a name that power loss can still take. Whatever the next
/// process acknowledges must not be lost with it, nor what the one after that
/// does: it starts after a clean shutdown, and fsyncs less (ADR-0072).
#[test]
fn names_left_by_a_killed_process() {
    killed_processes(false);
}

/// The same with a new data key between the two (ADR-0070).
#[test]
fn names_left_by_a_killed_process_with_encryption() {
    killed_processes(true);
}

fn killed_processes(encrypted: bool) {
    prepare();
    let c = Config {
        seed: 1,
        durability: Durability::Sync,
        encrypted,
        wal_version: 3,
    };
    // Every directory is new, and in a new one that nothing else is put into:
    // the fsync for a neighbour would cover its name.
    let process = |root: &Path, b: u64| {
        let data = root.join("srv/data");
        let e = Engine::open(c.opts(&data)).unwrap();
        let send = |e: &Engine, b| {
            for w in 0..WRITERS {
                write(e, (w, b)).unwrap();
            }
            audit(e).unwrap()
        };
        let flushed = send(&e, b);
        let backup = root.join(format!("b/backups/{b}"));
        e.backup(&backup).unwrap();
        restore_backup(&backup, &root.join(format!("r/restored/{b}")), c.key()).unwrap();
        // The backup flushed the first batches; these stay in the WAL.
        send(&e, b + 1);
        e.close().unwrap();
        if let Some(key) = c.key() {
            rotate_data_keys(&[&data], &*key).unwrap();
        }
        let e = Engine::open(c.opts(&data)).unwrap();
        assert_eq!(e.open_report().clean, !encrypted);
        (flushed, send(&e, b + 2))
    };
    let work = tempfile::tempdir().unwrap();
    let first = work.path().join("first");
    std::fs::create_dir(&first).unwrap();
    let recorder = Recorder::start(&first, Duration::ZERO).unwrap();
    process(&first, 1);
    let log = recorder.stop();
    let mut disk = log.start();
    let mut lost = Vec::new();
    let mut kills = 0;
    for step in 0..log.len() {
        log.advance(&mut disk, step);
        if !log.changes_names(step) {
            continue;
        }
        kills += 1;
        let root = work.path().join(format!("killed-{step}"));
        let recorder = disk.resume(&root, Duration::ZERO).unwrap();
        let (flushed, all) = process(&root, 4);
        let after = recorder.stop();
        let mut cut = after.start();
        (0..after.len()).for_each(|i| after.advance(&mut cut, i));
        let left = work.path().join(format!("cut-{step}"));
        cut.materialize(Survival::Synced, &left).unwrap();
        let killed = log.describe(step).replace(&first.display().to_string(), "");
        for (dir, found) in [("srv/data", all), ("r/restored/4", flushed)] {
            let there = Engine::open(c.opts(&left.join(dir))).map(|e| audit(&e).unwrap());
            if there.as_ref().ok() != Some(&found) {
                lost.push(format!("{dir}, killed after {killed}: {there:?}"));
            }
        }
        if let Err(why) = verify_backup(&left.join("b/backups/4"), c.key().as_deref()) {
            lost.push(format!("b/backups/4, killed after {killed}: {why}"));
        }
    }
    assert!(kills > 30, "{kills} names changed");
    assert!(lost.is_empty(), "lost:\n{}", lost.join("\n"));
}

/// A clean shutdown vouches for the whole directory (ADR-0072), so each way to
/// change all of it must have left it durable: the power is cut at any step
/// after the operation, through the next, quick start and what it writes.
#[test]
fn a_clean_start_after_everything_was_changed() {
    prepare();
    let c = Config {
        seed: 1,
        durability: Durability::Sync,
        encrypted: true,
        wal_version: 3,
    };
    let key = c.key().unwrap();
    type Operation<'a> = &'a dyn Fn(&Path, Engine) -> Engine;
    let open = |data: &Path| Engine::open(c.opts(data)).unwrap();
    let rotated = |data: &Path, e: Engine| {
        e.close().unwrap();
        rotate_data_keys(&[data], &*key).unwrap();
        open(data)
    };
    let retention = |_: &Path, e: Engine| {
        e.set_retention(&tenant(0), Some(POLICY)).unwrap();
        let r = e.enforce_retention(NOW_MS).unwrap();
        assert!(
            r.segments_dropped > 0 && r.segments_rewritten > 0 && r.obsolete_deleted > 0,
            "{r:?}"
        );
        e
    };
    let merge = |_: &Path, e: Engine| {
        assert!(e.compact().unwrap().groups > 0);
        e
    };
    let rewrite = |data: &Path, e: Engine| {
        let e = rotated(data, e);
        assert!(
            e.rewrite_to_active_key(&mut |_| {})
                .unwrap()
                .segments_rewritten
                > 1
        );
        e.close().unwrap();
        let keys = remove_unused_data_keys(data, &*key).unwrap();
        assert_eq!((keys.removed.len(), keys.kept.len()), (1, 0));
        open(data)
    };
    let quarantine = |data: &Path, e: Engine| {
        e.close().unwrap();
        // A file the manifest does not know, under an id given out before.
        let segments = data.join("segments").join(tenant(1).as_str());
        let stray = segments.join(stratadb_segment::segment_file_name(0));
        stratadb_common::fsutil::create_new_file(&stray).unwrap();
        let e = open(data);
        assert_eq!(e.open_report().segments_quarantined, 1);
        e
    };
    let restore = |data: &Path, e: Engine| {
        let backup = data.with_extension("backup");
        e.backup(&backup).unwrap();
        e.close().unwrap();
        stratadb_common::fsutil::remove_dir_all(data).unwrap();
        restore_backup(&backup, data, Some(Arc::clone(&key))).unwrap();
        open(data)
    };
    let operations: [(&str, Operation<'_>); 6] = [
        ("retention", &retention),
        ("a merge", &merge),
        ("a new data key", &rotated),
        ("a rewrite under it", &rewrite),
        ("a file set aside", &quarantine),
        ("a restored backup", &restore),
    ];
    for (what, operation) in operations {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().join("live");
        std::fs::create_dir(&root).unwrap();
        let data = root.join("data");
        let recorder = Recorder::start(&root, Duration::ZERO).unwrap();
        let mut e = open(&data);
        // Per tenant: a segment with old rows only, two with old and new ones.
        for batches in [[0, 3], [4, 6], [8, 9]] {
            for (w, b) in (0..WRITERS).flat_map(|w| batches.map(|b| (w, b))) {
                write(&e, (w, b)).unwrap();
            }
            e.flush().unwrap();
        }
        e = operation(&data, e);
        for w in 0..WRITERS {
            write(&e, (w, 10)).unwrap();
        }
        e.close().unwrap();
        let e = open(&data);
        assert!(e.open_report().clean, "{what}");
        // From here on, everything counts that is there.
        let mut acked = vec![audit(&e).unwrap()];
        recorder.mark(0);
        for w in 0..WRITERS {
            write(&e, (w, 11)).unwrap();
            acked.push(audit(&e).unwrap());
            recorder.mark(acked.len() as u64 - 1);
        }
        e.flush().unwrap();
        e.close().unwrap();
        assert!(recorder.missed().unwrap().is_empty(), "{what}");
        let log = recorder.stop();
        let mut disk = log.start();
        let mut known = None;
        let mut cuts = 0;
        for step in 0..log.len() {
            log.advance(&mut disk, step);
            known = log.mark(step).or(known);
            let Some(known) = known else { continue };
            for survival in [
                Survival::Synced,
                Survival::All,
                Survival::Random(step as u64),
            ] {
                let left = work.path().join("left");
                disk.materialize(survival, &left).unwrap();
                let e = open(&left.join("data"));
                let found = audit(&e).unwrap();
                for (id, seq) in &acked[known as usize] {
                    let at = log.describe(step);
                    assert_eq!(
                        found.get(id),
                        Some(seq),
                        "{what}, {survival:?} after {at}: {id:?}"
                    );
                }
                drop(e);
                std::fs::remove_dir_all(&left).unwrap();
                cuts += 1;
            }
        }
        assert!(cuts > 60, "{what}: {cuts}");
    }
}

/// Open the database in `root` and use it from one thread: every writer sends
/// `rounds` batches, with a flush after each round; `merge` adds retention, a
/// merge and one more round that stays in the WAL.
fn run_alone(
    root: &Path,
    c: &Config,
    recorder: &Recorder,
    expect: &Expect,
    rounds: u64,
    merge: bool,
) -> Result<Vec<Mark>, String> {
    let e =
        Engine::open(c.opts(&root.join("data"))).map_err(|err| format!("open failed: {err}"))?;
    let found = audit(&e)?;
    expect.check(&found)?;
    let log = Mutex::new((Vec::new(), expect.clone()));
    let live = Live {
        e: &e,
        recorder,
        log: &log,
        drop_first: false,
    };
    live.note(Mark::Opened {
        found,
        last_seq: e.stats().wal.last_seq,
    });
    let round = |n: u64| {
        for w in 0..WRITERS {
            live.write_all(w, expect.next[w] + n, 1, Rng(0));
        }
    };
    for n in 0..rounds {
        round(n);
        live.flush(0);
    }
    if merge {
        e.set_retention(&tenant(0), Some(POLICY)).unwrap();
        live.note(Mark::PolicySet);
        live.retain();
        assert!(e.compact().unwrap().groups > 0);
        round(rounds);
    }
    drop(e);
    Ok(log.into_inner().unwrap().0)
}

/// Recovery deletes files, reuses the WAL and reports what it found on the
/// strength of what a killed process left, synced or not. The random cuts above
/// rarely meet the few steps that count, so here a process is killed after
/// every name change and WAL write in turn, and the power is cut after every
/// fsync of the next one, from its first step on.
#[test]
fn recovery_makes_durable_what_it_relies_on() {
    prepare();
    let long = std::env::var_os("STRATADB_POWER_CUT_SECONDS").is_some();
    let encryption: &[bool] = if long { &[false, true] } else { &[false] };
    for &encrypted in encryption {
        let c = Config {
            seed: 3, // the smallest WAL segments
            durability: Durability::Sync,
            encrypted,
            wal_version: 3,
        };
        let work = tempfile::tempdir().unwrap();
        let first = work.path().join("first");
        std::fs::create_dir(&first).unwrap();
        let recorder = Recorder::start(&first, Duration::ZERO).unwrap();
        let marks = run_alone(&first, &c, &recorder, &Expect::default(), 2, true).unwrap();
        let log = recorder.stop();
        let (mut disk, mut x) = (log.start(), Expect::default());
        let mut kills = Vec::new();
        for step in 0..log.len() {
            log.advance(&mut disk, step);
            if let Some(m) = log.mark(step) {
                x.apply(&marks[m as usize]);
            }
            let what = log.describe(step);
            if log.changes_names(step) || (what.contains("] write ") && what.contains("/wal/")) {
                kills.push((step, disk.clone(), x.clone()));
            }
        }
        let (next, disks) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let failures = Mutex::new(Vec::new());
        let recover = |(step, disk, x): &(usize, Disk, Expect)| {
            let mut at = format!("killed at step {step} ({})", log.describe(*step));
            let root = work.path().join(format!("killed-{step}"));
            let recorder = disk.resume(&root, Duration::ZERO).unwrap();
            let marks = run_alone(&root, &c, &recorder, x, 1, false);
            let marks = marks.map_err(|why| format!("{at}: {why}"))?;
            let after = recorder.stop();
            std::fs::remove_dir_all(&root).unwrap();
            let (mut disk, mut x) = (after.start(), x.clone());
            at += ", power cut at step";
            for i in 0..after.len() {
                after.advance(&mut disk, i);
                match after.mark(i) {
                    Some(m) => x.apply(&marks[m as usize]),
                    None if after.ends_sync(i) => {}
                    None => continue,
                }
                let mut survivals = vec![Survival::Synced];
                if long {
                    survivals.extend((0..3).map(|n| Survival::Random((i * 3 + n) as u64)));
                }
                for survival in survivals {
                    let left = work.path().join(format!("cut-{step}"));
                    disk.materialize(survival, &left).unwrap();
                    let r = examine(&left, &c, &x, false);
                    std::fs::remove_dir_all(&left).unwrap();
                    disks.fetch_add(1, Ordering::Relaxed);
                    r.map_err(|why| {
                        format!("{at} {i} ({}), {survival:?}: {why}", after.describe(i))
                    })?;
                }
            }
            Ok::<(), String>(())
        };
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    while let Some(kill) = kills.get(next.fetch_add(1, Ordering::Relaxed)) {
                        if let Err(why) = recover(kill) {
                            failures.lock().unwrap().push(why);
                        }
                    }
                });
            }
        });
        let failures = failures.into_inner().unwrap();
        eprintln!("{} kills, {} disks", kills.len(), disks.into_inner());
        assert!(kills.len() > 40, "{} kills", kills.len());
        assert!(
            failures.is_empty(),
            "{c:?}: {} of {} kills violate the invariants:\n{}",
            failures.len(),
            kills.len(),
            failures.join("\n")
        );
    }
}

/// Every combination of encryption and WAL format, then again with other
/// seeds while there is time. `seed` is the first one; an even one has small
/// memory regions.
fn power_cuts(durability: Durability, seed: u64) {
    prepare();
    let env = |name: &str| std::env::var(name).ok().map(|v| v.parse::<u64>().unwrap());
    let seconds = env("STRATADB_POWER_CUT_SECONDS");
    let first = env("STRATADB_CRASH_SEED").unwrap_or(seed);
    let started = Instant::now();
    let mut tally = Tally::default();
    let mut seed = first;
    loop {
        for (encrypted, wal_version) in [(false, 3), (true, 3), (false, 2), (true, 2)] {
            let c = Config {
                seed,
                durability,
                encrypted,
                wal_version,
            };
            simulate(&c, if seconds.is_some() { 60 } else { 12 }, &mut tally);
        }
        seed += 1;
        if started.elapsed().as_secs() >= seconds.unwrap_or(0) {
            break;
        }
    }
    let w = tally.work;
    eprintln!("{durability:?}, seeds {first}..{seed}: {tally:?}");
    let left = LEFTOVERS.load(Ordering::SeqCst);
    eprintln!("temporary files found by recovery so far: {left}");
    // The workload is worth something only if everything happened.
    assert!(left > 0);
    assert!(
        w.flushes > 0 && w.merges > 0 && w.expired_rows > 0 && w.dropped > 0 && w.backups > 0,
        "{w:?}"
    );
    assert!(
        w.clean > 0 && w.rewritten > 0 && w.keys_removed > 0,
        "{w:?}"
    );
}

#[test]
fn power_cut_sync() {
    power_cuts(Durability::Sync, 1);
}

#[test]
fn power_cut_group_commit() {
    let durability = Durability::GroupCommit {
        max_delay: Duration::from_millis(1),
    };
    power_cuts(durability, 2);
}

#[test]
fn power_cut_async() {
    power_cuts(Durability::Async, 3);
}
