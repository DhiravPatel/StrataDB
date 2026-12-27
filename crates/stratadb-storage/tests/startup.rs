//! Starting quickly (ADR-0072) without giving up what recovery guarantees:
//! the mark of a clean shutdown lets an open skip fsyncs, and segments are
//! opened on several threads.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures
#![allow(clippy::disallowed_methods)] // damages raw files on purpose

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use stratadb_common::simfs::{self, CrashImage, Variant};
use stratadb_common::{ErrorKind, TenantId};
use stratadb_schema::{Event, Value};
use stratadb_storage::manifest::segment_path;
use stratadb_storage::{
    CompactionOptions, Durability, Engine, EngineOptions, IdempotencyKey, Manifest,
};
use stratadb_wal::{RecordType, Wal};

// The power-loss recorder and the failpoints are process-global.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn tenant() -> TenantId {
    TenantId::new("quick").unwrap()
}

fn opts(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.flush_on_close = false;
    o.wal.durability = Durability::Sync;
    o.compaction = CompactionOptions {
        min_inputs: 2,
        ..CompactionOptions::default()
    };
    o.disk_reserve_bytes = 0;
    o.disk_reserve_ratio = 0.0;
    o
}

fn batch(b: u64, body: usize) -> Vec<Event> {
    (0..3)
        .map(|k| {
            let t = 1_795_170_600_000_000_000 + (b * 3 + k) as i64;
            let mut e = Event::new(tenant(), t, t);
            e.event_id = Some(format!("b{b:04}-{k}"));
            e.body = Some(Value::from("x".repeat(body)));
            e
        })
        .collect()
}

fn key(b: u64) -> IdempotencyKey {
    IdempotencyKey::new(format!("k{b}"), [b as u8; 32]).unwrap()
}

fn write(e: &Engine, b: u64) -> bool {
    e.write_batch_idempotent(&tenant(), batch(b, 40), Some(key(b)))
        .unwrap()
        .duplicate
}

/// Events per batch.
fn batches(e: &Engine) -> BTreeMap<u64, u64> {
    let mut out = BTreeMap::new();
    for (_, _, ev) in e.snapshot(&tenant()).scan_all().unwrap() {
        let b: u64 = ev.event_id.unwrap()[1..5].parse().unwrap();
        *out.entry(b).or_insert(0) += 1;
    }
    out
}

/// A cleanly closed database with one segment and one batch in the WAL.
fn closed(dir: &Path) {
    let e = Engine::open(opts(dir)).unwrap();
    write(&e, 0);
    e.flush().unwrap();
    write(&e, 1);
    e.close().unwrap();
}

/// The fsyncs of `f` below `root`.
fn fsyncs(root: &Path, f: impl FnOnce()) -> Vec<String> {
    simfs::enable(root, 10_000);
    f();
    simfs::disable()
        .into_iter()
        .filter_map(|i| i.label.strip_prefix("before ").map(str::to_owned))
        .collect()
}

#[test]
fn a_clean_shutdown_saves_the_next_open_its_fsyncs() {
    let _g = serial();
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("db");
    closed(&live);
    let mut e = None;
    let s = fsyncs(&live, || e = Some(Engine::open(opts(&live)).unwrap()));
    assert!(s.is_empty(), "{s:?}");
    let e = e.unwrap();
    assert!(e.open_report().clean);
    assert_eq!(batches(&e), BTreeMap::from([(0, 3), (1, 3)]));
    assert!(write(&e, 0) && write(&e, 1), "retries are duplicates");
    // Nothing changed, so closing has nothing to make durable either.
    let s = fsyncs(&live, || e.close().unwrap());
    assert!(s.is_empty(), "{s:?}");

    // Without a clean shutdown they are all done, once.
    drop(Engine::open(opts(&live)).unwrap());
    let last_wal = "fsync wal/wal-00000000000000000001.log";
    let mut s = fsyncs(&live, || {
        let e = Engine::open(opts(&live)).unwrap();
        assert!(!e.open_report().clean);
    });
    s.sort();
    assert_eq!(
        s,
        [
            "fsync dir /",
            "fsync dir segments/",
            "fsync dir wal/",
            last_wal
        ]
    );
}

