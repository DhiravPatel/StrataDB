//! Process-crash recovery tests (spec §26.5, ticket C-008).
//!
//! Each case re-executes this test binary as a child running `crash_child`
//! with one failpoint configured to terminate the process at a specific
//! transition. The child prints `ACK <batch>` after each acknowledged write.
//! The parent then recovers the data directory and checks the durability
//! contract:
//!
//! 1. every acknowledged batch is present, exactly once;
//! 2. batches are atomic (all events of a batch, or none);
//! 3. at most the single in-flight (unacknowledged) batch may additionally appear;
//! 4. recovery is idempotent (a second recovery yields the same rows);
//! 5. the recovered engine accepts writes, flushes, and passes full verification.
//!
//! Scope: these simulate **process crashes** — data handed to the kernel
//! survives. Power-loss simulation (dropping unsynced page-cache data) needs a
//! fault-injecting filesystem layer and is tracked in docs/project/KNOWN_LIMITATIONS.md.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use stratadb_common::TenantId;
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions, IdempotencyKey};

const DIR_ENV: &str = "STRATADB_CRASH_DIR";

/// Cases run serially: a child forked by one test thread briefly inherits the
/// parent's open lock-file description (until exec closes it), which can make
/// a concurrent in-process reopen observe the data-dir lock as held.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
const BATCHES: usize = 60;
const PER_BATCH: usize = 3;

fn opts(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Sync;
    o.wal.segment_max_bytes = 2048; // frequent WAL rotation
    o.flush_on_close = false;
    o.compaction.min_inputs = 2;
    // Delete obsolete files as soon as nothing references them.
    o.old_segments_lifetime = std::time::Duration::ZERO;
    o
}

fn tenant() -> TenantId {
    TenantId::new("crash").unwrap()
}

/// Deterministic idempotency key for batch `b` (digest stands in for the
/// client's request hash).
fn key(b: usize) -> Option<IdempotencyKey> {
    Some(IdempotencyKey::new(format!("batch-{b}"), [b as u8; 32]).expect("key"))
}

fn event(batch: usize, j: usize) -> Event {
    let mut e = Event::new(tenant(), (batch * 10 + j) as i64, 0);
    e.event_id = Some(format!("b{batch}-{j}"));
    e.body = Some(Value::from(format!(
        "payload {batch} {j} {}",
        "x".repeat(40)
    )));
    e
}

/// Child workload. A no-op unless launched by `run_case`.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var(DIR_ENV) else {
        return;
    };
    let e = Engine::open(opts(Path::new(&dir))).expect("child open");
    for b in 0..BATCHES {
        let batch = (0..PER_BATCH).map(|j| event(b, j)).collect();
        e.write_batch_idempotent(&tenant(), batch, key(b))
            .expect("child write");
        println!("ACK {b}");
        if b % 7 == 6 {
            e.flush().expect("child flush");
        }
        if b % 14 == 13 {
            e.compact().expect("child compact");
        }
    }
    println!("DONE");
}

fn recovered(dir: &Path) -> BTreeMap<usize, BTreeSet<usize>> {
    recovered_with(opts(dir))
}

fn recovered_with(o: EngineOptions) -> BTreeMap<usize, BTreeSet<usize>> {
    let e = Engine::open(o).expect("recovery open");
    let rows = e.snapshot(&tenant()).scan_all().expect("scan");
    let mut seen = BTreeSet::new();
    let mut by_batch: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for (_, _, ev) in rows {
        let id = ev.event_id.expect("event id");
        assert!(
            seen.insert(id.clone()),
            "duplicate event {id} after recovery"
        );
        let (b, j) = id[1..].split_once('-').expect("id format");
        by_batch
            .entry(b.parse().expect("batch"))
            .or_default()
            .insert(j.parse().expect("idx"));
    }
    by_batch
}

/// Run the test `child` on `dir` in a process of its own, which `failpoint`
/// must kill; returns what it printed.
fn run_killed(child: &str, env: &str, dir: &Path, failpoint: &str) -> String {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args([child, "--exact", "--nocapture", "--test-threads=1"])
        .env(env, dir)
        .env("STRATADB_FAILPOINTS", failpoint)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("DONE"),
        "{failpoint}: failpoint never fired (child completed)\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(stratadb_common::failpoint::EXIT_CODE),
        "{failpoint}: child did not exit via failpoint\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout.into_owned()
}

