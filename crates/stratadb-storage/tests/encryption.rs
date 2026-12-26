//! Encryption at rest through the engine (spec §18.6, §19.4; ADR-0024).
#![allow(clippy::disallowed_methods)] // tests read and corrupt files on purpose, bypassing the I/O engine
#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::path::Path;
use std::sync::Arc;

use stratadb_common::{ErrorKind, TenantId};
use stratadb_crypto::{KeyProvider, Keyring, SecretKey, StaticKeyProvider};
use stratadb_schema::{Event, Value};
use stratadb_storage::{
    restore_backup, verify_backup, CompactionOptions, Durability, Engine, EngineOptions,
    IdempotencyKey, OfflineSegments, RetentionPolicy, ENCRYPTED_TAIL,
};

/// A marker that must never appear in clear on disk once encrypted.
const SECRET: &str = "CARD-4111-1111-1111-1111";

fn tenant() -> TenantId {
    TenantId::new("enc").unwrap()
}

fn key(b: u8) -> Arc<dyn KeyProvider> {
    Arc::new(StaticKeyProvider(SecretKey::from_bytes([b; 32])))
}

fn opts(dir: &Path, k: Option<Arc<dyn KeyProvider>>) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.flush_on_close = false;
    o.wal.durability = Durability::Sync;
    o.wal.segment_max_bytes = 4096;
    o.encryption = k;
    o.compaction = CompactionOptions {
        min_inputs: 2,
        ..CompactionOptions::default()
    };
    o
}

fn batch(from: i64, n: i64) -> Vec<Event> {
    let now = stratadb_common::time::now_unix_nanos();
    (from..from + n)
        .map(|i| {
            let mut e = Event::new(tenant(), now - 1_000_000 * (1000 - i), now);
            e.event_id = Some(format!("e{i}"));
            e.body = Some(Value::from(format!("{SECRET} payment {i}")));
            e.attributes
                .insert("card".into(), Value::from(format!("{SECRET}-{i}")));
            e
        })
        .collect()
}

fn ids(e: &Engine) -> Vec<String> {
    let mut v: Vec<String> = e
        .snapshot(&tenant())
        .scan_all()
        .unwrap()
        .into_iter()
        .map(|(_, _, ev)| ev.event_id.unwrap())
        .collect();
    v.sort();
    v
}

/// An encrypted directory created by one process (`strata init`) and opened by
/// the next starts on a WAL segment that replaced an empty one. The first flush
/// must not delete that segment: it holds the acknowledged writes that follow.
#[test]
fn writes_after_the_first_flush_survive_a_crash() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    drop(Engine::open(opts(&dir, Some(key(1)))).unwrap());
    let e = Engine::open(opts(&dir, Some(key(1)))).unwrap();
    e.write_batch(&tenant(), batch(0, 1)).unwrap();
    e.flush().unwrap();
    e.write_batch(&tenant(), batch(1, 1)).unwrap();
    // Killed: no shutdown work runs, and the lock goes with the process.
    std::mem::forget(e);
    std::fs::remove_file(dir.join("LOCK")).unwrap();
    let e = Engine::open(opts(&dir, Some(key(1)))).unwrap();
    assert_eq!(ids(&e), ["e0", "e1"]);
}

/// Every file under `dir` whose bytes contain the marker.
fn plaintext_files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if std::fs::read(&p)
                .unwrap()
                .windows(SECRET.len())
                .any(|w| w == SECRET.as_bytes())
            {
                out.push(p.display().to_string());
            }
        }
    }
    out
}

fn expect_kind(r: stratadb_common::Result<Engine>, kind: ErrorKind) -> String {
    let e = r.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), kind, "{e}");
    e.to_string()
}

