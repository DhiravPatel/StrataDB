//! Power-loss simulation over the whole engine (T-P1-PL, spec §26.5).
//!
//! A workload runs with the `simfs` recorder on (`stratadb_common::simfs`):
//! crash images are captured immediately before and after every file and
//! directory fsync. Each image is materialized into several post-power-loss
//! disk states — only-synced, everything (process crash), and random mixes in
//! which un-synced sectors are lost, torn or persisted out of order, file sizes
//! revert, and un-synced creates/renames/unlinks are lost (atomically per
//! inode) — and recovered. Invariants per state:
//!
//! 1. the engine opens (power loss must never need operator intervention);
//! 2. `sync`/`group_commit`: every acknowledged batch is present exactly once;
//!    `async`: every batch covered by a completed flush is present;
//! 3. batches are all-or-nothing; only batches written before the crash point
//!    can appear, and (async) the surviving batches form a prefix;
//! 4. the recovered database accepts writes, flushes, and reopens;
//! 5. retrying an acknowledged batch with its idempotency key is a duplicate.
//!
//! The `restart_*` tests put a process crash before the power loss: a second
//! process opens what the first left in the page cache, and the same
//! invariants hold for every crash point of the second one.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use stratadb_common::simfs::{self, CrashImage, Variant};
use stratadb_common::TenantId;
use stratadb_schema::{Event, Value};
use stratadb_storage::{CompactionOptions, Durability, Engine, EngineOptions, IdempotencyKey};

// The recorder is process-global: one simulation at a time.
static SERIAL: Mutex<()> = Mutex::new(());

const BATCHES: u64 = 30;
const PER_BATCH: u64 = 3;

fn tenant() -> TenantId {
    TenantId::new("pl").unwrap()
}

/// Whether the current simulation runs with encryption at rest.
static ENCRYPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn opts(dir: &Path, d: Durability) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    if ENCRYPTED.load(std::sync::atomic::Ordering::SeqCst) {
        o.encryption = Some(std::sync::Arc::new(stratadb_crypto::StaticKeyProvider(
            stratadb_crypto::SecretKey::from_bytes([42; 32]),
        )));
    }
    o.background = false;
    o.flush_on_close = false;
    o.wal.durability = d;
    o.wal.segment_max_bytes = 2048;
    o.compaction = CompactionOptions {
        min_inputs: 2,
        ..CompactionOptions::default()
    };
    // Tiny test volumes must not trip the disk reserve.
    o.disk_reserve_bytes = 0;
    o.disk_reserve_ratio = 0.0;
    o
}

fn batch(b: u64) -> Vec<Event> {
    (0..PER_BATCH)
        .map(|k| {
            let t = 1_795_170_600_000_000_000 + (b * PER_BATCH + k) as i64;
            let mut e = Event::new(tenant(), t, t);
            e.event_id = Some(format!("b{b:03}-{k}"));
            e.body = Some(Value::from(format!(
                "batch {b} event {k} {}",
                "x".repeat(40)
            )));
            e
        })
        .collect()
}

fn key(b: u64) -> IdempotencyKey {
    IdempotencyKey::new(format!("k{b}"), [b as u8; 32]).unwrap()
}

/// Run the workload under the recorder; returns the crash images.
fn record(root: &Path, d: Durability) -> Vec<CrashImage> {
    std::fs::create_dir_all(root).unwrap();
    simfs::enable(root, 5000);
    {
        let e = Engine::open(opts(root, d)).unwrap();
        for b in 0..BATCHES {
            e.write_batch_idempotent(&tenant(), batch(b), Some(key(b)))
                .unwrap();
            if d != Durability::Async {
                simfs::set_tag(b + 1); // batches 0..=b acknowledged
            }
            if b % 5 == 4 {
                e.flush().unwrap();
                if d == Durability::Async {
                    simfs::set_tag(b + 1); // batches 0..=b durable in segments
                }
            }
            if b % 12 == 11 {
                e.compact().unwrap();
            }
        }
    }
    simfs::disable()
}