fn run_case(failpoint: &str) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let stdout = run_killed("crash_child", DIR_ENV, dir.path(), failpoint);
    let acked: BTreeSet<usize> = stdout
        .lines()
        // libtest may print "test crash_child ... " on the same line as the first ACK.
        .filter_map(|l| l.find("ACK ").map(|p| &l[p + 4..]))
        .map(|n| n.trim().parse().unwrap())
        .collect();
    let max_acked = acked.iter().max().copied();

    let got = recovered(dir.path());
    let full: BTreeSet<usize> = (0..PER_BATCH).collect();
    for b in &acked {
        assert_eq!(
            got.get(b),
            Some(&full),
            "{failpoint}: acknowledged batch {b} lost or partial"
        );
    }
    for (b, idxs) in &got {
        assert_eq!(
            idxs, &full,
            "{failpoint}: batch {b} is partial (atomicity violated)"
        );
        let in_flight = max_acked.map_or(0, |m| m + 1);
        assert!(
            acked.contains(b) || *b == in_flight,
            "{failpoint}: unexpected batch {b} (acked through {max_acked:?})"
        );
    }

    // Idempotent recovery.
    assert_eq!(
        recovered(dir.path()),
        got,
        "{failpoint}: second recovery differs"
    );

    // Client retries after the crash: every acknowledged batch must be
    // recognised as a duplicate (dedup state recovered from WAL/segments), and
    // retrying the in-flight batch must leave exactly one copy.
    let e = Engine::open(opts(dir.path())).unwrap();
    let upto = max_acked.map_or(0, |m| m + 1);
    for b in 0..=upto {
        let batch = (0..PER_BATCH).map(|j| event(b, j)).collect();
        let r = e.write_batch_idempotent(&tenant(), batch, key(b)).unwrap();
        if acked.contains(&b) || got.contains_key(&b) {
            assert!(
                r.duplicate,
                "{failpoint}: retry of committed batch {b} was not deduplicated"
            );
        }
    }
    e.flush().unwrap();
    e.verify().unwrap();
    drop(e);
    let after = recovered(dir.path());
    assert_eq!(
        after.len(),
        upto + 1,
        "{failpoint}: retries produced wrong batch set"
    );

    // The recovered database remains fully usable for new writes.
    let e = Engine::open(opts(dir.path())).unwrap();
    e.write_batch(&tenant(), vec![event(1000, 0)]).unwrap();
    e.flush().unwrap();
    assert_eq!(
        e.snapshot(&tenant()).scan_all().unwrap().len(),
        (upto + 1) * PER_BATCH + 1,
        "{failpoint}: row count after post-recovery write"
    );
}

macro_rules! crash_cases {
    ($($name:ident => $fp:expr,)*) => {$(
        #[test]
        fn $name() {
            run_case($fp);
        }
    )*};
}

crash_cases! {
    crash_before_wal_append      => "wal::before_write=exit@10",
    crash_during_wal_append      => "wal::torn_write=exit@10",
    crash_after_append_before_sync => "wal::before_sync=exit@10",
    crash_after_sync_before_ack  => "wal::after_sync=exit@10",
    crash_before_memtable_insert => "engine::after_wal_commit=exit@10",
    crash_during_wal_rotation    => "wal::rotate::after_create=exit@3",
    crash_after_freeze           => "flush::after_freeze=exit@2",
    crash_during_segment_write   => "segment::torn_write=exit@2",
    crash_after_segment_before_manifest => "flush::after_segment_write=exit@2",
    crash_during_manifest_update => "manifest::before_rename=exit@3",
    crash_after_manifest_rename_before_dir_sync => "manifest::after_rename=exit@3",
    crash_after_manifest_before_wal_reclaim => "flush::after_manifest_commit=exit@2",
    crash_during_wal_reclamation => "wal::reclaim::after_delete=exit@1",
    crash_first_flush_manifest   => "manifest::before_rename=exit@2",
    crash_late_wal_append        => "wal::torn_write=exit@55",
    crash_after_compaction_output_before_manifest => "compaction::after_output_write=exit@1",
    crash_after_compaction_manifest_commit => "compaction::after_manifest_commit=exit@1",
    crash_during_obsolete_deletion => "compaction::after_delete_obsolete=exit@1",
    crash_during_second_compaction => "compaction::after_output_write=exit@2",
}