#[test]
fn encrypted_database_never_stores_plaintext() {
    let d = tempfile::tempdir().unwrap();
    {
        let e = Engine::open(opts(d.path(), Some(key(1)))).unwrap();
        e.write_batch(&tenant(), batch(0, 40)).unwrap();
        e.flush().unwrap();
        e.write_batch(&tenant(), batch(40, 40)).unwrap();
        e.flush().unwrap();
        e.compact().unwrap();
        e.write_batch(&tenant(), batch(80, 20)).unwrap(); // stays in the WAL
    }
    assert!(Keyring::exists(d.path()));
    assert_eq!(plaintext_files(d.path()), Vec::<String>::new());
    let e = Engine::open(opts(d.path(), Some(key(1)))).unwrap();
    assert_eq!(e.open_report().rows_recovered_from_wal, 20);
    assert_eq!(ids(&e).len(), 100);
    drop(e);
    // Full checksum verification of every (sealed) segment.
    let mut o = opts(d.path(), Some(key(1)));
    o.verify_segments_on_open = true;
    drop(Engine::open(o).unwrap());
    // Without the key, or with another key: refused, never misread.
    let msg = expect_kind(
        Engine::open(opts(d.path(), None)),
        ErrorKind::PermissionDenied,
    );
    assert!(msg.contains("encrypted"), "{msg}");
    let msg = expect_kind(
        Engine::open(opts(d.path(), Some(key(2)))),
        ErrorKind::PermissionDenied,
    );
    assert!(msg.contains("not the key-encryption key"), "{msg}");
}

#[test]
fn enabling_encryption_on_existing_data_and_upgrading() {
    let d = tempfile::tempdir().unwrap();
    {
        let e = Engine::open(opts(d.path(), None)).unwrap();
        e.write_batch(&tenant(), batch(0, 30)).unwrap();
        e.flush().unwrap();
        e.write_batch(&tenant(), batch(30, 10)).unwrap();
    }
    assert!(!plaintext_files(d.path()).is_empty());
    let e = Engine::open(opts(d.path(), Some(key(1)))).unwrap();
    assert_eq!(ids(&e).len(), 40, "plaintext data stays readable");
    e.write_batch(&tenant(), batch(40, 10)).unwrap();
    e.flush().unwrap(); // reclaims the plaintext WAL segments
    let up = e.upgrade_segments(true).unwrap();
    assert_eq!(up.segments_upgraded, 0, "dry run");
    let up = e.upgrade_segments(false).unwrap();
    assert!(up.segments_upgraded >= 1, "{up:?}");
    // The replaced plaintext segment is deleted at once, not kept for the
    // obsolete lifetime (it would leave readable data on disk). Checked by
    // name: compression can hide the secret's bytes from a content scan.
    let first = d
        .path()
        .join("segments")
        .join(tenant().as_str())
        .join(format!("seg-{:020}.sseg", 1));
    assert!(!first.exists(), "{} still exists", first.display());
    assert_eq!(ids(&e).len(), 50);
    drop(e);
    assert_eq!(
        plaintext_files(d.path()),
        Vec::<String>::new(),
        "after upgrade no plaintext remains"
    );
    let e = Engine::open(opts(d.path(), Some(key(1)))).unwrap();
    assert_eq!(ids(&e).len(), 50);
}

fn idem(i: u8) -> Option<IdempotencyKey> {
    Some(IdempotencyKey::new(format!("k{i}"), [i; 32]).unwrap())
}

/// The process of `e` is killed: no shutdown work runs, the lock goes.
fn kill(e: Engine, dir: &Path) {
    std::mem::forget(e);
    std::fs::remove_file(dir.join("LOCK")).unwrap();
}

