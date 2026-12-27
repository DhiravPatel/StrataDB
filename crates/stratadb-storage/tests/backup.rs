//! Backup / restore drills (spec §19.4). "A backup feature is not complete
//! until restore drills pass."
#![allow(clippy::disallowed_methods)] // tests read and corrupt files on purpose, bypassing the I/O engine
#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use stratadb_common::{ErrorKind, TenantId};
use stratadb_schema::Event;
use stratadb_storage::{
    check_backup, restore_backup, verify_backup, Durability, Engine, EngineOptions,
};

/// Failpoints are process-global; serialize every test in this binary.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn t(s: &str) -> TenantId {
    TenantId::new(s).unwrap()
}

fn opts(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::GroupCommit {
        max_delay: std::time::Duration::from_micros(200),
    };
    o.compaction.min_inputs = 2;
    o
}

fn ev(tenant: &TenantId, id: String) -> Event {
    let mut e = Event::new(tenant.clone(), 0, 0);
    e.event_id = Some(id);
    e
}

fn ids(e: &Engine, tenant: &TenantId) -> BTreeSet<String> {
    e.snapshot(tenant)
        .scan_all()
        .unwrap()
        .into_iter()
        .map(|(_, _, ev)| ev.event_id.unwrap())
        .collect()
}

#[test]
fn backup_under_load_restores_consistent_point() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let (a, b) = (t("a"), t("b"));
    let e = Arc::new(Engine::open(opts(&root.path().join("live"))).unwrap());
    for i in 0..5 {
        e.write_batch(&a, (0..20).map(|j| ev(&a, format!("a{i}-{j}"))).collect())
            .unwrap();
        e.write_batch(&b, vec![ev(&b, format!("b{i}"))]).unwrap();
        e.flush().unwrap();
    }
    let acked_before: BTreeSet<String> = ids(&e, &a);
    // Concurrent writer + compaction while the backup runs.
    let stop = Arc::new(AtomicBool::new(false));
    let bg = {
        let (e, a, stop) = (Arc::clone(&e), a.clone(), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                e.write_batch(&a, vec![ev(&a, format!("late{n}"))]).unwrap();
                if n % 10 == 0 {
                    e.flush().unwrap();
                    e.compact().unwrap();
                }
                n += 1;
            }
        })
    };
    let dest = root.path().join("backup-1");
    let report = e.backup(&dest).unwrap();
    stop.store(true, Ordering::Relaxed);
    bg.join().unwrap();
    assert!(report.rows >= 105, "{report:?}");

    let bm = verify_backup(&dest, None).unwrap();
    assert_eq!(bm.manifest_version, report.manifest_version);
    assert!(!dest.join("auth").exists(), "tokens must not be in backups");

    // Restore to a clean directory ("different machine").
    let target = root.path().join("restored");
    let r = restore_backup(&dest, &target, None).unwrap();
    assert_eq!(r.rows, report.rows);
    let re = Engine::open(opts(&target)).unwrap();
    let restored = ids(&re, &a);
    assert!(
        acked_before.is_subset(&restored),
        "acknowledged-before-backup data missing"
    );
    assert_eq!(ids(&re, &b).len(), 5);
    assert_eq!(re.open_report().rows_recovered_from_wal, 0);
    re.verify().unwrap();
    // The restored database accepts writes and can itself be backed up.
    re.write_batch(&a, vec![ev(&a, "post-restore".into())])
        .unwrap();
    re.backup(&root.path().join("backup-2")).unwrap();
}

