//! Rotating keys and moving everything to the newest data key (ADR-0070).
#![allow(clippy::disallowed_methods)] // tests read and corrupt files on purpose, bypassing the I/O engine
#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use stratadb_common::{failpoint, ErrorKind, TenantId};
use stratadb_crypto::{KeyProvider, Keyring, SecretKey, StaticKeyProvider};
use stratadb_schema::{Event, Value};
use stratadb_storage::{
    files_by_key, remove_unused_data_keys, rotate_data_keys, rotate_key_encryption_key, Durability,
    Engine, EngineOptions, FileKey, IdempotencyKey, OfflineSegments,
};

/// Failpoints are process-global; serialize every test in this binary.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn t(s: &str) -> TenantId {
    TenantId::new(s).unwrap()
}

fn key(b: u8) -> Arc<dyn KeyProvider> {
    Arc::new(StaticKeyProvider(SecretKey::from_bytes([b; 32])))
}

fn opts(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.flush_on_close = false;
    o.wal.durability = Durability::Sync;
    o.wal.segment_max_bytes = 2048;
    o.encryption = Some(key(1));
    o.disk_reserve_bytes = 0;
    o.disk_reserve_ratio = 0.0;
    o
}

fn rotate(dir: &Path) -> u32 {
    let r = rotate_data_keys(&[dir], key(1).as_ref()).unwrap();
    r[0].as_ref().unwrap().active_data_key
}

fn batch(tenant: &TenantId, from: i64, n: i64) -> Vec<Event> {
    (from..from + n)
        .map(|i| {
            let mut e = Event::new(tenant.clone(), 1_000 * i, 7);
            e.event_id = Some(format!("e{i}"));
            e.trace_id = Some(format!("trace-{i}"));
            e.service = Some(["api", "web"][(i % 2) as usize].to_owned());
            e.body = Some(Value::from(format!("payment number {i} accepted")));
            e.attributes.insert("order".into(), Value::Int(i * 31));
            if i % 3 == 0 {
                e.attributes
                    .insert("card".into(), Value::from(format!("card-{i}")));
            }
            e
        })
        .collect()
}

fn idem(i: u8) -> Option<IdempotencyKey> {
    Some(IdempotencyKey::new(format!("k{i}"), [i; 32]).unwrap())
}

type Rows = Vec<(u64, u32, Event)>;

fn rows(e: &Engine, tenants: &[TenantId]) -> Vec<Rows> {
    let all = |t| {
        let mut rows = e.snapshot(t).scan_all().unwrap();
        rows.sort_by_key(|(seq, idx, _)| (*seq, *idx));
        rows
    };
    tenants.iter().map(all).collect()
}

/// Every segment's footer (statistics, filters, idempotency keys, key sets,
/// chunk checksums), without its id, with the age and format the manifest has,
/// by tenant and sequence numbers.
fn footers(e: &Engine, tenants: &[TenantId]) -> BTreeMap<(TenantId, u64), String> {
    let mut out = BTreeMap::new();
    for t in tenants {
        for s in e.snapshot(t).segments() {
            let mut f = s.reader.footer().clone();
            f.segment_id = 0;
            let (format, created) = (s.entry.segment_format_version, s.entry.created_ms);
            let all = format!("v{format} of {created}: {f:?}");
            out.insert((t.clone(), f.min_seq), all);
        }
    }
    out
}

fn segment_files(dir: &Path) -> Vec<PathBuf> {
    let all = files_by_key(dir).unwrap().into_iter();
    all.filter(|f| f.kind == "segments")
        .map(|f| f.path)
        .collect()
}

/// The files of `dir` that are not under the data key `active`.
fn others(dir: &Path, active: u32) -> Vec<PathBuf> {
    let all = files_by_key(dir).unwrap().into_iter();
    all.filter(|f| f.key != FileKey::DataKey(active))
        .map(|f| f.path)
        .collect()
}

