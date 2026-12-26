//! Dry runs and read-only commands of `strata` leave a data directory as it
//! is, in whatever state they find it, also when a key is given for a
//! plaintext one (which would turn encryption on for good).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use stratadb_common::TenantId;
use stratadb_schema::Event;
use stratadb_storage::{Durability, Engine, EngineOptions};

fn strata(args: &[&str], key: Option<&Path>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_strata"));
    c.args(args).env_remove("STRATADB_KEY_FILE");
    if let Some(k) = key {
        c.arg("--key-file").arg(k);
    }
    c.output().unwrap()
}

/// Mode, modification time and content of everything under `dir`. The time of
/// a directory also shows a file that was created and deleted again.
fn tree(dir: &Path) -> BTreeMap<PathBuf, (u32, i64, i64, Vec<u8>)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        let m = std::fs::symlink_metadata(&p).unwrap();
        let mut bytes = Vec::new();
        if m.is_dir() {
            stack.extend(std::fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
        } else {
            bytes = std::fs::read(&p).unwrap();
        }
        out.insert(p, (m.mode(), m.mtime(), m.mtime_nsec(), bytes));
    }
    out
}

/// One segment, two rows only the WAL holds, a torn record after them, and a
/// temporary file: what a killed process leaves for recovery to clean up.
fn killed_engine(mut o: EngineOptions, key: Option<&Path>) {
    let dir = o.data_dir.clone();
    o.background = false;
    o.flush_on_close = false;
    o.wal.durability = Durability::Sync;
    o.encryption = key.map(|k| Arc::new(stratadb_crypto::FileKeyProvider::new(k)) as _);
    let e = Engine::open(o).unwrap();
    let tenant = TenantId::new("t").unwrap();
    for i in 0..4 {
        e.write_batch(&tenant, vec![Event::new(tenant.clone(), i, i)])
            .unwrap();
        if i == 0 {
            e.flush().unwrap();
        }
    }
    drop(e);
    let mut wal: Vec<_> = std::fs::read_dir(dir.join("wal"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    wal.sort();
    let last = wal.last().unwrap();
    let bytes = std::fs::read(last).unwrap();
    std::fs::write(last, &bytes[..bytes.len() - 3]).unwrap();
    std::fs::write(dir.join("MANIFEST.tmp"), "half").unwrap();
}

#[test]
fn dry_runs_and_checks_write_nothing() {
    let t = tempfile::tempdir().unwrap();
    let k = t.path().join("key");
    stratadb_crypto::generate_key_file(&k).unwrap();
    for (n, (encrypted, with_key, lock)) in [
        (false, false, false),
        (false, true, false),
        (false, true, true),
        (true, true, false),
        (true, false, false),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = t.path().join(format!("d{n}"));
        let made_with = encrypted.then_some(k.as_path());
        killed_engine(EngineOptions::new(&dir), made_with);
        killed_engine(stratadb_server::query_log::engine_options(&dir), made_with);
        if !lock {
            std::fs::remove_file(dir.join("LOCK")).unwrap();
        }
        let d = dir.to_str().unwrap();
        let config = t.path().join(format!("c{n}.toml"));
        std::fs::write(
            &config,
            format!(
                "config_version = 1\ndata_dir = \"{d}\"\n[encryption]\nkey_file = \"{}\"\n",
                k.display()
            ),
        )
        .unwrap();
        let before = tree(&dir);
        let deep = ["doctor", "--deep", "--config", config.to_str().unwrap()];
        for cmd in [
            &["doctor"][..],
            &deep,
            &["doctor", "host"],
            &["segments", "list"],
            &["segments", "verify"],
            &["indexes", "list"],
            &["indexes", "verify"],
            &["indexes", "rebuild", "--dry-run"],
            &["retention", "inspect"],
            &["keys", "status"],
            &["upgrade", "--dry-run"],
            &["wal", "truncate-damaged"],
        ] {
            let args = [cmd, &["--data-dir", d]].concat();
            let o = strata(&args, with_key.then_some(&k));
            let what = format!("{cmd:?}, encrypted: {encrypted}, key: {with_key}");
            assert!(tree(&dir) == before, "{what}: the directory changed");
            // Host readiness depends on the machine; the rest needs the key.
            if !cmd.contains(&"host") && (with_key || !encrypted) {
                let err = String::from_utf8_lossy(&o.stderr);
                assert!(o.status.success(), "{what}: {err}");
            }
            if cmd[0] == "upgrade" && with_key {
                let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
                let (turns_on, segments) = if encrypted {
                    ("on", 0)
                } else {
                    ("would be turned on", 1)
                };
                assert_eq!(v["encryption"], turns_on, "{v}");
                assert_eq!(v["segments_to_upgrade"], segments, "{v}");
                assert_eq!(v["segments_upgraded"], 0, "{v}");
            }
        }
    }
}

/// They answer for a directory at rest only, and do not create a missing one.
#[test]
fn dry_runs_need_an_existing_directory_that_is_not_in_use() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let d = dir.to_str().unwrap();
    let commands = [
        &["upgrade", "--dry-run", "--data-dir", d][..],
        &["segments", "verify", "--data-dir", d],
        &["indexes", "verify", "--data-dir", d],
        &["indexes", "rebuild", "--dry-run", "--data-dir", d],
        &["wal", "truncate-damaged", "--data-dir", d],
    ];
    let refused = |why: &str| {
        for args in commands {
            let o = strata(args, None);
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(!o.status.success() && err.contains(why), "{args:?}: {err}");
        }
    };
    refused("no MANIFEST");
    assert!(!dir.exists());
    killed_engine(EngineOptions::new(&dir), None);
    let lock = stratadb_storage::acquire_lock(&dir).unwrap();
    let before = tree(&dir);
    refused("in use");
    assert!(tree(&dir) == before);
    drop(lock);
}