/// Sanity check: without a failpoint the child completes normally, so a
/// failpoint that "never fired" is a real test failure, not a silent pass.
#[test]
fn child_completes_without_failpoints() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["crash_child", "--exact", "--nocapture", "--test-threads=1"])
        .env(DIR_ENV, dir.path())
        .env_remove("STRATADB_FAILPOINTS")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("DONE"));
    let got = recovered(dir.path());
    assert_eq!(got.len(), BATCHES);
}

const RETENTION_DIR_ENV: &str = "STRATADB_CRASH_RETENTION_DIR";
/// Events at or after this time (ns) are kept as of [`RETENTION_NOW_MS`].
const RETENTION_CUTOFF: i64 = 1_000 * 3_600_000_000_000;
const RETENTION_NOW_MS: i64 = 1_001 * 3_600_000;

/// Child: one retention run. A no-op unless launched by
/// `crash_during_retention`.
#[test]
fn retention_child() {
    let Ok(dir) = std::env::var(RETENTION_DIR_ENV) else {
        return;
    };
    let e = Engine::open(opts(Path::new(&dir))).expect("child open");
    e.enforce_retention(RETENTION_NOW_MS)
        .expect("child retention");
    println!("DONE");
}

/// Retention drops segments that are expired entirely with a manifest commit
/// alone, and rewrites the others (ADR-0071). Killed at any step it loses no
/// row that is to be kept, brings none back once its segment was dropped,
/// forgets no idempotency key of a kept row and uses no sequence number twice;
/// the next run finishes the work.
#[test]
fn crash_during_retention() {
    // The failpoint, and whether the drop was committed when it fired.
    const CASES: &[(&str, bool)] = &[
        ("manifest::before_rename=exit@1", false),
        ("manifest::after_rename=exit@1", true),
        ("retention::after_drop_commit=exit@1", true),
        ("segment::torn_write=exit@1", true),
        ("compaction::after_output_write=exit@1", true),
        ("compaction::after_output_write=exit@2", true),
        ("compaction::after_manifest_commit=exit@1", true),
        ("compaction::after_delete_obsolete=exit@1", true),
        ("compaction::after_delete_obsolete=exit@3", true),
        ("manifest::before_rename=exit@4", true),
        // The first rewrite fails, and the next one takes its segment id.
        (
            "compaction::after_output_write=error@1;compaction::after_delete_obsolete=exit@1",
            true,
        ),
    ];
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tenants = [tenant(), TenantId::new("crash2").unwrap()];
    // Three expired segments, one that is half expired and one to be kept.
    let kinds: [&[i64]; 5] = [&[-9], &[-9], &[-9], &[-1, 1], &[5]];
    let write = |e: &Engine, t: &TenantId, n: usize| {
        let event = |j: usize| {
            let at = RETENTION_CUTOFF + kinds[n][j % kinds[n].len()] * 1_000_000_000;
            let mut ev = Event::new(t.clone(), at, 0);
            ev.event_id = Some(format!("{n}-{j}"));
            ev
        };
        let batch = (0..4).map(event).collect();
        e.write_batch_idempotent(t, batch, key(n)).unwrap()
    };
    for &(failpoint, dropped) in CASES {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let e = Engine::open(opts(dir)).unwrap();
        let mut last = 0;
        for t in &tenants {
            for n in 0..kinds.len() {
                last = write(&e, t, n).commit_seq;
                e.flush().unwrap();
            }
            let policy = stratadb_storage::RetentionPolicy {
                max_age_ms: 3_600_000,
                hold: false,
            };
            e.set_retention(t, Some(policy)).unwrap();
        }
        drop(e);

        run_killed("retention_child", RETENTION_DIR_ENV, dir, failpoint);

        // Kept and expired rows, by tenant.
        let rows = |e: &Engine, t: &TenantId| {
            let all = e.snapshot(t).scan_all().unwrap();
            let kept = |r: &&(u64, u32, Event)| r.2.event_time >= RETENTION_CUTOFF;
            let kept = all.iter().filter(kept).count();
            (kept, all.len() - kept)
        };
        let e = Engine::open(opts(dir)).unwrap();
        assert_eq!(e.open_report().segments_quarantined, 0, "{failpoint}");
        for t in &tenants {
            let (kept, expired) = rows(&e, t);
            assert_eq!(kept, 6, "{failpoint}: rows of {t} lost");
            let most = if dropped { 2 } else { 14 };
            assert!(
                expired <= most,
                "{failpoint}: {expired} expired rows of {t}"
            );
            assert!(dropped || expired == 14, "{failpoint}: {expired}");
        }
        e.enforce_retention(RETENTION_NOW_MS).unwrap();
        for t in &tenants {
            assert_eq!(rows(&e, t), (6, 0), "{failpoint}: {t}");
            let files = std::fs::read_dir(dir.join("segments").join(t.as_str()));
            assert_eq!(files.unwrap().count(), 2, "{failpoint}: files of {t}");
            // Half of the first of these batches is gone, its key is not.
            for n in [3, 4] {
                assert!(write(&e, t, n).duplicate, "{failpoint}: key {n} of {t}");
            }
        }
        e.verify().unwrap();
        let next = e.write_batch(&tenants[0], vec![event(1, 1)]).unwrap();
        assert_eq!(next.commit_seq, last + 1, "{failpoint}");
    }
}