/// Segments of different ages (one from before encryption, one written by a
/// binary with other index settings), and rows only the WAL holds: all of it
/// moves, and nothing in it changes.
#[test]
fn everything_moves_and_nothing_changes() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let dir = &d.path().join("db");
    let tenants = [t("a"), t("b")];
    let mut n = 0u8;
    let mut seqs = Vec::new();
    let mut write = |e: &Engine, flush: bool| {
        for t in &tenants {
            let r = e
                .write_batch_idempotent(t, batch(t, i64::from(n) * 100, 40), idem(n))
                .unwrap();
            seqs.push((t.clone(), n, r.commit_seq));
        }
        n += 1;
        if flush {
            e.flush().unwrap();
        }
    };
    let mut plain = opts(dir);
    plain.encryption = None;
    let e = Engine::open(plain).unwrap();
    write(&e, true);
    drop(e);
    // What this configuration builds is not what a rebuild today would.
    let mut other = opts(dir);
    other.ngram_enabled = false;
    other.column_stats = false;
    other.bloom_attribute_keys = vec!["card".into()];
    other.segment_shredding = false;
    let e = Engine::open(other).unwrap();
    write(&e, true);
    drop(e);
    assert_eq!(rotate(dir), 2);
    let e = Engine::open(opts(dir)).unwrap();
    write(&e, true);
    write(&e, false);
    drop(e);
    assert_eq!(rotate(dir), 3);

    let plan = OfflineSegments::open(opts(dir))
        .unwrap()
        .key_rewrite_plan()
        .unwrap();
    assert_eq!((plan.active_data_key, plan.segments_to_rewrite), (3, 6));
    let e = Engine::open(opts(dir)).unwrap();
    let (before, old_footers) = (rows(&e, &tenants), footers(&e, &tenants));
    assert_eq!(old_footers.len(), 6);
    let mut seen = Vec::new();
    let done = e
        .rewrite_to_active_key(&mut |r| seen.push(r.segments_rewritten))
        .unwrap();
    assert_eq!((done.segments_rewritten, seen), (6, vec![6]), "{done:?}");
    assert_eq!(done.bytes_rewritten, done.bytes_to_rewrite);
    assert_eq!(others(dir, 3), Vec::<PathBuf>::new());
    assert_eq!(rows(&e, &tenants), before);
    e.verify().unwrap();
    // The rows of the WAL are in two more segments; the others are as before.
    let mut now = footers(&e, &tenants);
    now.retain(|k, _| old_footers.contains_key(k));
    assert_eq!(now, old_footers);
    drop(e);

    let r = remove_unused_data_keys(dir, key(1).as_ref()).unwrap();
    assert_eq!((r.removed, r.kept), (vec![1, 2], vec![]));
    let e = Engine::open(opts(dir)).unwrap();
    assert_eq!(e.open_report().rows_recovered_from_wal, 0);
    assert_eq!(rows(&e, &tenants), before);
    for (t, i, seq) in &seqs {
        let again = batch(t, i64::from(*i) * 100, 40);
        let r = e.write_batch_idempotent(t, again, idem(*i)).unwrap();
        assert!(r.duplicate, "batch {i} of {t}");
        assert_eq!(r.commit_seq, *seq);
    }
    let last = seqs.last().unwrap().2;
    let next = e.write_batch(&tenants[0], batch(&tenants[0], 9_000, 1));
    assert_eq!(next.unwrap().commit_seq, last + 1);
    // Nothing is left to do.
    let done = e
        .rewrite_to_active_key(&mut |_| panic!("no batch"))
        .unwrap();
    assert_eq!(done.segments_to_rewrite, 0);
}

/// Without a segment to rewrite, the manifest and the WAL still move: they are
/// under the old key too.
#[test]
fn an_empty_database_moves_too() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    drop(Engine::open(opts(dir)).unwrap());
    rotate(dir);
    let e = Engine::open(opts(dir)).unwrap();
    let done = e.rewrite_to_active_key(&mut |_| panic!("no batch"));
    assert_eq!(done.unwrap().segments_to_rewrite, 0);
    assert_eq!(others(dir, 2), Vec::<PathBuf>::new());
    drop(e);
    let r = remove_unused_data_keys(dir, key(1).as_ref()).unwrap();
    assert_eq!((r.removed, r.kept), (vec![1], vec![]));
    let e = Engine::open(opts(dir)).unwrap();
    assert!(rows(&e, &[t("a")])[0].is_empty());
}