/// Count events per batch in a recovered database.
fn batches_present(e: &Engine) -> BTreeMap<u64, u64> {
    let mut out = BTreeMap::new();
    for (_, _, ev) in e.snapshot(&tenant()).scan_all().unwrap() {
        let id = ev.event_id.unwrap();
        let b: u64 = id[1..4].parse().unwrap();
        *out.entry(b).or_insert(0) += 1;
    }
    out
}

type TailKind = Option<stratadb_wal::format::InvalidTail>;

/// Check one recovered state; returns a description of the first violation,
/// or the WAL tail classification recovery applied (if it truncated).
fn check(dir: &Path, d: Durability, tag: u64, deep: bool) -> Result<TailKind, String> {
    let e = Engine::open(opts(dir, d)).map_err(|err| format!("open failed: {err}"))?;
    let truncation = e.open_report().wal.truncation.as_ref().map(|t| t.kind);
    let present = batches_present(&e);
    let mut max_present = None;
    for (&b, &n) in &present {
        if n != PER_BATCH {
            return Err(format!(
                "batch {b} partially present ({n}/{PER_BATCH} events)"
            ));
        }
        if b >= BATCHES {
            return Err(format!("unknown batch {b}"));
        }
        max_present = Some(b);
    }
    // Writes are sequential, so nothing beyond the in-flight batch exists.
    let written_bound = tag + if d == Durability::Async { 5 } else { 1 };
    if let Some(m) = max_present {
        if m >= written_bound {
            return Err(format!(
                "batch {m} present but not yet written at the crash point"
            ));
        }
    }
    for b in 0..tag {
        if !present.contains_key(&b) {
            return Err(format!(
                "{} batch {b} lost (present: {:?})",
                if d == Durability::Async {
                    "flushed"
                } else {
                    "acknowledged"
                },
                present.keys().collect::<Vec<_>>()
            ));
        }
    }
    if d == Durability::Async {
        let n = present.len() as u64;
        if present.keys().copied().ne(0..n) {
            return Err(format!(
                "surviving batches are not a prefix: {:?}",
                present.keys()
            ));
        }
    }
    if deep {
        if d != Durability::Async {
            for b in 0..tag {
                let r = e
                    .write_batch_idempotent(&tenant(), batch(b), Some(key(b)))
                    .map_err(|err| format!("retry of batch {b} failed: {err}"))?;
                if !r.duplicate {
                    return Err(format!(
                        "retry of acknowledged batch {b} was not a duplicate"
                    ));
                }
            }
        }
        e.write_batch(&tenant(), batch(BATCHES))
            .map_err(|err| format!("write after recovery failed: {err}"))?;
        e.flush()
            .map_err(|err| format!("flush after recovery failed: {err}"))?;
        drop(e);
        let e = Engine::open(opts(dir, d)).map_err(|err| format!("reopen failed: {err}"))?;
        let again = batches_present(&e);
        if again.get(&BATCHES) != Some(&PER_BATCH) {
            return Err("post-recovery write lost after reopen".into());
        }
    }
    Ok(truncation)
}

/// Work of the process restarted at a crash point: whatever it recovered
/// counts as durable once a WAL sync returned, like its own writes.
fn restart(dir: &Path, d: Durability, wal_version: u16) {
    let mut o = opts(dir, d);
    o.wal.format_version = wal_version;
    let e = Engine::open(o).unwrap();
    e.sync_wal().unwrap();
    let n = batches_present(&e).len() as u64;
    simfs::set_tag(n);
    for b in n..(n + 3).min(BATCHES) {
        e.write_batch_idempotent(&tenant(), batch(b), Some(key(b)))
            .unwrap();
        e.sync_wal().unwrap();
        simfs::set_tag(b + 1);
        if b == n + 1 {
            e.flush().unwrap(); // also reclaims the killed process's WAL
        }
    }
}