const ENCRYPT_DIR_ENV: &str = "STRATADB_CRASH_ENCRYPT_DIR";

fn encrypted_opts(dir: &Path) -> EngineOptions {
    let mut o = opts(dir);
    o.encryption = Some(std::sync::Arc::new(stratadb_crypto::StaticKeyProvider(
        stratadb_crypto::SecretKey::from_bytes([7; 32]),
    )));
    o
}

/// Child: `strata upgrade` of a plaintext directory with a key. A no-op unless
/// launched by `crash_while_encrypting`.
#[test]
fn encrypt_child() {
    let Ok(dir) = std::env::var(ENCRYPT_DIR_ENV) else {
        return;
    };
    let e = Engine::open(encrypted_opts(Path::new(&dir))).expect("child open");
    e.upgrade_segments(false).expect("child upgrade");
    println!("DONE");
}

/// The upgrade that encrypts a plaintext directory (ADR-0024) deletes the
/// plaintext files, WAL included. Killed at any step it loses no event, no
/// idempotency key and no sequence number, and repeating it leaves nothing in
/// the clear.
#[test]
fn crash_while_encrypting() {
    // Whether the rows of the WAL are in segments already: the flush of the
    // upgrade deletes the WAL otherwise, before the step that is there for it.
    const CASES: &[(&str, bool)] = &[
        ("keyring::before_rename=exit@1", false),
        ("keyring::after_rename=exit@1", false),
        ("wal::rotate::after_create=exit@1", false),
        ("flush::after_freeze=exit@1", false),
        ("segment::torn_write=exit@1", false),
        ("flush::after_segment_write=exit@1", false),
        ("manifest::before_rename=exit@1", false),
        ("manifest::after_rename=exit@1", false),
        ("flush::after_manifest_commit=exit@1", false),
        ("wal::reclaim::after_delete=exit@1", false),
        ("wal::reclaim::after_delete=exit@2", false),
        ("compaction::after_output_write=exit@1", false),
        ("compaction::after_output_write=exit@2", false),
        ("compaction::after_manifest_commit=exit@1", false),
        ("compaction::after_delete_obsolete=exit@1", false),
        ("upgrade::before_wal_reclaim=exit@1", false),
        ("upgrade::before_wal_reclaim=exit@1", true),
        ("wal::reclaim::after_delete=exit@1", true),
    ];
    const N: usize = 40;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for &(failpoint, flushed) in CASES {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let write = |e: &Engine, b: usize| {
            let batch = (0..PER_BATCH).map(|j| event(b, j)).collect();
            e.write_batch_idempotent(&tenant(), batch, key(b)).unwrap()
        };
        let e = Engine::open(opts(dir)).unwrap();
        for b in 0..N {
            assert_eq!(write(&e, b).commit_seq, b as u64 + 1);
            if b == 3 || b == 7 || (flushed && b == N - 1) {
                e.flush().unwrap();
            }
        }
        drop(e);

        run_killed("encrypt_child", ENCRYPT_DIR_ENV, dir, failpoint);

        let all: BTreeMap<_, _> = (0..N).map(|b| (b, (0..PER_BATCH).collect())).collect();
        if !stratadb_crypto::Keyring::exists(dir) {
            assert_eq!(recovered(dir), all, "{failpoint}: without the key");
        }
        assert_eq!(recovered_with(encrypted_opts(dir)), all, "{failpoint}");
        let e = Engine::open(encrypted_opts(dir)).unwrap();
        e.upgrade_segments(false).unwrap();
        let left = stratadb_storage::plaintext_files(dir).unwrap();
        assert!(left.is_empty(), "{failpoint}: {left:?}");
        drop(e);
        assert_eq!(recovered_with(encrypted_opts(dir)), all, "{failpoint}");
        let e = Engine::open(encrypted_opts(dir)).unwrap();
        for b in 0..N {
            let r = write(&e, b);
            assert!(r.duplicate, "{failpoint}: retry of batch {b}");
            assert_eq!(r.commit_seq, b as u64 + 1, "{failpoint}");
        }
        assert_eq!(write(&e, N).commit_seq, N as u64 + 1, "{failpoint}");
        e.flush().unwrap();
        e.verify().unwrap();
    }
}

