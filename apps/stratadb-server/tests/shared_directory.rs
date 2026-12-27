//! Power cuts in the directory that the database, its encryption keys, the
//! tokens and the audit log share. Each has crash tests of its own; here they
//! change the directory together, and every write, fsync, rename and removal
//! of all of them is recorded (`stratadb_common::simfs::journal`).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use stratadb_common::simfs::journal::{self, Recorder, Survival};
use stratadb_common::TenantId;
use stratadb_crypto::{KeyProvider, SecretKey, StaticKeyProvider};
use stratadb_schema::Event;
use stratadb_server::audit::{show, AuditLog, Filter, Rotation};
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_storage::{rotate_data_keys, Durability, Engine, EngineOptions};

fn tenant() -> TenantId {
    TenantId::new("acme").unwrap()
}

/// `strata-server token create`: the token and the record about it.
fn create_token(dir: &Path) -> String {
    let mut store = TokenStore::load(dir).unwrap();
    let p = BTreeSet::from([Permission::Query]);
    let id = store.create(tenant(), p, None, None).unwrap().0.id;
    let log = AuditLog::open(dir).unwrap();
    log.record("token_create", None, json!({"token": id}))
        .unwrap();
    id
}

/// `field` of the records of `event`; the log must be intact.
fn records(dir: &Path, event: &str, field: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let filter = Filter {
        events: vec![event.to_owned()],
        ..Filter::default()
    };
    let s = show(dir, &filter, |raw| {
        let r: Value = serde_json::from_slice(raw).unwrap();
        out.push(r["record"]["details"][field].clone());
        Ok(())
    })
    .unwrap();
    assert!(s.broken.is_none(), "{:?}", s.broken);
    out
}

/// A command killed right after it created a directory leaves a name that no
/// fsync covers. The next command must not lose its token with it, nor the
/// record about it.
#[test]
fn a_killed_token_command_takes_nothing_with_it() {
    journal::skip_os_syncs();
    let work = tempfile::tempdir().unwrap();
    let first = work.path().join("first");
    std::fs::create_dir(&first).unwrap();
    let recorder = Recorder::start(&first, Duration::ZERO).unwrap();
    create_token(&first.join("srv/data"));
    assert!(recorder.missed().unwrap().is_empty());
    let log = recorder.stop();
    let mut disk = log.start();
    let mut kills = 0;
    for step in 0..log.len() {
        log.advance(&mut disk, step);
        if !log.changes_names(step) {
            continue;
        }
        kills += 1;
        let root = work.path().join(format!("killed-{step}"));
        let recorder = disk.resume(&root, Duration::ZERO).unwrap();
        let id = create_token(&root.join("srv/data"));
        let after = recorder.stop();
        let mut cut = after.start();
        (0..after.len()).for_each(|i| after.advance(&mut cut, i));
        let left = work.path().join(format!("cut-{step}"));
        cut.materialize(Survival::Synced, &left).unwrap();
        let data = left.join("srv/data");
        let killed = log.describe(step);
        let tokens = TokenStore::load(&data).unwrap();
        assert!(
            tokens.list().iter().any(|t| t.id == id),
            "the token is lost, killed after {killed}"
        );
        let logged = if data.join("audit").is_dir() {
            records(&data, "token_create", "token")
        } else {
            Vec::new()
        };
        assert!(
            logged.contains(&json!(id)),
            "the record is lost, killed after {killed}"
        );
    }
    assert!(kills >= 6, "{kills}");
}

fn options(dir: &Path, key: &Arc<dyn KeyProvider>) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.encryption = Some(Arc::clone(key));
    o.wal.durability = Durability::Sync;
    o.wal.segment_max_bytes = 4096;
    o.background = false;
    o.flush_on_close = false;
    o.compaction.min_inputs = 2;
    o.old_segments_lifetime = Duration::ZERO;
    o.disk_reserve_bytes = 0;
    o.disk_reserve_ratio = 0.0;
    o
}

fn rotation() -> Rotation {
    Rotation {
        max_bytes: Some(1500),
        keep_files: Some(2),
        ..Rotation::default()
    }
}

