//! Crashes and power losses while the audit log is written, repaired, rotated
//! and pruned (ADR-0069, docs/testing/crash-matrix.md). After each of them the
//! log verifies as it is, the next process can write, no acknowledged record
//! is missing, and every end that was cut off is kept and reported.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};

use serde_json::{json, Value};
use stratadb_common::failpoint;
use stratadb_common::simfs::{self, CrashImage, Variant};
use stratadb_server::audit::{check, show, AuditLog, Filter, Rotation};

const DIR: &str = "STRATADB_AUDIT_CRASH_DIR";
const RECORDS: u64 = 40;

/// The recorder and the failpoints are process-global.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// About five records per file, the newest two finished files kept.
fn rotation() -> Rotation {
    Rotation {
        max_bytes: Some(1500),
        keep_files: Some(2),
        ..Rotation::default()
    }
}

fn record(log: &AuditLog, i: u64) -> stratadb_common::Result<()> {
    log.record("test", Some(("tok", "acme")), json!({"i": i}))
}

/// The records of the log by event; the chain must be intact.
fn read(dir: &Path) -> BTreeMap<String, Vec<Value>> {
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let s = show(dir, &Filter::default(), |raw| {
        let r = serde_json::from_slice::<Value>(raw).unwrap()["record"].take();
        let event = r["event"].as_str().unwrap().to_owned();
        out.entry(event).or_default().push(r["details"].clone());
        Ok(())
    })
    .unwrap();
    assert!(s.broken.is_none(), "{:?}", s.broken);
    out
}

/// What must hold after a crash: the test records are `0..end` without a gap,
/// with `end` in `ends`, and only removed files are missing at the start.
fn test_records(dir: &Path, ends: RangeInclusive<u64>) -> Result<Vec<u64>, String> {
    let log = read(dir);
    let is: Vec<u64> = log
        .get("test")
        .into_iter()
        .flatten()
        .map(|d| d["i"].as_u64().unwrap())
        .collect();
    let first = is.first().copied().unwrap_or(*ends.start());
    let end = is.last().map_or(first, |l| l + 1);
    if !is.iter().copied().eq(first..end) {
        return Err(format!("gap in {is:?}"));
    }
    if !ends.contains(&end) {
        return Err(format!("not {ends:?} records: {is:?}"));
    }
    let removed = log.get("audit_file_removed").map_or(0, Vec::len);
    if first > 0 && removed == 0 {
        return Err(format!("records before {first} are missing"));
    }
    Ok(is)
}

/// Every moved tail is reported once, as it is on disk.
fn check_torn_files(dir: &Path) -> usize {
    let mut on_disk: Vec<String> = std::fs::read_dir(dir.join("audit"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".torn"))
        .collect();
    on_disk.sort();
    let mut reported = Vec::new();
    for d in read(dir).get("audit_tail_moved").into_iter().flatten() {
        for f in d["files"].as_array().unwrap() {
            let name = f["file"].as_str().unwrap().to_owned();
            // Its file may have been removed with the finished file.
            if let Ok(b) = std::fs::read(dir.join("audit").join(&name)) {
                assert_eq!(f["bytes"], b.len());
                assert!(name.contains(&f["sha256"].as_str().unwrap()[..16]));
                reported.push(name);
            }
        }
    }
    reported.sort();
    assert_eq!(reported, on_disk);
    reported.len()
}

/// The next processes: one that only appends, then (`deep`) one that rotates.
fn recover(dir: &Path, ends: RangeInclusive<u64>, deep: bool) -> Result<(), String> {
    let before = test_records(dir, ends.clone())?;
    let next = before.last().map_or(*ends.start(), |l| l + 1);
    record(&AuditLog::open(dir).unwrap(), next).map_err(|e| format!("next record: {e}"))?;
    let after = test_records(dir, next + 1..=next + 1)?;
    if !after.starts_with(&before) {
        return Err(format!("{before:?} became {after:?}"));
    }
    check_torn_files(dir);
    if !deep {
        return Ok(());
    }
    let log = AuditLog::open(dir).unwrap().with_rotation(rotation());
    for i in next + 1..next + 12 {
        record(&log, i).map_err(|e| format!("later record: {e}"))?;
    }
    test_records(dir, next + 12..=next + 12)?;
    let names = std::fs::read_dir(dir.join("audit")).unwrap().count();
    let torn = check_torn_files(dir);
    if names - torn > 3 {
        return Err(format!("{names} files left, {torn} of them torn ends"));
    }
    Ok(())
}