/// The mark only counts while nothing changed after it.
#[test]
fn a_mark_that_does_not_fit_is_ignored() {
    let _g = serial();
    type Change = fn(&Path);
    let changes: [(&str, Change); 11] = [
        ("WAL segment written to", |d| {
            let p = d.join("wal/wal-00000000000000000001.log");
            // The same bytes again: only the change time tells.
            let bytes = std::fs::read(&p).unwrap();
            let mut f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            f.write_all(&bytes[..1]).unwrap();
        }),
        ("file created in wal/", |d| {
            std::fs::write(d.join("wal/x"), "").unwrap();
        }),
        ("tenant directory created", |d| {
            std::fs::create_dir(d.join("segments/new")).unwrap();
        }),
        ("manifest replaced", |d| {
            std::fs::copy(d.join("MANIFEST"), d.join("m")).unwrap();
            std::fs::rename(d.join("m"), d.join("MANIFEST")).unwrap();
        }),
        ("mark cut short", |d| {
            let m = std::fs::read(d.join("LOCK")).unwrap();
            std::fs::write(d.join("LOCK"), &m[..m.len() - 1]).unwrap();
        }),
        ("mark with more behind it", |d| {
            let mut m = std::fs::read(d.join("LOCK")).unwrap();
            m.extend([b' '; 5000]);
            std::fs::write(d.join("LOCK"), &m).unwrap();
        }),
        ("mark lost", |d| {
            std::fs::remove_file(d.join("LOCK")).unwrap()
        }),
        ("directory copied", |d| {
            let copy = d.with_extension("copy");
            let ok = std::process::Command::new("cp")
                .args(["-Rp".as_ref(), d.as_os_str(), copy.as_os_str()])
                .status()
                .unwrap()
                .success();
            assert!(ok);
            std::fs::remove_dir_all(d).unwrap();
            std::fs::rename(&copy, d).unwrap();
        }),
        ("directory renamed", |d| {
            let other = d.with_extension("other");
            std::fs::rename(d, &other).unwrap();
            std::fs::rename(&other, d).unwrap();
        }),
        ("locked by a tool", |d| {
            drop(stratadb_storage::acquire_lock(d).unwrap());
        }),
        ("opened and killed", |d| {
            drop(Engine::open(opts(d)).unwrap());
        }),
    ];
    for (what, change) in changes {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("db");
        closed(&live);
        change(&live);
        let e = Engine::open(opts(&live)).unwrap();
        assert!(!e.open_report().clean, "{what}");
        assert_eq!(batches(&e).len(), 2, "{what}");
        // And the next clean shutdown counts again.
        e.close().unwrap();
        assert!(Engine::open(opts(&live)).unwrap().open_report().clean);
    }
}

#[test]
fn a_failed_engine_leaves_no_mark() {
    let _g = serial();
    let dir = tempfile::tempdir().unwrap();
    closed(dir.path());
    let e = Engine::open(opts(dir.path())).unwrap();
    write(&e, 2);
    stratadb_common::failpoint::set("manifest::after_rename", "error");
    e.flush().unwrap_err();
    stratadb_common::failpoint::clear_all();
    e.close().unwrap_err();
    let e = Engine::open(opts(dir.path())).unwrap();
    assert!(!e.open_report().clean);
    assert_eq!(batches(&e).len(), 3);
}

/// The mark says that the WAL is durable, so it comes after the sync.
#[test]
fn a_shutdown_that_cannot_sync_leaves_no_mark() {
    let _g = serial();
    let dir = tempfile::tempdir().unwrap();
    closed(dir.path());
    let mut o = opts(dir.path());
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    write(&e, 2);
    stratadb_common::failpoint::set("wal::before_sync", "error");
    let closed = e.close();
    stratadb_common::failpoint::clear_all();
    closed.unwrap_err();
    let e = Engine::open(opts(dir.path())).unwrap();
    assert!(!e.open_report().clean);
    assert_eq!(batches(&e).len(), 3);
}