const REKEY_DIR_ENV: &str = "STRATADB_CRASH_REKEY_DIR";

fn provider() -> stratadb_crypto::StaticKeyProvider {
    stratadb_crypto::StaticKeyProvider(stratadb_crypto::SecretKey::from_bytes([7; 32]))
}

/// Child: `strata keys rewrite --remove-old-keys`. A no-op unless launched by
/// `crash_while_rewriting_to_a_new_data_key`.
#[test]
fn rekey_child() {
    let Ok(dir) = std::env::var(REKEY_DIR_ENV) else {
        return;
    };
    let dir = Path::new(&dir);
    let e = Engine::open(encrypted_opts(dir)).expect("child open");
    e.rewrite_to_active_key(&mut |_| {}).expect("child rewrite");
    drop(e);
    let r = stratadb_storage::remove_unused_data_keys(dir, &provider()).expect("child remove");
    assert_eq!(r.removed, [1]);
    println!("DONE");
}

/// Moving every segment to a new data key replaces all files that hold data,
/// and at the end forgets the key of the old ones (ADR-0070). Killed at any
/// step it loses no event, no idempotency key and no sequence number, whatever
/// is on disk can be decrypted, and the next run finishes it.
#[test]
fn crash_while_rewriting_to_a_new_data_key() {
    // 20 segments: a batch of 16 and one of 4.
    const N: usize = 24;
    const SEGMENTS: usize = 20;
    const CASES: &[&str] = &[
        // The flush of the rows only the WAL holds.
        "flush::after_segment_write=exit@1",
        "flush::after_manifest_commit=exit@1",
        "wal::reclaim::after_delete=exit@1",
        // A copy, in the first and the second batch.
        "segment_copy::before_rename=exit@1",
        "segment_copy::after_rename=exit@7",
        "segment_copy::before_rename=exit@18",
        // All copies of a batch, before and after the manifest has them.
        "rekey::after_copy=exit@1",
        "rekey::after_copy=exit@2",
        "manifest::before_rename=exit@2",
        "manifest::after_rename=exit@2",
        "rekey::after_manifest_commit=exit@1",
        "rekey::after_manifest_commit=exit@2",
        // Old segments being deleted, and the manifest that forgets them.
        "compaction::after_delete_obsolete=exit@1",
        "compaction::after_delete_obsolete=exit@9",
        "compaction::after_delete_obsolete=exit@20",
        "manifest::before_rename=exit@3",
        "manifest::after_rename=exit@3",
        "rekey::before_wal_reclaim=exit@1",
        // The old data key is removed from the KEYRING.
        "keyring::before_rename=exit@1",
        "keyring::after_rename=exit@1",
    ];
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for failpoint in CASES {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let write = |e: &Engine, b: usize| {
            let batch = (0..PER_BATCH).map(|j| event(b, j)).collect();
            e.write_batch_idempotent(&tenant(), batch, key(b)).unwrap()
        };
        let e = Engine::open(encrypted_opts(dir)).unwrap();
        for b in 0..N {
            assert_eq!(write(&e, b).commit_seq, b as u64 + 1);
            if b < SEGMENTS {
                e.flush().unwrap();
            }
        }
        drop(e);
        stratadb_storage::rotate_data_keys(&[dir], &provider()).unwrap();

        run_killed("rekey_child", REKEY_DIR_ENV, dir, failpoint);

        let ring = || {
            let ring = stratadb_crypto::Keyring::load(dir, &provider());
            ring.unwrap().unwrap().dek_ids()
        };
        // Only the last step takes the key away.
        let gone = failpoint.starts_with("keyring::after_rename");
        assert_eq!(ring(), if gone { vec![2] } else { vec![1, 2] });
        let all: BTreeMap<_, _> = (0..N).map(|b| (b, (0..PER_BATCH).collect())).collect();
        assert_eq!(recovered_with(encrypted_opts(dir)), all, "{failpoint}");
        let e = Engine::open(encrypted_opts(dir)).unwrap();
        e.verify().unwrap();
        e.rewrite_to_active_key(&mut |_| {}).unwrap();
        drop(e);
        let r = stratadb_storage::remove_unused_data_keys(dir, &provider()).unwrap();
        assert!(r.kept.is_empty(), "{failpoint}: {r:?}");
        assert_eq!(ring(), [2], "{failpoint}");
        assert!(!dir.join("quarantine").exists(), "{failpoint}");
        assert_eq!(recovered_with(encrypted_opts(dir)), all, "{failpoint}");
        let e = Engine::open(encrypted_opts(dir)).unwrap();
        e.verify().unwrap();
        for b in 0..N {
            let r = write(&e, b);
            assert!(r.duplicate, "{failpoint}: retry of batch {b}");
            assert_eq!(r.commit_seq, b as u64 + 1, "{failpoint}");
        }
        assert_eq!(write(&e, N).commit_seq, N as u64 + 1, "{failpoint}");
    }
}