/// Kill the workload at every `step`-th crash point whose label starts with
/// `at`, restart it (writing WAL format `wal_version`), and cut power at each
/// crash point of the restarted process.
fn simulate_restarts(d: Durability, encrypted: bool, wal_version: u16, at: &str, step: usize) {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    ENCRYPTED.store(encrypted, std::sync::atomic::Ordering::SeqCst);
    let work = tempfile::tempdir().unwrap();
    let mut kills = record(&work.path().join("live"), d);
    kills.retain(|k| k.label.starts_with(at));
    let mut failures = Vec::new();
    let (mut restarts, mut states) = (0, 0);
    for (k, kill) in kills.iter().enumerate().step_by(step) {
        let live = work.path().join(format!("restart-{k}"));
        simfs::resume(kill, &live, 5000).unwrap();
        restart(&live, d, wal_version);
        restarts += 1;
        for (i, img) in simfs::disable().iter().enumerate() {
            for v in [Variant::Durable, Variant::Random((k * 7919 + i) as u64)] {
                let dir = work.path().join("img");
                img.materialize(v, &dir).unwrap();
                states += 1;
                if let Err(why) = check(&dir, d, img.tag, false) {
                    failures.push(format!(
                        "killed at [{k}] {}, power lost at {} / {v:?} (tag {}): {why}",
                        kill.label, img.label, img.tag
                    ));
                }
                std::fs::remove_dir_all(&dir).unwrap();
            }
        }
        std::fs::remove_dir_all(&live).unwrap();
    }
    eprintln!(
        "{d:?} restarts (encrypted: {encrypted}, WAL v{wal_version}): {restarts} process crashes, \
         {states} power-loss states, {} failures",
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "{} of {states} states violated invariants; first 40:\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n")
    );
}

/// Returns how many states needed a reordered-tail truncation.
fn simulate(d: Durability, random_variants: u64) -> usize {
    simulate_with(d, random_variants, false)
}

fn simulate_with(d: Durability, random_variants: u64, encrypted: bool) -> usize {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    ENCRYPTED.store(encrypted, std::sync::atomic::Ordering::SeqCst);
    let work = tempfile::tempdir().unwrap();
    let images = record(&work.path().join("live"), d);
    assert!(images.len() > 100, "too few crash points: {}", images.len());
    let what = format!("{d:?}{}", if encrypted { " (encrypted)" } else { "" });
    check_images(&what, &images, d, random_variants)
}