/// The upgrade that encrypts a directory leaves nothing in the clear: not in
/// the WAL (whether or not its rows are in segments already), not in leftover
/// temporary files. What only the deleted WAL files held, the sequence
/// position and the idempotency keys, survives.
#[test]
fn encryption_upgrade_leaves_no_plaintext() {
    for flushed in [false, true] {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("db");
        let e = Engine::open(opts(&dir, None)).unwrap();
        let mut seqs = Vec::new();
        for i in 0..20 {
            let r = e
                .write_batch_idempotent(&tenant(), batch(i.into(), 1), idem(i))
                .unwrap();
            seqs.push(r.commit_seq);
            if i == 9 {
                e.flush().unwrap();
            }
        }
        if flushed {
            e.flush().unwrap();
        }
        assert!(e.stats().wal.segments >= 1);
        kill(e, &dir);
        let segments = dir.join("segments").join(tenant().as_str());
        for leftover in [
            dir.join("MANIFEST.tmp"),
            dir.join("wal").join("wal-00000000000000000099.log.tmp"),
            segments.join("seg-00000000000000000099.sseg.tmp"),
        ] {
            std::fs::write(leftover, SECRET).unwrap();
        }

        let e = Engine::open(opts(&dir, Some(key(1)))).unwrap();
        let r = e.upgrade_segments(false).unwrap();
        assert!(r.segments_upgraded >= 1, "{r:?}");
        assert_eq!(e.stats().wal.segments, 1, "only the active WAL segment");
        // By content, and by header: compression can hide the secret.
        assert_eq!(plaintext_files(&dir), Vec::<String>::new());
        let left = stratadb_storage::plaintext_files(&dir).unwrap();
        assert!(left.is_empty(), "flushed: {flushed}: {left:?}");
        // Nothing depends on work after the upgrade.
        kill(e, &dir);

        let e = Engine::open(opts(&dir, Some(key(1)))).unwrap();
        assert_eq!(ids(&e).len(), 20);
        for (i, seq) in (0..20).zip(&seqs) {
            let r = e
                .write_batch_idempotent(&tenant(), batch(i.into(), 1), idem(i))
                .unwrap();
            assert!(r.duplicate, "retry of batch {i}");
            assert_eq!(r.commit_seq, *seq);
        }
        let r = e.write_batch(&tenant(), batch(20, 1)).unwrap();
        assert_eq!(r.commit_seq, seqs[19] + 1);
        assert_eq!(ids(&e).len(), 21);
        e.verify().unwrap();
    }
}

/// Files in `quarantine/` may be the only copy of some events: the upgrade
/// does not delete them, and `plaintext_files` names the plaintext ones.
#[test]
fn quarantined_plaintext_is_reported_not_deleted() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let e = Engine::open(opts(dir, None)).unwrap();
    e.write_batch(&tenant(), batch(0, 5)).unwrap();
    e.flush().unwrap();
    let segment = |id: u64| {
        dir.join("segments/enc")
            .join(stratadb_segment::segment_file_name(id))
    };
    let plain = std::fs::read(segment(1)).unwrap();
    drop(e);
    let e = Engine::open(opts(dir, Some(key(1)))).unwrap();
    assert_eq!(e.upgrade_segments(false).unwrap().segments_upgraded, 1);
    let sealed = std::fs::read(segment(2)).unwrap();
    drop(e);
    let q = dir.join("quarantine");
    std::fs::create_dir(&q).unwrap();
    std::fs::write(q.join("enc-seg-1.sseg"), &plain).unwrap();
    std::fs::write(q.join("enc-seg-2.sseg"), &sealed).unwrap();
    std::fs::write(q.join("wal-1.log.from-64.1"), &plain[100..200]).unwrap();
    std::fs::write(
        q.join(format!("wal-2.log{ENCRYPTED_TAIL}96.1")),
        &sealed[100..200],
    )
    .unwrap();
    let e = Engine::open(opts(dir, Some(key(1)))).unwrap();
    e.upgrade_segments(false).unwrap();
    drop(e);
    let mut left = stratadb_storage::plaintext_files(dir).unwrap();
    left.sort();
    assert_eq!(
        left,
        [q.join("enc-seg-1.sseg"), q.join("wal-1.log.from-64.1")]
    );
}

/// With no segment to rewrite nothing else commits the manifest, which holds
/// tenant names and retention policies.
#[test]
fn encryption_upgrade_of_an_empty_database_seals_the_manifest() {
    let d = tempfile::tempdir().unwrap();
    let policy = RetentionPolicy {
        max_age_ms: 3_600_000,
        hold: false,
    };
    let e = Engine::open(opts(d.path(), None)).unwrap();
    e.set_retention(&tenant(), Some(policy)).unwrap();
    drop(e);
    let e = Engine::open(opts(d.path(), Some(key(1)))).unwrap();
    e.upgrade_segments(false).unwrap();
    let left = stratadb_storage::plaintext_files(d.path()).unwrap();
    assert!(left.is_empty(), "{left:?}");
    drop(e);
    let e = Engine::open(opts(d.path(), Some(key(1)))).unwrap();
    assert_eq!(e.retention_policies().get(&tenant()), Some(&policy));
}