#[test]
fn corruption_and_tampering_are_detected() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let a = t("a");
    let e = Engine::open(opts(&root.path().join("live"))).unwrap();
    e.write_batch(&a, (0..50).map(|j| ev(&a, format!("x{j}"))).collect())
        .unwrap();
    let dest = root.path().join("bk");
    e.backup(&dest).unwrap();
    let seg = std::fs::read_dir(dest.join("segments/a"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let orig = std::fs::read(&seg).unwrap();

    // 1. Bit flip in a segment.
    let mut bad = orig.clone();
    bad[30] ^= 1;
    std::fs::write(&seg, &bad).unwrap();
    assert_eq!(
        verify_backup(&dest, None).unwrap_err().kind(),
        ErrorKind::Corruption
    );
    let target = root.path().join("r1");
    assert!(restore_backup(&dest, &target, None).is_err());
    assert!(
        !target.exists(),
        "failed restore must not leave a target behind"
    );
    std::fs::write(&seg, &orig).unwrap();
    verify_backup(&dest, None).unwrap();

    // 2. Missing file.
    std::fs::rename(&seg, root.path().join("moved")).unwrap();
    assert!(verify_backup(&dest, None).is_err());
    std::fs::rename(root.path().join("moved"), &seg).unwrap();

    // 3. Tampered backup manifest (path traversal attempt).
    let bpath = dest.join("BACKUP");
    let raw = std::fs::read_to_string(&bpath).unwrap();
    std::fs::write(&bpath, raw.replace("segments/a/", "../../etc/")).unwrap();
    assert_eq!(
        verify_backup(&dest, None).unwrap_err().kind(),
        ErrorKind::Corruption
    );
    std::fs::write(&bpath, raw).unwrap();
    verify_backup(&dest, None).unwrap();
}

#[test]
fn refuses_to_overwrite() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let a = t("a");
    let e = Engine::open(opts(&root.path().join("live"))).unwrap();
    e.write_batch(&a, vec![ev(&a, "1".into())]).unwrap();
    let dest = root.path().join("bk");
    e.backup(&dest).unwrap();
    assert_eq!(
        e.backup(&dest).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    let occupied = root.path().join("occupied");
    std::fs::create_dir_all(&occupied).unwrap();
    std::fs::write(occupied.join("file"), b"x").unwrap();
    assert_eq!(
        restore_backup(&dest, &occupied, None).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(std::fs::read(occupied.join("file")).unwrap(), b"x");
    // An existing empty directory is an acceptable target.
    let empty = root.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    restore_backup(&dest, &empty, None).unwrap();
}

/// `dir/`, as a shell completes it, is `dir`: also for the temporary directory,
/// which must stay outside of it.
#[test]
fn a_trailing_slash_changes_nothing() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let a = t("a");
    let e = Engine::open(opts(&root.path().join("live"))).unwrap();
    e.write_batch(&a, vec![ev(&a, "1".into())]).unwrap();
    for (dest, target) in [("bk1/", "r1/"), ("bk2/", "r2/")] {
        let (dest, target) = (root.path().join(dest), root.path().join(target));
        if dest.ends_with("bk2") {
            std::fs::create_dir(&dest).unwrap();
            std::fs::create_dir(&target).unwrap();
        }
        e.backup(&dest).unwrap();
        assert_eq!(restore_backup(&dest, &target, None).unwrap().rows, 1);
    }
}

/// `<name>.tmp` is where the backup `<name>` is assembled: listings skip it and
/// the next backup to `<name>` deletes it, so nothing is published there.
#[test]
fn refuses_the_name_of_an_unfinished_backup() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let a = t("a");
    let e = Engine::open(opts(&root.path().join("live"))).unwrap();
    e.write_batch(&a, vec![ev(&a, "1".into())]).unwrap();
    let dest = root.path().join("bk.tmp");
    assert_eq!(e.backup(&dest).unwrap_err().kind(), ErrorKind::InvalidInput);
    assert!(!dest.exists());
}

/// Two backups to one destination at the same moment (a repeated request): one
/// is published whole, the other finds it there.
#[test]
fn concurrent_backups_to_one_destination() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let a = t("a");
    let e = Engine::open(opts(&root.path().join("live"))).unwrap();
    for i in 0..4 {
        e.write_batch(&a, vec![ev(&a, format!("{i}"))]).unwrap();
        e.flush().unwrap();
    }
    for round in 0..5 {
        let dest = root.path().join(format!("bk{round}"));
        let done: Vec<_> = std::thread::scope(|s| {
            let both = [(); 2].map(|()| s.spawn(|| e.backup(&dest)));
            both.into_iter().map(|b| b.join().unwrap()).collect()
        });
        let refused: Vec<_> = done.iter().filter_map(|r| r.as_ref().err()).collect();
        assert_eq!(refused.len(), 1, "{done:?}");
        assert_eq!(refused[0].kind(), ErrorKind::AlreadyExists, "{done:?}");
        assert_eq!(verify_backup(&dest, None).unwrap().rows, 4);
    }
}

/// Every path under `dir`, links not followed.
fn tree(dir: &Path) -> BTreeSet<std::path::PathBuf> {
    let mut out = BTreeSet::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                dirs.push(e.path());
            }
            out.insert(e.path());
        }
    }
    out
}