/// Old segments make room for the next copies: at no time are there more than
/// the segments themselves and one batch of copies.
#[test]
fn segments_are_rewritten_a_few_at_a_time() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let a = t("a");
    let e = Engine::open(opts(dir)).unwrap();
    for i in 0..40 {
        e.write_batch(&a, batch(&a, i, 1)).unwrap();
        e.flush().unwrap();
    }
    drop(e);
    rotate(dir);
    let e = Engine::open(opts(dir)).unwrap();
    let mut seen = Vec::new();
    e.rewrite_to_active_key(&mut |r| {
        assert_eq!(segment_files(dir).len(), 40, "old files are still there");
        let old = others(dir, 2);
        let old = old.iter().filter(|p| p.starts_with(dir.join("segments")));
        assert_eq!(old.count(), 40 - r.segments_rewritten);
        seen.push(r.segments_rewritten);
    })
    .unwrap();
    assert_eq!(seen, [16, 32, 40]);

    // Stopped after the first batch, the next run does the rest.
    drop(e);
    rotate(dir);
    failpoint::set("rekey::after_copy", "error@2");
    let e = Engine::open(opts(dir)).unwrap();
    let stopped = e.rewrite_to_active_key(&mut |_| {});
    failpoint::clear_all();
    assert_eq!(stopped.unwrap_err().kind(), ErrorKind::Io);
    assert_eq!(segment_files(dir).len(), 40, "unpublished copies are gone");
    let done = e.rewrite_to_active_key(&mut |_| {}).unwrap();
    assert_eq!(done.segments_rewritten, 24);
    assert_eq!(rows(&e, &[a])[0].len(), 40);
    assert_eq!(others(dir, 3), Vec::<PathBuf>::new());
}

#[test]
fn a_full_disk_stops_it_before_it_starts() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let a = t("a");
    let e = Engine::open(opts(dir)).unwrap();
    e.write_batch(&a, batch(&a, 0, 5)).unwrap();
    e.flush().unwrap();
    // Not even this one is flushed.
    e.write_batch(&a, batch(&a, 5, 5)).unwrap();
    drop(e);
    rotate(dir);
    let mut full = opts(dir);
    full.disk_reserve_bytes = u64::MAX;
    let before = segment_files(dir);
    let plan = OfflineSegments::open(full.clone())
        .unwrap()
        .key_rewrite_plan()
        .unwrap();
    let err = plan.check_space().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ResourceExhausted);
    assert!(err.to_string().contains("free disk space"), "{err}");
    let e = Engine::open(full).unwrap();
    let err = e.rewrite_to_active_key(&mut |_| {}).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ResourceExhausted);
    assert_eq!(segment_files(dir), before);
}

/// A damaged segment is named, not copied, and stays where it is.
#[test]
fn a_damaged_segment_stops_it() {
    let _serial = serial();
    for encrypted in [true, false] {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let a = t("a");
        let mut o = opts(dir);
        o.encryption = encrypted.then(|| key(1));
        let e = Engine::open(o).unwrap();
        for i in 0..25 {
            e.write_batch(&a, batch(&a, i * 500, 500)).unwrap();
        }
        e.flush().unwrap();
        drop(e);
        if encrypted {
            rotate(dir);
        }
        let damaged = segment_files(dir).remove(0);
        let mut bytes = std::fs::read(&damaged).unwrap();
        // In a block that opening the segment does not read.
        assert!(bytes.len() > 200_000, "{}", bytes.len());
        bytes[70_000] ^= 1;
        std::fs::write(&damaged, &bytes).unwrap();
        let e = Engine::open(opts(dir)).unwrap();
        let err = e.rewrite_to_active_key(&mut |_| {}).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Corruption, "{err}");
        assert!(err.to_string().contains(damaged.to_str().unwrap()), "{err}");
        assert_eq!(segment_files(dir), std::slice::from_ref(&damaged));
        assert_eq!(std::fs::read(&damaged).unwrap(), bytes);
    }
}