/// Looking without an engine changes nothing: no KEYRING for a key given for a
/// plaintext directory, no new WAL segment. The answers are the engine's.
#[test]
fn offline_segments_write_nothing() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("db");
    let missing = OfflineSegments::open(opts(&dir, None)).unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::NotFound);
    assert!(!dir.exists());
    let e = Engine::open(opts(&dir, None)).unwrap();
    for i in 0..3 {
        e.write_batch(&tenant(), batch(i, 1)).unwrap();
        if i < 2 {
            e.flush().unwrap();
        }
    }
    let busy = OfflineSegments::open(opts(&dir, None)).unwrap_err();
    assert_eq!(busy.kind(), ErrorKind::Unavailable, "{busy}");
    let (indexes, plan) = (e.indexes(true).unwrap(), e.upgrade_segments(true).unwrap());
    drop(e);

    let files = || {
        let mut all = Vec::new();
        let mut dirs = vec![dir.clone()];
        while let Some(d) = dirs.pop() {
            for f in std::fs::read_dir(d).unwrap() {
                let p = f.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                } else {
                    all.push((p.clone(), std::fs::read(&p).unwrap()));
                }
            }
        }
        all.sort();
        all
    };
    let before = files();
    let off = OfflineSegments::open(opts(&dir, None)).unwrap();
    assert_eq!(off.verify().unwrap(), 2);
    assert_eq!(off.indexes(true).unwrap(), indexes);
    assert_eq!(off.upgrade_plan(), plan);
    assert_eq!(off.upgrade_plan().segments_to_upgrade, 0);
    drop(off);
    let off = OfflineSegments::open(opts(&dir, Some(key(1)))).unwrap();
    assert_eq!(off.upgrade_plan().segments_to_upgrade, 2);
    drop(off);
    assert!(files() == before, "files changed");
}

#[test]
fn key_rotation() {
    let d = tempfile::tempdir().unwrap();
    {
        let e = Engine::open(opts(d.path(), Some(key(1)))).unwrap();
        e.write_batch(&tenant(), batch(0, 20)).unwrap();
        e.flush().unwrap();
    }
    // Offline rotation: new active DEK, then a new KEK.
    let mut k = Keyring::load(d.path(), key(1).as_ref()).unwrap().unwrap();
    assert_eq!(k.rotate_dek(d.path()).unwrap(), 2);
    k.rotate_kek(d.path(), key(3).as_ref()).unwrap();
    expect_kind(
        Engine::open(opts(d.path(), Some(key(1)))),
        ErrorKind::PermissionDenied,
    );
    let e = Engine::open(opts(d.path(), Some(key(3)))).unwrap();
    e.write_batch(&tenant(), batch(20, 20)).unwrap();
    e.flush().unwrap();
    assert_eq!(
        ids(&e).len(),
        40,
        "old (DEK 1) and new (DEK 2) segments readable"
    );
    e.compact().unwrap();
    assert_eq!(ids(&e).len(), 40);
    drop(e);
    assert_eq!(plaintext_files(d.path()), Vec::<String>::new());
}

#[test]
fn encrypted_backup_verify_and_restore() {
    let d = tempfile::tempdir().unwrap();
    let data = d.path().join("data");
    let bk = d.path().join("bk");
    {
        let e = Engine::open(opts(&data, Some(key(1)))).unwrap();
        e.write_batch(&tenant(), batch(0, 30)).unwrap();
        e.backup(&bk).unwrap();
    }
    assert_eq!(plaintext_files(&bk), Vec::<String>::new());
    assert!(bk.join("KEYRING").exists());
    let err = verify_backup(&bk, None).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{err}");
    assert!(verify_backup(&bk, Some(key(2).as_ref())).is_err());
    verify_backup(&bk, Some(key(1).as_ref())).unwrap();
    assert!(restore_backup(&bk, &d.path().join("r0"), None).is_err());
    assert!(restore_backup(&bk, &d.path().join("r1"), Some(key(2))).is_err());
    let r = restore_backup(&bk, &d.path().join("r2"), Some(key(1))).unwrap();
    assert_eq!(r.rows, 30);
    let e = Engine::open(opts(&d.path().join("r2"), Some(key(1)))).unwrap();
    assert_eq!(ids(&e).len(), 30);
}