/// Every acknowledged batch, each whole, and nothing never written, in every
/// state power loss can leave at `images`; then the database goes on.
fn check(images: &[CrashImage], written: u64, random: u64) -> usize {
    let work = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    let mut states = 0;
    for (i, img) in images.iter().enumerate() {
        let seeds = (0..random).map(|s| Variant::Random(s * 7919 + i as u64));
        for v in [Variant::Durable, Variant::Current]
            .into_iter()
            .chain(seeds)
        {
            let dir = work.path().join("img");
            img.materialize(v, &dir).unwrap();
            states += 1;
            let r = (|| -> Result<(), String> {
                let e = Engine::open(opts(&dir)).map_err(|e| format!("open: {e}"))?;
                let found = batches(&e);
                if found.values().any(|n| *n != 3) || found.keys().any(|b| *b >= written) {
                    return Err(format!("impossible batches {found:?}"));
                }
                if let Some(b) = (0..img.tag).find(|b| !found.contains_key(b)) {
                    return Err(format!("acknowledged batch {b} lost"));
                }
                if i % 5 == 0 {
                    if let Some(b) = (0..img.tag).find(|b| !write(&e, *b)) {
                        return Err(format!("retry of batch {b} was not a duplicate"));
                    }
                    write(&e, 9999);
                    e.flush().map_err(|e| format!("flush: {e}"))?;
                    e.close().map_err(|e| format!("close: {e}"))?;
                    let e = Engine::open(opts(&dir)).map_err(|e| format!("reopen: {e}"))?;
                    if !e.open_report().clean || !batches(&e).contains_key(&9999) {
                        return Err("write after recovery lost".to_owned());
                    }
                }
                Ok(())
            })();
            if let Err(why) = r {
                failures.push(format!(
                    "[{i}] {} {v:?} (tag {}): {why}",
                    img.label, img.tag
                ));
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
    eprintln!("{} crash points, {states} states", images.len());
    assert!(
        failures.is_empty(),
        "{} of {states} states violated invariants:\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n")
    );
    states
}

/// Power lost at every fsync of a life of clean shutdowns, starts that rely
/// on them, and kills in between. The recording goes on through all of them,
/// so what a start skips and an earlier process did not make durable is lost.
#[test]
fn power_loss_across_clean_shutdowns() {
    let _g = serial();
    let work = tempfile::tempdir().unwrap();
    for durability in [Durability::Sync, Durability::Async] {
        let live = work.path().join(format!("{durability:?}"));
        let o = || {
            let mut o = opts(&live);
            o.wal.durability = durability;
            o.wal.segment_max_bytes = 2048;
            o
        };
        std::fs::create_dir(&live).unwrap();
        simfs::enable(&live, 5000);
        let mut next = 0;
        let mut after_kill = false;
        for round in 0..12 {
            let e = Engine::open(o()).unwrap();
            assert_eq!(e.open_report().clean, round > 0 && !after_kill);
            // Everything the last process acknowledged was synced by its
            // clean shutdown, or is by the first sync of this one.
            for i in 0..round % 4 {
                write(&e, next);
                next += 1;
                if durability == Durability::Sync {
                    simfs::set_tag(next);
                }
                if (round + i) % 3 == 0 {
                    e.flush().unwrap();
                    simfs::set_tag(next);
                }
            }
            if round % 5 == 4 {
                e.compact().unwrap();
            }
            after_kill = round % 4 == 1;
            if after_kill {
                drop(e);
            } else {
                e.close().unwrap();
                simfs::set_tag(next);
                simfs::crash_point("closed");
            }
        }
        let images = simfs::disable();
        assert!(images.len() > 40, "{}", images.len());
        assert!(next > 10);
        check(&images, next, 3);
    }
}

/// A directory whose fsync failed exists, and creating it "again" succeeds
/// without one. The clean shutdown must not vouch for it unsynced: the next
/// start would skip the fsync that repairs this today.
#[test]
fn a_clean_shutdown_syncs_the_directories_that_changed() {
    let _g = serial();
    let work = tempfile::tempdir().unwrap();
    let live = work.path().join("db");
    drop(Engine::open(opts(&live)).unwrap());
    simfs::enable(&live, 5000);
    let e = Engine::open(opts(&live)).unwrap();
    std::fs::create_dir(live.join("segments").join(tenant().as_str())).unwrap();
    write(&e, 0);
    e.flush().unwrap();
    e.close().unwrap();
    simfs::set_tag(1);
    simfs::crash_point("closed");
    let e = Engine::open(opts(&live)).unwrap();
    assert!(e.open_report().clean);
    write(&e, 1);
    simfs::set_tag(2);
    e.flush().unwrap();
    let mut images = simfs::disable();
    drop(e);
    images.retain(|i| i.tag > 0);
    assert!(images.len() > 5);
    check(&images, 2, 4);
}

fn wal_files(dir: &Path) -> Vec<(PathBuf, u64)> {
    stratadb_common::fsutil::list_files(&dir.join("wal"))
        .unwrap()
        .into_iter()
        .map(|p| {
            let n = std::fs::metadata(&p).unwrap().len();
            (p, n)
        })
        .collect()
}

/// 9 MiB of flushed records in the active WAL segment.
fn large_flushed_wal(dir: &Path) -> Engine {
    let mut o = opts(dir);
    // Row records: the columnar ones compress the body away.
    o.wal.format_version = 2;
    let e = Engine::open(o).unwrap();
    for b in 0..3 {
        e.write_batch_idempotent(&tenant(), batch(b, 1 << 20), Some(key(b)))
            .unwrap();
    }
    e.flush().unwrap();
    e
}

/// The next open would read a large WAL segment only to skip its records.
#[test]
fn a_clean_shutdown_retires_a_large_flushed_wal_segment() {
    let _g = serial();
    let work = tempfile::tempdir().unwrap();
    let live = work.path().join("db");
    let e = large_flushed_wal(&live);
    assert!(wal_files(&live)[0].1 > 9 << 20);
    simfs::enable(&live, 100);
    simfs::set_tag(3);
    e.close().unwrap();
    simfs::crash_point("closed");
    let images = simfs::disable();
    let files = wal_files(&live);
    assert!(files.len() == 1 && files[0].1 < 100, "{files:?}");
    let e = Engine::open(opts(&live)).unwrap();
    assert_eq!(e.open_report().wal.records_skipped, 0);
    assert_eq!(batches(&e).len(), 3);
    assert!((0..3).all(|b| write(&e, b)), "keys come from the segment");
    assert_eq!(write_seq(&e, 3), 4, "sequence numbers go on");
    drop(e);
    check(&images, 3, 2);

    // Records that are not in segments stay.
    let kept = work.path().join("kept");
    let e = large_flushed_wal(&kept);
    write(&e, 3);
    e.close().unwrap();
    let files = wal_files(&kept);
    assert!(files.len() == 1 && files[0].1 > 9 << 20, "{files:?}");
    assert_eq!(batches(&Engine::open(opts(&kept)).unwrap()).len(), 4);
}

fn write_seq(e: &Engine, b: u64) -> u64 {
    e.write_batch_idempotent(&tenant(), batch(b, 40), Some(key(b)))
        .unwrap()
        .commit_seq
}

/// Failing at each step of that rotation costs the quick start, no data and
/// no error: the WAL was synced before.
#[test]
fn a_failed_preparation_is_not_a_failed_shutdown() {
    let _g = serial();
    for point in ["wal::rotate::after_create", "wal::reclaim::after_delete"] {
        let dir = tempfile::tempdir().unwrap();
        let e = large_flushed_wal(dir.path());
        stratadb_common::failpoint::set(point, "error");
        let closed = e.close();
        stratadb_common::failpoint::clear_all();
        closed.unwrap();
        let e = Engine::open(opts(dir.path())).unwrap();
        assert!(!e.open_report().clean, "{point}");
        assert_eq!(batches(&e).len(), 3, "{point}");
        assert_eq!(write_seq(&e, 3), 4, "{point}");
    }
}

/// With several bad files, always the first in manifest order is reported.
#[test]
fn the_same_bad_segment_is_reported_every_time() {
    let _g = serial();
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open(opts(dir.path())).unwrap();
    for b in 0..80 {
        write(&e, b);
        e.flush().unwrap();
    }
    e.close().unwrap();
    let man = Manifest::load(dir.path(), None).unwrap().unwrap();
    assert_eq!(man.segments.len(), 80);
    let path = |i: usize| segment_path(dir.path(), &man.segments[i].tenant, man.segments[i].id);
    let open = || Engine::open(opts(dir.path())).unwrap_err();
    // From the last to the first, in different ways.
    for (n, i) in [79, 41, 40, 23, 7, 0].into_iter().enumerate() {
        let p = path(i);
        let mut bytes = std::fs::read(&p).unwrap();
        let len = bytes.len();
        match n % 4 {
            0 => std::fs::remove_file(&p).unwrap(),
            1 => {
                bytes[len - 100] ^= 1; // footer
                std::fs::write(&p, &bytes).unwrap();
            }
            2 => std::fs::write(&p, &bytes[..len / 2]).unwrap(),
            _ => std::fs::write(&p, std::fs::read(path(i + 1)).unwrap()).unwrap(),
        }
        let first = open();
        assert_eq!(first.kind(), ErrorKind::Corruption);
        let name = p.file_name().unwrap().to_str().unwrap();
        assert!(first.to_string().contains(name), "{name}: {first}");
        for _ in 0..10 {
            assert_eq!(open().to_string(), first.to_string());
        }
    }
}

/// Many segments come back in manifest order, with their rows and keys.
#[test]
fn segments_opened_by_several_threads_are_all_there() {
    let _g = serial();
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open(opts(dir.path())).unwrap();
    for b in 0..80 {
        write(&e, b);
        e.flush().unwrap();
    }
    e.close().unwrap();
    for verify in [false, true] {
        let mut o = opts(dir.path());
        o.verify_segments_on_open = verify;
        let e = Engine::open(o).unwrap();
        assert_eq!(e.open_report().segments, 80);
        let man = Manifest::load(dir.path(), None).unwrap().unwrap();
        let ids: Vec<u64> = man.segments.iter().map(|s| s.id).collect();
        let snap = e.snapshot(&tenant());
        let open: Vec<u64> = snap.segments().iter().map(|h| h.entry.id).collect();
        assert_eq!(open, ids);
        assert_eq!(batches(&e).len(), 80);
        assert!((0..80).all(|b| write(&e, b)));
    }
}

/// Records that are intact but do not hold a batch: the first is named, and
/// nothing is changed.
#[test]
fn the_same_bad_wal_record_is_reported_every_time() {
    let _g = serial();
    let dir = tempfile::tempdir().unwrap();
    let mut o = opts(dir.path());
    o.wal.durability = Durability::Async;
    let e = Engine::open(o.clone()).unwrap();
    for b in 0..30 {
        e.write_batch_idempotent(&tenant(), batch(b, 20_000), Some(key(b)))
            .unwrap();
    }
    e.close().unwrap();
    let (wal, _) = Wal::open(&dir.path().join("wal"), o.wal.clone(), 0, |_, _, _| Ok(())).unwrap();
    let garbage = vec![0xff; 100_000];
    for _ in 0..10 {
        wal.append(RecordType::EventBatch, &garbage).unwrap();
        wal.append(RecordType::IdempotentColumnarEventBatch, &garbage)
            .unwrap();
    }
    wal.sync().unwrap();
    drop(wal);
    let before = wal_files(dir.path());
    for _ in 0..10 {
        let e = Engine::open(o.clone()).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Corruption);
        assert!(e.to_string().contains("WAL record 31"), "{e}");
    }
    assert_eq!(wal_files(dir.path()), before);
}