/// A key goes only when nothing needs it: not segments, not the WAL, not what
/// was set aside, and not while a file does not tell which key it needs.
#[test]
fn a_needed_data_key_stays() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let d2 = tempfile::tempdir().unwrap();
    let dir = d.path();
    let a = t("a");
    let remove = || remove_unused_data_keys(dir, key(1).as_ref()).unwrap();
    // Key 1: a segment, its copy in quarantine/ later. Key 2: the WAL.
    let e = Engine::open(opts(dir)).unwrap();
    e.write_batch(&a, batch(&a, 0, 5)).unwrap();
    e.flush().unwrap();
    drop(e);
    rotate(dir);
    let e = Engine::open(opts(dir)).unwrap();
    e.write_batch(&a, batch(&a, 5, 5)).unwrap();
    drop(e);
    rotate(dir);
    rotate(dir);
    let r = remove();
    // Key 3 was never used.
    assert_eq!((r.removed, r.kept), (vec![3], vec![1, 2]));
    let segment = segment_files(dir).remove(0);
    assert!(r.needed_by.contains(&segment), "{:?}", r.needed_by);
    let of_wal = |p: &PathBuf| p.starts_with(dir.join("wal"));
    assert!(r.needed_by.iter().any(of_wal), "{:?}", r.needed_by);

    let q = dir.join("quarantine");
    std::fs::create_dir_all(q.join("checked")).unwrap();
    let aside = q.join("checked/a-seg-00000000000000000001.sseg");
    std::fs::copy(&segment, &aside).unwrap();
    let e = Engine::open(opts(dir)).unwrap();
    e.rewrite_to_active_key(&mut |_| {}).unwrap();
    drop(e);
    assert!(aside.exists(), "may be the only copy");
    let r = remove();
    assert_eq!((r.removed, r.kept), (vec![2], vec![1]));
    assert_eq!(r.needed_by, std::slice::from_ref(&aside));

    for name in ["wal-1.log.encrypted-from-96.1", "note.txt"] {
        std::fs::rename(&aside, d.path().join("away")).unwrap();
        std::fs::write(q.join(name), b"something").unwrap();
        let r = remove();
        assert_eq!((r.removed, r.kept), (vec![], vec![1]), "{name}");
        assert_eq!(r.needed_by, [q.join(name)]);
        std::fs::remove_file(q.join(name)).unwrap();
        std::fs::rename(d.path().join("away"), &aside).unwrap();
    }
    // Wherever it was moved to in the directory, also behind a link, and when
    // the disk that a link leads to is not there.
    let nested = dir.join("segments/a/aside");
    std::fs::create_dir(&nested).unwrap();
    let nested = nested.join("1.sseg");
    std::fs::rename(&aside, &nested).unwrap();
    let r = remove();
    assert_eq!((r.removed, r.kept), (vec![], vec![1]));
    assert_eq!(r.needed_by, std::slice::from_ref(&nested));
    std::fs::rename(&nested, d2.path().join("1.sseg")).unwrap();
    std::fs::rename(&q, d2.path().join("q")).unwrap();
    let link = |to: &str, from: &Path| std::os::unix::fs::symlink(d2.path().join(to), from);
    let in_wal = dir.join("wal/old");
    for (to, from) in [("absent", &q), ("1.sseg", &in_wal), ("q", &in_wal)] {
        link(to, from).unwrap();
        let r = remove();
        assert_eq!((r.removed, r.kept), (vec![], vec![1]), "{to}");
        assert_eq!(r.needed_by, std::slice::from_ref(from));
        std::fs::remove_file(from).unwrap();
    }
    // An engine keeps the directory locked.
    let e = Engine::open(opts(dir)).unwrap();
    let busy = remove_unused_data_keys(dir, key(1).as_ref()).unwrap_err();
    assert_eq!(busy.kind(), ErrorKind::Unavailable);
    drop(e);
    let r = remove();
    assert_eq!((r.removed, r.kept), (vec![1], vec![]));
    assert_eq!(rows(&Engine::open(opts(dir)).unwrap(), &[a])[0].len(), 10);
}