#[test]
fn tampering_with_sealed_files_is_detected() {
    let d = tempfile::tempdir().unwrap();
    {
        let e = Engine::open(opts(d.path(), Some(key(1)))).unwrap();
        e.write_batch(&tenant(), batch(0, 50)).unwrap();
        e.flush().unwrap();
    }
    let seg_dir = d.path().join("segments").join("enc");
    let seg = std::fs::read_dir(&seg_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let orig = std::fs::read(&seg).unwrap();
    for at in [100, orig.len() / 2, orig.len() - 3] {
        let mut x = orig.clone();
        x[at] ^= 0x10;
        std::fs::write(&seg, &x).unwrap();
        let mut o = opts(d.path(), Some(key(1)));
        o.verify_segments_on_open = true;
        let r = Engine::open(o);
        expect_kind(r, ErrorKind::Corruption);
    }
    std::fs::write(&seg, &orig).unwrap();
    let man = d.path().join("MANIFEST");
    let morig = std::fs::read(&man).unwrap();
    let mut x = morig.clone();
    let n = x.len();
    x[n - 5] ^= 1;
    std::fs::write(&man, &x).unwrap();
    expect_kind(
        Engine::open(opts(d.path(), Some(key(1)))),
        ErrorKind::Corruption,
    );
    std::fs::write(&man, &morig).unwrap();
    assert_eq!(
        ids(&Engine::open(opts(d.path(), Some(key(1)))).unwrap()).len(),
        50
    );
}

/// Key of the golden encrypted fixture (test-only; never use elsewhere).
const FIXTURE_KEY: [u8; 32] = [0x5a; 32];

fn fixture_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/encrypted-v1")
}

fn fixture_batch(from: i64, n: i64) -> Vec<Event> {
    // Fixed times (the fixture is read years later): ingest = event time.
    (from..from + n)
        .map(|i| {
            let t = 1_795_170_600_000_000_000 + i * 1_000_000_000;
            let mut e = Event::new(tenant(), t, t);
            e.event_id = Some(format!("f{i}"));
            e.body = Some(Value::from(format!("{SECRET} fixture {i}")));
            e
        })
        .collect()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// Golden encrypted data directory: KEYRING, sealed MANIFEST, one sealed
/// segment (events f0..f20) and an encrypted WAL holding f20..f25.
/// Never regenerate it to make a failure go away.
#[test]
fn reads_encrypted_v1_fixture() {
    let src = fixture_dir();
    assert!(
        std::fs::read(src.join("MANIFEST"))
            .unwrap()
            .starts_with(b"STRENC\r\n"),
        "fixture manifest must be sealed"
    );
    assert!(
        !plaintext_files(&src).iter().any(|_| true),
        "fixture holds plaintext"
    );
    let d = tempfile::tempdir().unwrap();
    copy_tree(&src, d.path());
    let k: Arc<dyn KeyProvider> = Arc::new(StaticKeyProvider(SecretKey::from_bytes(FIXTURE_KEY)));
    let mut o = opts(d.path(), Some(k));
    o.verify_segments_on_open = true;
    let e = Engine::open(o).unwrap();
    assert_eq!(e.open_report().rows_recovered_from_wal, 5);
    let evs = e.snapshot(&tenant()).scan_all().unwrap();
    assert_eq!(evs.len(), 25);
    let want = fixture_batch(0, 25);
    for (got, w) in evs.iter().zip(&want) {
        assert_eq!(got.2.event_id, w.event_id);
        assert_eq!(got.2.body, w.body);
        assert_eq!(got.2.event_time, w.event_time);
    }
}

#[test]
#[ignore = "writes tests/fixtures/encrypted-v1; run once when introducing the format"]
fn generate_encrypted_v1_fixture() {
    let out = fixture_dir();
    assert!(!out.exists(), "fixture exists; never regenerate it");
    let tmp = tempfile::tempdir().unwrap();
    let k: Arc<dyn KeyProvider> = Arc::new(StaticKeyProvider(SecretKey::from_bytes(FIXTURE_KEY)));
    {
        let mut o = opts(tmp.path(), Some(k));
        o.wal.segment_max_bytes = 1 << 20;
        let e = Engine::open(o).unwrap();
        e.write_batch(&tenant(), fixture_batch(0, 20)).unwrap();
        e.flush().unwrap();
        e.write_batch(&tenant(), fixture_batch(20, 5)).unwrap();
    }
    std::fs::remove_file(tmp.path().join("LOCK")).unwrap();
    copy_tree(tmp.path(), &out);
}