const ROTATE_DIR_ENV: &str = "STRATADB_CRASH_ROTATE_DIR";

/// Child: `strata keys rotate-dek` (`$DIR/dek` exists) or `rotate-kek` of the
/// databases `$DIR/db` and `$DIR/log`.
#[test]
fn rotate_child() {
    let Ok(dir) = std::env::var(ROTATE_DIR_ENV) else {
        return;
    };
    rotate_both(Path::new(&dir)).expect("child rotate");
    println!("DONE");
}

fn rotate_both(root: &Path) -> stratadb_common::Result<Vec<bool>> {
    let new = stratadb_crypto::StaticKeyProvider(stratadb_crypto::SecretKey::from_bytes([8; 32]));
    let dirs = [root.join("db"), root.join("log")];
    let dirs = [dirs[0].as_path(), dirs[1].as_path()];
    let r = if root.join("dek").exists() {
        stratadb_storage::rotate_data_keys(&dirs, &provider())
    } else {
        stratadb_storage::rotate_key_encryption_key(&dirs, &provider(), &new)
    };
    Ok(r?.into_iter().map(|r| r.unwrap().rotated).collect())
}

/// A rotation changes the KEYRING of the database and the one of its query
/// log, one after the other. Killed anywhere, each opens with the old or the
/// new key, and repeating the command rotates exactly what is missing.
#[test]
fn crash_while_rotating_keys_of_two_databases() {
    use stratadb_crypto::{Keyring, SecretKey, StaticKeyProvider};
    // What the second run has left to do; `None`: nothing (an error for the
    // key-encryption key, another rotation for the data key).
    const CASES: &[(&str, Option<[bool; 2]>)] = &[
        ("keyring::before_rename=exit@1", Some([true, true])),
        ("keyring::after_rename=exit@1", Some([false, true])),
        ("keyring::before_rename=exit@2", Some([false, true])),
        ("keyring::after_rename=exit@2", None),
    ];
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for dek in [true, false] {
        for (failpoint, second) in CASES {
            let what = format!("{failpoint}, data key: {dek}");
            let root = tempfile::tempdir().unwrap();
            let root = root.path();
            if dek {
                std::fs::create_dir(root.join("dek")).unwrap();
            }
            for name in ["db", "log"] {
                let e = Engine::open(encrypted_opts(&root.join(name))).unwrap();
                e.write_batch(&tenant(), vec![event(0, 0)]).unwrap();
            }
            run_killed("rotate_child", ROTATE_DIR_ENV, root, failpoint);
            let open = |name: &str| {
                let dir = root.join(name);
                let mut o = encrypted_opts(&dir);
                if Keyring::load(&dir, &provider()).is_err() {
                    let new = StaticKeyProvider(SecretKey::from_bytes([8; 32]));
                    o.encryption = Some(std::sync::Arc::new(new));
                }
                (recovered_with(o).len(), Keyring::path(&dir))
            };
            match (rotate_both(root), second) {
                (Ok(did), Some(want)) => assert_eq!(did, want, "{what}"),
                (Ok(did), None) => assert!(dek && did == [true, true], "{what}: {did:?}"),
                (Err(e), None) => assert!(!dek, "{what}: {e}"),
                (Err(e), Some(_)) => panic!("{what}: {e}"),
            }
            for name in ["db", "log"] {
                let (batches, keyring) = open(name);
                assert_eq!(batches, 1, "{what}: {name}");
                assert!(!stratadb_common::fsutil::tmp_path(&keyring).exists());
                if !dek {
                    assert!(
                        Keyring::load(&root.join(name), &provider()).is_err(),
                        "{what}: {name} is still under the old key"
                    );
                }
            }
        }
    }
}