/// A place that cannot become a backup, or a restored database, is refused
/// with the reason before anything is copied, flushed or deleted.
#[test]
fn unusable_destinations_are_refused_before_anything_is_written() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let p = |n: &str| root.path().join(n);
    let live = p("live");
    let a = t("a");
    let e = Engine::open(opts(&live)).unwrap();
    e.write_batch(&a, vec![ev(&a, "1".into())]).unwrap();
    e.backup(&p("bk")).unwrap();
    e.write_batch(&a, vec![ev(&a, "2".into())]).unwrap();
    std::fs::create_dir(p("elsewhere")).unwrap();
    std::fs::write(p("file"), "x").unwrap();
    std::fs::create_dir_all(p("mine.tmp/photos")).unwrap();
    let link = |to: &str, name: &str| std::os::unix::fs::symlink(p(to), p(name)).unwrap();
    link("elsewhere", "link");
    link("nowhere", "dangling");
    link("live", "into-live");
    link("bk", "into-bk");
    link("elsewhere", "linked.tmp");
    let before = tree(root.path());
    let (input, exists) = (ErrorKind::InvalidInput, ErrorKind::AlreadyExists);
    let both = [
        ("link", input, "symbolic link"),
        ("link/", input, "symbolic link"),
        ("dangling", input, "symbolic link"),
        ("new/.", input, "name of a directory"),
        ("elsewhere/.", input, "name of a directory"),
        ("elsewhere/..", input, "name of a directory"),
        ("file", exists, "already exists"),
        ("mine", exists, "photos"),
        ("linked", exists, "not a directory"),
        ("absent/../new", input, "does not exist"),
    ];
    let of_backup = [
        ("live", input, "is the data directory"),
        ("live/backups/b1", input, "is inside the data directory"),
        ("into-live/b1", input, "is inside the data directory"),
        (
            "elsewhere/../live/b1",
            input,
            "is inside the data directory",
        ),
        ("bk", exists, "already exists"),
    ];
    let of_restore = [
        ("bk", input, "is the backup"),
        ("bk/segments/new", input, "is inside the backup"),
        ("into-bk/new", input, "is inside the backup"),
        ("live", exists, "already exists"),
    ];
    let refused = |r: stratadb_common::Result<()>, to: &str, kind: ErrorKind, why: &str| {
        let err = r.unwrap_err();
        assert!(
            err.kind() == kind && err.to_string().contains(why),
            "{to}: {err}"
        );
        assert_eq!(tree(root.path()), before, "{to}");
    };
    for (to, kind, why) in both.iter().chain(&of_backup) {
        refused(e.backup(&p(to)).map(|_| ()), to, *kind, why);
    }
    for (to, kind, why) in both.iter().chain(&of_restore) {
        let r = restore_backup(&p("bk"), &p(to), None);
        refused(r.map(|_| ()), to, *kind, why);
    }
    // Names that differ only in case are one directory on some file systems.
    if p("LIVE").exists() {
        let r = e.backup(&p("LIVE/b1")).map(|_| ());
        refused(r, "LIVE/b1", input, "is inside the data directory");
    }
    // One directory can have two paths without any link (here on macOS; bind
    // mounts and directories that ignore case on Linux).
    let real = std::fs::canonicalize(&live).unwrap();
    let second = Path::new("/System/Volumes/Data").join(real.strip_prefix("/").unwrap());
    if second.exists() && std::fs::canonicalize(&second).unwrap() != real {
        let r = e.backup(&second.join("b1")).map(|_| ());
        refused(r, "second path", input, "is inside the data directory");
    }
    // `<name>.tmp` is deleted first: it may not be what is to be copied.
    drop(e);
    std::fs::rename(p("live"), p("moved.tmp")).unwrap();
    std::fs::rename(p("bk"), p("kept.tmp")).unwrap();
    let before = tree(root.path());
    let e = Engine::open(opts(&p("moved.tmp"))).unwrap();
    let err = e.backup(&p("moved")).unwrap_err();
    assert!(err.to_string().contains("is the data directory"), "{err}");
    let err = restore_backup(&p("kept.tmp"), &p("kept"), None).unwrap_err();
    assert!(err.to_string().contains("is the backup"), "{err}");
    drop(e);
    assert!(before.is_subset(&tree(root.path())));
    // The parents of a destination are created, and may be links.
    let e = Engine::open(opts(&p("moved.tmp"))).unwrap();
    e.backup(&p("link/of/2026")).unwrap();
    let r = restore_backup(&p("link/of/2026"), &p("link/back"), None).unwrap();
    assert_eq!(r.rows, 2);
}