/// Child workload: `RECORDS` more records. A no-op unless started by `killed`.
#[test]
fn audit_crash_child() {
    let Ok(dir) = std::env::var(DIR) else {
        return;
    };
    let dir = Path::new(&dir);
    let log = AuditLog::open(dir).unwrap().with_rotation(rotation());
    let from = test_end(dir);
    for i in from..from + RECORDS {
        record(&log, i).unwrap();
        println!("ACK {i}");
    }
    println!("DONE");
}

fn test_end(dir: &Path) -> u64 {
    let log = read(dir);
    let last = log.get("test").and_then(|v| v.last());
    last.map_or(0, |d| d["i"].as_u64().unwrap() + 1)
}

/// Run the child on `dir` until `failpoint` ends it; returns how many records
/// were acknowledged in all.
fn killed(dir: &Path, failpoint: &str) -> u64 {
    let before = test_end(dir);
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "audit_crash_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(DIR, dir)
        .env("STRATADB_FAILPOINTS", failpoint)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(failpoint::EXIT_CODE),
        "{failpoint}: not killed there\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    before + stdout.matches("ACK ").count() as u64
}

#[test]
fn killed_while_appending_rotating_and_removing() {
    let _g = serial();
    for failpoint in [
        "audit::torn_write=exit@1",
        "audit::torn_write=exit@20",
        "audit::before_sync=exit@1",
        "audit::before_sync=exit@20",
        "audit::after_sync=exit@20",
        "audit::rotate::after_link=exit@1",
        "audit::rotate::after_link=exit@4",
        "audit::rotate::before_rename=exit@1",
        "audit::rotate::before_rename=exit@4",
        "audit::rotate::after_rename=exit@1",
        "audit::rotate::after_rename=exit@4",
        "audit::prune::after_record=exit@1",
        "audit::prune::after_record=exit@3",
        "audit::prune::after_delete=exit@1",
        "audit::prune::after_delete=exit@3",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let acked = killed(dir.path(), failpoint);
        let torn = failpoint.contains("torn_write");
        assert_eq!(
            check(dir.path()).unwrap().torn_bytes > 0,
            torn,
            "{failpoint}"
        );
        recover(dir.path(), acked..=acked + 1, true).unwrap_or_else(|e| panic!("{failpoint}: {e}"));
    }
}