/// Check every image in several states; returns like [`simulate`].
fn check_images(what: &str, images: &[CrashImage], d: Durability, random_variants: u64) -> usize {
    let work = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    let mut states = 0;
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for (i, img) in images.iter().enumerate() {
        let mut variants = vec![Variant::Durable, Variant::Current];
        variants.extend((0..random_variants).map(|s| Variant::Random(s * 7919 + i as u64)));
        for (j, v) in variants.into_iter().enumerate() {
            let dir = work.path().join(format!("img-{i}-{j}"));
            img.materialize(v, &dir).unwrap();
            states += 1;
            // Deep checks (retries, writes, reopen) on a deterministic sample.
            let deep = (i + j) % 7 == 0;
            match check(&dir, d, img.tag, deep) {
                Ok(t) => {
                    let k = t.map_or("clean".to_owned(), |k| format!("{k:?}"));
                    *kinds.entry(k).or_default() += 1;
                }
                Err(why) => failures.push(format!(
                    "[{i}] {} / {v:?} (tag {}): {why}",
                    img.label, img.tag
                )),
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    eprintln!(
        "{what}: {} crash points, {states} recovered states, {} failures; WAL tails: {kinds:?}",
        images.len(),
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "{} of {states} power-loss states violated invariants; first 100:\n{}",
        failures.len(),
        failures
            .iter()
            .take(100)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    kinds.get("UnsyncedReordered").copied().unwrap_or(0)
}

#[test]
fn power_loss_sync() {
    simulate(Durability::Sync, 4);
}

#[test]
fn power_loss_group_commit() {
    simulate(
        Durability::GroupCommit {
            max_delay: std::time::Duration::ZERO,
        },
        2,
    );
}

#[test]
fn power_loss_async() {
    // The async workload leaves several un-synced frames in flight, so random
    // states must exercise the reordered-tail path (WAL v2).
    assert!(simulate(Durability::Async, 2) > 0);
}

#[test]
fn power_loss_sync_encrypted() {
    // Keyring creation, sealed manifests/segments and encrypted WAL segments
    // are new durability transitions; the same invariants must hold.
    simulate_with(Durability::Sync, 2, true);
}

#[test]
fn power_loss_async_encrypted() {
    assert!(simulate_with(Durability::Async, 2, true) > 0);
}

/// `strata upgrade` turning a plaintext directory into an encrypted one: it
/// deletes the plaintext segments and WAL files. Power lost anywhere in it
/// loses no acknowledged batch and no idempotency key, and once it returned no
/// plaintext file comes back.
#[test]
fn power_loss_while_encrypting() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let d = Durability::Sync;
    let work = tempfile::tempdir().unwrap();
    let live = work.path().join("live");
    ENCRYPTED.store(false, std::sync::atomic::Ordering::SeqCst);
    let e = Engine::open(opts(&live, d)).unwrap();
    for b in 0..BATCHES {
        e.write_batch_idempotent(&tenant(), batch(b), Some(key(b)))
            .unwrap();
        if b == 4 || b == 9 {
            e.flush().unwrap();
        }
    }
    drop(e);
    ENCRYPTED.store(true, std::sync::atomic::Ordering::SeqCst);
    simfs::enable(&live, 5000);
    simfs::set_tag(BATCHES);
    let e = Engine::open(opts(&live, d)).unwrap();
    e.upgrade_segments(false).unwrap();
    simfs::crash_point("done");
    let images = simfs::disable();
    drop(e);
    assert!(images.len() > 20, "too few crash points: {}", images.len());
    check_images("encrypting upgrade", &images, d, 4);

    let done = images.last().unwrap();
    for v in [Variant::Durable, Variant::Current]
        .into_iter()
        .chain((0..32).map(Variant::Random))
    {
        let dir = work.path().join("img");
        done.materialize(v, &dir).unwrap();
        let left = stratadb_storage::plaintext_files(&dir).unwrap();
        assert!(left.is_empty(), "{v:?}: {left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// `strata keys rewrite --remove-old-keys`: every file that holds data is
/// replaced by one under the new data key, and then the old key is removed.
/// Power lost anywhere in it loses nothing; above all, no file comes back that
/// needs the key that is gone.
#[test]
fn power_loss_while_rewriting_to_a_new_data_key() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let d = Durability::Sync;
    let work = tempfile::tempdir().unwrap();
    let live = work.path().join("live");
    ENCRYPTED.store(true, std::sync::atomic::Ordering::SeqCst);
    let e = Engine::open(opts(&live, d)).unwrap();
    for b in 0..BATCHES {
        e.write_batch_idempotent(&tenant(), batch(b), Some(key(b)))
            .unwrap();
        // More segments than are rewritten at a time.
        if b < 18 {
            e.flush().unwrap();
        }
    }
    drop(e);
    let provider = opts(&live, d).encryption.unwrap();
    stratadb_storage::rotate_data_keys(&[live.as_path()], provider.as_ref()).unwrap();

    simfs::enable(&live, 5000);
    simfs::set_tag(BATCHES);
    let e = Engine::open(opts(&live, d)).unwrap();
    let done = e.rewrite_to_active_key(&mut |_| {}).unwrap();
    assert_eq!(done.segments_rewritten, 18);
    drop(e);
    simfs::crash_point("before the key is removed");
    let r = stratadb_storage::remove_unused_data_keys(&live, provider.as_ref()).unwrap();
    assert_eq!((r.removed, r.kept), (vec![1], vec![]));
    simfs::crash_point("done");
    let images = simfs::disable();
    assert!(images.len() > 50, "too few crash points: {}", images.len());
    check_images("rewriting to a new data key", &images, d, 4);

    let last = images.last().unwrap();
    for v in [Variant::Durable, Variant::Current]
        .into_iter()
        .chain((0..32).map(Variant::Random))
    {
        let dir = work.path().join("img");
        last.materialize(v, &dir).unwrap();
        let files = stratadb_storage::files_by_key(&dir).unwrap();
        let new = stratadb_storage::FileKey::DataKey(2);
        let left: Vec<_> = files.iter().filter(|f| f.key != new).collect();
        assert!(left.is_empty(), "{v:?}: {left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// The flush in the upgrade only logs that it could not sync `wal/` after
/// deleting files there. The upgrade may not return as if it had: power loss
/// would bring the plaintext back.
#[test]
fn encrypting_upgrade_makes_the_wal_deletion_durable() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let d = Durability::Sync;
    let work = tempfile::tempdir().unwrap();
    let live = work.path().join("live");
    ENCRYPTED.store(false, std::sync::atomic::Ordering::SeqCst);
    let e = Engine::open(opts(&live, d)).unwrap();
    e.write_batch(&tenant(), batch(0)).unwrap();
    drop(e);
    ENCRYPTED.store(true, std::sync::atomic::Ordering::SeqCst);
    let wal_files = std::fs::read_dir(live.join("wal")).unwrap().count();
    simfs::enable(&live, 5000);
    let e = Engine::open(opts(&live, d)).unwrap();
    // After the last file is deleted, before the directory is synced.
    let at = format!("error@{wal_files}");
    stratadb_common::failpoint::set("wal::reclaim::after_delete", &at);
    let done = e.upgrade_segments(false);
    stratadb_common::failpoint::clear_all();
    simfs::crash_point("done");
    let images = simfs::disable();
    done.unwrap();
    drop(e);
    let dir = work.path().join("img");
    let last = images.last().unwrap();
    last.materialize(Variant::Durable, &dir).unwrap();
    let left = stratadb_storage::plaintext_files(&dir).unwrap();
    assert!(left.is_empty(), "{left:?}");
}

/// The killed process left WAL records un-synced, and encryption starts a new
/// segment at every open.
#[test]
fn restart_async_encrypted() {
    simulate_restarts(Durability::Async, true, 3, "before fsync ", 5);
}

/// So does a changed WAL format version.
#[test]
fn restart_async_other_wal_version() {
    simulate_restarts(Durability::Async, false, 2, "before fsync ", 5);
}

/// The killed process left a rename, a new directory or an unlink un-synced;
/// the last WAL segment is appended to again.
#[test]
fn restart_sync() {
    simulate_restarts(Durability::Sync, false, 3, "before fsync dir ", 1);
}

/// `strata wal truncate-damaged`: wherever power is lost, the discarded bytes
/// are still in the segment or complete in the saved copy.
#[test]
#[allow(clippy::disallowed_methods)] // damages and compares raw files
fn discarding_a_damaged_wal_tail_always_leaves_a_copy() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    ENCRYPTED.store(false, std::sync::atomic::Ordering::SeqCst);
    let work = tempfile::tempdir().unwrap();
    let live = work.path().join("live");
    let mut o = opts(&live, Durability::Sync);
    o.wal.segment_max_bytes = 1 << 20;
    let e = Engine::open(o).unwrap();
    for b in 0..12 {
        e.write_batch(&tenant(), batch(b)).unwrap();
    }
    drop(e);
    let seg = Path::new("wal").join(stratadb_wal::format::segment_file_name(1));
    let saved = Path::new("quarantine").join("saved");
    let mut whole = std::fs::read(live.join(&seg)).unwrap();
    whole[700] ^= 1;
    std::fs::write(live.join(&seg), &whole).unwrap();
    let tail = stratadb_wal::Wal::inspect_tail(&live.join("wal"), None, 0)
        .unwrap()
        .unwrap();
    let cut = tail.offset as usize;
    assert!(cut > 100 && whole.len() - cut > 1024, "{tail:?}");

    simfs::enable(&live, 100);
    stratadb_common::fsutil::create_dir_durable(&live.join("quarantine")).unwrap();
    tail.discard(&live.join(&saved)).unwrap();
    simfs::crash_point("done");
    let images = simfs::disable();
    let mut discarded = 0;
    for img in &images {
        let random = (0..32).map(Variant::Random);
        for v in [Variant::Durable, Variant::Current]
            .into_iter()
            .chain(random)
        {
            let dir = work.path().join("img");
            img.materialize(v, &dir).unwrap();
            let now = std::fs::read(dir.join(&seg)).unwrap();
            assert_eq!(now[..cut], whole[..cut], "{} {v:?}", img.label);
            if now != whole {
                discarded += 1;
                let copy = std::fs::read(dir.join(&saved)).unwrap_or_default();
                assert!(copy == whole[cut..], "{} {v:?}: tail lost", img.label);
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
    assert!(discarded > 0);
}