/// What a failed run copied is deleted: `<name>.tmp` can be as large as the
/// database.
#[test]
fn a_failed_run_leaves_nothing_behind() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let a = t("a");
    let e = Engine::open(opts(&root.path().join("live"))).unwrap();
    e.write_batch(&a, vec![ev(&a, "1".into())]).unwrap();
    let dest = root.path().join("bk");
    for point in ["backup::after_segment_copy", "backup::before_rename"] {
        assert!(stratadb_common::failpoint::set(point, "error@1"));
        let r = e.backup(&dest);
        stratadb_common::failpoint::clear_all();
        assert!(r.unwrap_err().to_string().contains(point));
        assert!(!dest.exists() && !root.path().join("bk.tmp").exists());
    }
    // An unfinished one of a killed process is replaced.
    let stale = root.path().join("bk.tmp/segments/a");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("half"), "x").unwrap();
    std::fs::write(root.path().join("bk.tmp/MANIFEST"), "x").unwrap();
    e.backup(&dest).unwrap();
    assert!(!root.path().join("bk.tmp").exists());

    // A restore that cannot be completed: the target's parent is read-only,
    // so that the finished copy cannot be renamed.
    use std::os::unix::fs::PermissionsExt;
    let parent = root.path().join("parent");
    std::fs::create_dir(&parent).unwrap();
    let mode = |m| std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    let err = restore_backup(&dest, &parent.join("db"), None).unwrap_err();
    mode(0o700);
    assert_eq!(err.kind(), ErrorKind::Io, "{err}");
    assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
}

/// Without its key, an encrypted backup can still be checked for damage; what
/// that leaves open is said.
#[test]
fn a_backup_can_be_checked_without_its_key() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let a = t("a");
    let key = stratadb_crypto::StaticKeyProvider(stratadb_crypto::SecretKey::from_bytes([1; 32]));
    let mut o = opts(&root.path().join("live"));
    let e = Engine::open(o.clone()).unwrap();
    e.write_batch(&a, vec![ev(&a, "1".into())]).unwrap();
    e.flush().unwrap();
    drop(e);
    o.encryption = Some(Arc::new(key.clone()));
    let e = Engine::open(o).unwrap();
    e.write_batch(&a, vec![ev(&a, "2".into())]).unwrap();
    let dest = root.path().join("bk");
    e.backup(&dest).unwrap();

    let c = check_backup(&dest, None).unwrap();
    assert!(c.encrypted && !c.contents_checked, "{c:?}");
    assert_eq!((c.plaintext_segments, c.manifest.rows), (1, 2));
    let c = check_backup(&dest, Some(&key)).unwrap();
    assert!(c.encrypted && c.contents_checked && c.unlisted.is_empty());
    let extra = dest.join("segments/a/copy of a segment");
    std::fs::write(&extra, "x").unwrap();
    assert_eq!(check_backup(&dest, None).unwrap().unlisted, [extra]);

    // Damage is found without the key too, and by `verify_backup` before it
    // asks for one.
    let sealed = dest.join("segments/a").join(format!("seg-{:020}.sseg", 2));
    let mut bytes = std::fs::read(&sealed).unwrap();
    bytes[90] ^= 1;
    std::fs::write(&sealed, bytes).unwrap();
    for r in [
        check_backup(&dest, None).map(|_| ()),
        verify_backup(&dest, None).map(|_| ()),
    ] {
        assert_eq!(r.unwrap_err().kind(), ErrorKind::Corruption);
    }
}

#[test]
fn interrupted_backup_is_not_published() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let a = t("a");
    let e = Engine::open(opts(&root.path().join("live"))).unwrap();
    e.write_batch(&a, vec![ev(&a, "1".into())]).unwrap();
    e.flush().unwrap();
    e.write_batch(&a, vec![ev(&a, "2".into())]).unwrap();
    assert!(stratadb_common::failpoint::set(
        "backup::after_segment_copy",
        "error@1"
    ));
    let dest = root.path().join("bk");
    let err = e.backup(&dest);
    stratadb_common::failpoint::clear_all();
    assert!(err.is_err());
    assert!(!dest.exists(), "a failed backup must not appear complete");
    // A retry succeeds.
    e.backup(&dest).unwrap();
    verify_backup(&dest, None).unwrap();
}