/// Two directories as the server has them: the database, and its query log.
fn two(root: &Path) -> [PathBuf; 2] {
    let dirs = [root.join("db"), root.join("db/system/query_log")];
    for d in &dirs {
        let e = Engine::open(opts(d)).unwrap();
        e.write_batch(&t("a"), batch(&t("a"), 0, 3)).unwrap();
        e.flush().unwrap();
    }
    dirs
}

fn rows_with(dir: &Path, k: Arc<dyn KeyProvider>) -> usize {
    let mut o = opts(dir);
    o.encryption = Some(k);
    rows(&Engine::open(o).unwrap(), &[t("a")])[0].len()
}

/// A data key rotation that fails after the first KEYRING leaves two usable
/// databases, and the next run rotates only the other one.
#[test]
fn a_data_key_rotation_that_stopped_is_finished_by_the_next() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let dirs = two(d.path());
    let paths = [dirs[0].as_path(), dirs[1].as_path(), Path::new("/absent")];
    let run = || {
        let r = rotate_data_keys(&paths, key(1).as_ref())?;
        assert!(r[2].is_none());
        let state = |i: usize| r[i].as_ref().map(|r| (r.rotated, r.active_data_key));
        Ok::<_, stratadb_common::Error>([state(0).unwrap(), state(1).unwrap()])
    };
    failpoint::set("keyring::before_rename", "error@2");
    let err = run().unwrap_err();
    failpoint::clear_all();
    assert_eq!(err.kind(), ErrorKind::Io);
    let text = err.to_string();
    assert!(text.contains("repeat the same command"), "{text}");
    assert!(text.contains(dirs[1].to_str().unwrap()), "{text}");
    assert_eq!(run().unwrap(), [(false, 2), (true, 2)]);
    // Complete: another run is a request for another rotation.
    assert_eq!(run().unwrap(), [(true, 3), (true, 3)]);
    // A database that nothing was written to since keeps its unused key.
    assert_eq!(rows_with(&dirs[0], key(1)), 3);
    assert_eq!(run().unwrap(), [(true, 4), (false, 3)]);
    for dir in &dirs {
        assert_eq!(rows_with(dir, key(1)), 3);
    }
}

/// The same for the key-encryption key: what is under the new key already is
/// left alone, and until the second run each directory opens with its key.
#[test]
fn a_key_encryption_key_rotation_that_stopped_is_finished_by_the_next() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let dirs = two(d.path());
    let paths = [dirs[0].as_path(), dirs[1].as_path()];
    let run = || {
        rotate_key_encryption_key(&paths, key(1).as_ref(), key(2).as_ref()).map(|r| {
            r.into_iter()
                .map(|r| r.unwrap().rotated)
                .collect::<Vec<_>>()
        })
    };
    // A key that opens neither: nothing changes.
    let wrong = rotate_key_encryption_key(&paths, key(8).as_ref(), key(9).as_ref());
    assert_eq!(wrong.unwrap_err().kind(), ErrorKind::PermissionDenied);
    failpoint::set("keyring::before_rename", "error@2");
    let err = run().unwrap_err();
    failpoint::clear_all();
    assert!(err.to_string().contains("repeat the same command"), "{err}");
    assert_eq!(rows_with(&dirs[0], key(2)), 3);
    assert_eq!(rows_with(&dirs[1], key(1)), 3);
    assert_eq!(run().unwrap(), [false, true]);
    assert_eq!(run().unwrap_err().kind(), ErrorKind::InvalidInput);
    for dir in &dirs {
        assert_eq!(rows_with(dir, key(2)), 3);
        assert!(Keyring::load(dir, key(1).as_ref()).is_err());
    }
}