/// A step that fails (a full disk) in a process that lives on: a record that
/// cannot be stored is refused, a rotation or removal that cannot be done does
/// not refuse any, and the next record finds an intact log.
#[test]
fn a_step_that_fails_is_done_later() {
    let _g = serial();
    let d = json!({"text": "x"});
    for (failpoint, refused) in [
        ("audit::torn_write", true),
        ("audit::before_sync", true),
        ("audit::after_sync", true),
        ("audit::tail::before_rename", true),
        ("audit::tail::after_rename", true),
        ("audit::tail::after_truncate", true),
        ("audit::rotate::after_link", false),
        ("audit::rotate::before_rename", false),
        ("audit::rotate::after_rename", false),
        ("audit::prune::after_record", false),
        ("audit::prune::after_delete", false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let every = |keep_files| Rotation {
            max_bytes: Some(1),
            keep_files,
            ..Rotation::default()
        };
        let log = AuditLog::open(dir).unwrap().with_rotation(every(None));
        for i in 0..5 {
            record(&log, i).unwrap();
        }
        // The next record rotates, and removes two files; or it repairs.
        let log = AuditLog::open(dir).unwrap();
        let log = if refused {
            assert!(failpoint::set("audit::torn_write", "error@1"));
            log.record("test", None, d.clone()).unwrap_err();
            failpoint::clear_all();
            assert!(check(dir).unwrap().torn_bytes > 0);
            log
        } else {
            log.with_rotation(every(Some(2)))
        };
        assert!(failpoint::set(failpoint, "error@1"));
        let first = record(&log, 5);
        failpoint::clear_all();
        assert_eq!(first.is_err(), refused, "{failpoint}");
        // What the failure left is intact, and nothing refused is in it.
        test_records(dir, 5 + u64::from(!refused)..=5 + u64::from(!refused))
            .unwrap_or_else(|e| panic!("{failpoint}: {e}"));
        if refused {
            record(&log, 5).unwrap();
        }
        for i in 6..9 {
            record(&log, i).unwrap();
        }
        test_records(dir, 9..=9).unwrap_or_else(|e| panic!("{failpoint}: {e}"));
        assert!(check_torn_files(dir) >= usize::from(refused), "{failpoint}");
        if !refused {
            let names = std::fs::read_dir(dir.join("audit")).unwrap().count();
            assert_eq!(names, 3, "{failpoint}");
        }
    }
}

/// The process that repairs a torn end is killed too, twice.
#[test]
fn killed_while_repairing_a_torn_end() {
    let _g = serial();
    for (repair, torn_files) in [
        ("audit::tail::before_rename=exit@1", 1),
        ("audit::tail::after_rename=exit@1", 1),
        ("audit::tail::after_truncate=exit@1", 1),
        // The record about the end is itself cut off: two ends, one record.
        ("audit::torn_write=exit@1", 2),
        ("audit::before_sync=exit@1", 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let acked = killed(d, "audit::torn_write=exit@9");
        let text = std::fs::read(AuditLog::path_for(d)).unwrap();
        let end = check(d).unwrap().torn_bytes as usize;
        let tail = &text[text.len() - end..];
        for _ in 0..2 {
            // The second kill hits another record if the first left nothing
            // to repair.
            let now = killed(d, repair);
            if !repair.contains("tail") {
                break;
            }
            assert_eq!(now, acked, "{repair}");
            if check(d).unwrap().torn_bytes == 0 {
                break;
            }
        }
        let next = test_records(d, acked..=acked + 1).unwrap();
        record(
            &AuditLog::open(d).unwrap(),
            next.last().map_or(0, |l| l + 1),
        )
        .unwrap();
        assert_eq!(check_torn_files(d), torn_files, "{repair}");
        let kept = std::fs::read_dir(d.join("audit"))
            .unwrap()
            .map(|e| std::fs::read(e.unwrap().path()).unwrap())
            .any(|b| b == tail);
        assert!(kept, "{repair}: the end that was cut off is lost");
        let end = test_end(d);
        recover(d, end..=end, true).unwrap_or_else(|e| panic!("{repair}: {e}"));
    }
}

/// A log written while recording every fsync, with torn writes in between
/// that the next record repairs.
fn recorded(root: &Path, from: u64) -> Vec<CrashImage> {
    let log = AuditLog::open(root).unwrap().with_rotation(rotation());
    for i in from..from + 20 {
        if i % 7 == 3 {
            assert!(failpoint::set("audit::torn_write", "error@1"));
            let torn = record(&log, i).is_err();
            failpoint::clear_all();
            if !torn {
                // It hit the record about a removed file instead.
                simfs::set_tag(i + 1);
                continue;
            }
        }
        record(&log, i).unwrap();
        simfs::set_tag(i + 1);
    }
    simfs::disable()
}

/// The recorded process found `seen` records, not all of them durable.
fn check_states(images: &[CrashImage], seeds: u64, seen: u64) {
    let tmp = tempfile::tempdir().unwrap();
    for (n, image) in images.iter().enumerate() {
        let random = (0..seeds).map(|s| Variant::Random(s + n as u64 * 1000));
        for (v, variant) in [Variant::Durable, Variant::Current]
            .into_iter()
            .chain(random)
            .enumerate()
        {
            let dir = tmp.path().join(format!("{n}-{v}"));
            image.materialize(variant, &dir).unwrap();
            // Tags count from 0, and nothing is there before the first one.
            if dir.join("audit").is_dir() || image.tag > 0 {
                let ends = image.tag..=image.tag.max(seen) + 1;
                recover(&dir, ends, (n + v) % 8 == 0)
                    .unwrap_or_else(|e| panic!("{} {variant:?}: {e}", image.label));
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

#[test]
fn power_loss_at_every_fsync() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("d");
    std::fs::create_dir(&root).unwrap();
    simfs::enable(&root, 5000);
    let images = recorded(&root, 0);
    assert!(images.len() > 100, "{}", images.len());
    check_states(&images, 2, 0);
}

/// The torn end reached the disk before the restart. Wherever the repair is
/// cut off, the end is on disk, in the log or in its own file, and nothing of
/// it is mixed with what is written in its place.
#[test]
fn power_loss_while_repairing_a_torn_end() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("d");
    let log = AuditLog::open(&root).unwrap();
    for i in 0..3 {
        record(&log, i).unwrap();
    }
    assert!(failpoint::set("audit::torn_write", "error@1"));
    let details = json!({"i": 3, "text": "x".repeat(3000)});
    assert!(log.record("test", None, details).is_err());
    failpoint::clear_all();
    let text = std::fs::read(AuditLog::path_for(&root)).unwrap();
    let tail = &text[text.len() - check(&root).unwrap().torn_bytes as usize..];
    assert!(tail.len() > 1500);

    simfs::enable(&root, 5000);
    simfs::set_tag(3);
    record(&AuditLog::open(&root).unwrap(), 3).unwrap();
    simfs::set_tag(4);
    simfs::crash_point("done");
    let images = simfs::disable();
    for image in &images {
        // Most of what can go wrong is written and not fsynced here.
        let seeds = if image.label == "before fsync audit/audit.log" {
            40
        } else {
            4
        };
        for variant in [Variant::Durable, Variant::Current]
            .into_iter()
            .chain((0..seeds).map(Variant::Random))
        {
            let dir = tmp.path().join("state");
            image.materialize(variant, &dir).unwrap();
            let kept = std::fs::read_dir(dir.join("audit"))
                .unwrap()
                .map(|e| std::fs::read(e.unwrap().path()).unwrap())
                .any(|b| b.ends_with(tail));
            assert!(kept, "{} {variant:?}: the end is lost", image.label);
            recover(&dir, image.tag..=image.tag + 1, false)
                .unwrap_or_else(|e| panic!("{} {variant:?}: {e}", image.label));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

/// Many files are removed at once after a limit is set. However few of the
/// deletions survive, they are the oldest ones, and there is a record.
#[test]
fn power_loss_while_removing_many_files() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("d");
    let keep_all = Rotation {
        max_bytes: Some(1),
        ..Rotation::default()
    };
    let log = AuditLog::open(&root).unwrap().with_rotation(keep_all);
    for i in 0..8 {
        record(&log, i).unwrap();
    }
    simfs::enable(&root, 5000);
    simfs::set_tag(8);
    let log = AuditLog::open(&root).unwrap().with_rotation(rotation());
    record(&log, 8).unwrap();
    simfs::set_tag(9);
    simfs::crash_point("done");
    let removed = read(&root)["audit_file_removed"].len();
    assert_eq!(removed, 4);
    check_states(&simfs::disable(), 8, 0);
}

/// A process crash, then a power loss under the next process, which has
/// seen and built on what the first one left in the page cache.
#[test]
fn power_loss_after_a_crash() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("d");
    std::fs::create_dir(&root).unwrap();
    simfs::enable(&root, 5000);
    let images = recorded(&root, 0);
    let mut resumed = 0;
    // Any point, and more of those with a record that was not fsynced.
    let written = |i: &&(usize, &CrashImage)| i.1.label == "before fsync audit/audit.log";
    let all: Vec<_> = images.iter().enumerate().skip(30).collect();
    let some = all
        .iter()
        .step_by(29)
        .chain(all.iter().filter(written).step_by(7));
    for (n, image) in some {
        let root = tmp.path().join(format!("r{n}"));
        simfs::resume(image, &root, 60).unwrap();
        let from = test_end(&root);
        let log = AuditLog::open(&root).unwrap().with_rotation(rotation());
        for i in from..from + 4 {
            record(&log, i).unwrap();
            simfs::set_tag(i + 1);
        }
        // What the first process left can be lost while the second one makes
        // its first record durable.
        let states = simfs::disable();
        let (first, later) = states.split_at(states.len().min(4));
        check_states(first, 12, from);
        check_states(later, 1, from);
        resumed += 1;
    }
    assert!(resumed >= 5);
}