fn rows(e: &Engine) -> usize {
    e.snapshot(&tenant()).scan_all().unwrap().len()
}

/// Everything that was acknowledged by either is there after a power cut at
/// any step, whatever the others had in progress; and the audit log, which
/// goes on while the database is closed, does not cost it its quick start.
#[test]
fn the_database_and_the_audit_log_survive_together() {
    journal::skip_os_syncs();
    const EACH: u64 = 24;
    let key: Arc<dyn KeyProvider> = Arc::new(StaticKeyProvider(SecretKey::from_bytes([7; 32])));
    let work = tempfile::tempdir().unwrap();
    let root = work.path().join("live");
    std::fs::create_dir(&root).unwrap();
    let data = root.join("data");
    let recorder = Recorder::start(&root, Duration::from_micros(300)).unwrap();
    // Marks: acknowledged batches, then `EACH * 10` + acknowledged records.
    let mut batches = 0;
    let mut logged = 0;
    for round in 0..3 {
        let e = Engine::open(options(&data, &key)).unwrap();
        assert_eq!(e.open_report().clean, round == 2);
        assert_eq!(rows(&e) as u64, batches);
        let log = AuditLog::open(&data).unwrap().with_rotation(rotation());
        std::thread::scope(|s| {
            s.spawn(|| {
                for n in batches..batches + EACH {
                    let ev = Event::new(tenant(), n as i64, n as i64);
                    e.write_batch(&tenant(), vec![ev]).unwrap();
                    recorder.mark(n + 1);
                    if n % 5 == 4 {
                        e.flush().unwrap();
                    }
                    if n % 11 == 10 {
                        e.compact().unwrap();
                    }
                }
            });
            s.spawn(|| {
                for n in logged..logged + EACH {
                    log.record("test", None, json!({"i": n})).unwrap();
                    recorder.mark(EACH * 10 + n + 1);
                }
            });
        });
        batches += EACH;
        logged += EACH;
        e.close().unwrap();
        log.record("server_stop", None, json!({})).unwrap();
        if round == 0 {
            rotate_data_keys(&[&data], &*key).unwrap();
        }
    }
    let missed = recorder.missed().unwrap();
    assert!(missed.is_empty(), "changed behind the recorder: {missed:?}");
    let log = recorder.stop();

    let mut disk = log.start();
    let (mut batches, mut logged) = (0, 0);
    let mut disks = 0;
    for step in 0..log.len() {
        log.advance(&mut disk, step);
        match log.mark(step) {
            Some(n) if n > EACH * 10 => logged = n - EACH * 10,
            Some(n) => batches = n,
            None => {}
        }
        // Every step that changes what survives would take minutes.
        if step % 5 != 0 {
            continue;
        }
        for survival in [Survival::Synced, Survival::Random(step as u64)] {
            disks += 1;
            let at = format!("{survival:?} after {}", log.describe(step));
            let left = work.path().join("left");
            disk.materialize(survival, &left).unwrap();
            let data = left.join("data");
            if batches > 0 || data.is_dir() {
                let e = Engine::open(options(&data, &key)).unwrap();
                let there = rows(&e) as u64;
                assert!(
                    (batches..=batches + 1).contains(&there),
                    "{at}: {there} batches, {batches} were acknowledged"
                );
            }
            if logged > 0 {
                let numbers = records(&data, "test", "i");
                let last = numbers.last().and_then(Value::as_u64);
                assert!(
                    last == Some(logged - 1) || last == Some(logged),
                    "{at}: {numbers:?}, {logged} records were acknowledged"
                );
                let log = AuditLog::open(&data).unwrap().with_rotation(rotation());
                log.record("test", None, json!({"i": 999})).unwrap();
                let after = records(&data, "test", "i");
                assert_eq!(after.last(), Some(&json!(999)), "{at}");
            }
            std::fs::remove_dir_all(&left).unwrap();
        }
    }
    eprintln!("{} steps, {disks} disks", log.len());
    assert!(disks > 200, "{disks}");
}