const SPILL_DIR_ENV: &str = "STRATADB_CRASH_SPILL_DIR";
const SECRET: &[u8] = b"a customer's words";

/// Child: a query that writes temporary files until it is killed. A no-op
/// unless launched by `killed_while_spilling`.
#[test]
fn spill_child() {
    let Ok(dir) = std::env::var(SPILL_DIR_ENV) else {
        return;
    };
    let e = Engine::open(encrypted_opts(Path::new(&dir))).expect("child open");
    let q = e.spill_area().query(1 << 30, 1 << 30);
    let files = [q.create().expect("create"), q.create().expect("create")];
    for i in 0..100 {
        files[i % 2].append(SECRET).expect("append");
    }
    drop(files);
    println!("DONE");
}

/// Temporary files of a killed process are unreadable without its memory, are
/// removed when the database is opened again, and nothing else is.
#[test]
#[allow(clippy::disallowed_methods)] // looks into the files a killed process left
fn killed_while_spilling() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    {
        let e = Engine::open(encrypted_opts(dir)).unwrap();
        e.write_batch_idempotent(&tenant(), vec![event(0, 0)], key(0))
            .unwrap();
    }
    let all = recovered_with(encrypted_opts(dir));
    let spill = dir.join("spill");
    let names = || -> BTreeSet<String> {
        std::fs::read_dir(&spill)
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    for failpoint in ["spill::create=exit@2", "spill::write=exit@21"] {
        run_killed("spill_child", SPILL_DIR_ENV, dir, failpoint);
        let left = names();
        assert!(!left.is_empty(), "{failpoint}: nothing was left");
        for n in &left {
            let bytes = std::fs::read(spill.join(n)).unwrap();
            assert!(
                !bytes.windows(SECRET.len()).any(|w| w == SECRET),
                "{failpoint}: {n} is readable"
            );
        }
        std::fs::write(spill.join("mine.txt"), "keep").unwrap();
        let e = Engine::open(encrypted_opts(dir)).unwrap();
        assert_eq!(e.open_report().tmp_files_removed, left.len(), "{failpoint}");
        assert_eq!(names(), BTreeSet::from(["mine.txt".to_owned()]));
        std::fs::remove_file(spill.join("mine.txt")).unwrap();
        drop(e);
        assert_eq!(recovered_with(encrypted_opts(dir)), all, "{failpoint}");
    }
}
