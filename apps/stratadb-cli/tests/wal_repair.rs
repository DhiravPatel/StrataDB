//! `strata wal truncate-damaged` through the real binary.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};
use stratadb_common::TenantId;
use stratadb_schema::Event;
use stratadb_storage::{Durability, Engine, EngineOptions};

fn strata(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_strata"))
        .args(args)
        .env_remove("STRATADB_KEY_FILE")
        .output()
        .unwrap()
}

/// One JSON document per output line of a successful command.
fn lines(o: &Output) -> Vec<Value> {
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{err}");
    let out = String::from_utf8_lossy(&o.stdout);
    out.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn error(o: &Output) -> String {
    assert!(!o.status.success());
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                out.insert(e.path(), std::fs::read(e.path()).unwrap());
            }
        }
    }
    out
}

/// Five acknowledged one-row batches; the first two are flushed to a segment.
/// Returns the WAL file and the offsets of its five records plus its length.
fn database(dir: &Path, key: Option<&Path>) -> (PathBuf, Vec<usize>) {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.flush_on_close = false;
    o.wal.durability = Durability::Sync;
    o.encryption = key.map(|k| std::sync::Arc::new(stratadb_crypto::FileKeyProvider::new(k)) as _);
    let e = Engine::open(o).unwrap();
    let tenant = TenantId::new("t").unwrap();
    for i in 1..=5 {
        let mut ev = Event::new(tenant.clone(), i, i);
        ev.event_id = Some(format!("e{i}"));
        e.write_batch(&tenant, vec![ev]).unwrap();
        if i == 2 {
            e.flush().unwrap();
        }
    }
    drop(e);
    let seg = dir.join("wal").join("wal-00000000000000000001.log");
    let data = std::fs::read(&seg).unwrap();
    let h = stratadb_wal::format::decode_header(&data, "t").unwrap();
    let mut offsets = vec![h.len()];
    while offsets[offsets.len() - 1] < data.len() {
        let at = offsets[offsets.len() - 1];
        let f = stratadb_wal::format::parse_frame(&data[at..], h.version).unwrap();
        offsets.push(at + f.encoded_len());
    }
    assert_eq!(offsets.len(), 6);
    (seg, offsets)
}

fn damage(file: &Path, at: usize) {
    let mut data = std::fs::read(file).unwrap();
    data[at] ^= 1;
    std::fs::write(file, data).unwrap();
}

fn repair(encrypted: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("db");
    let key = tmp.path().join("key");
    let mut args = vec!["wal", "truncate-damaged", "--data-dir"];
    args.push(data_dir.to_str().unwrap());
    if encrypted {
        stratadb_crypto::generate_key_file(&key).unwrap();
    }
    let (seg, at) = database(&data_dir, encrypted.then_some(key.as_path()));
    let with_key = |a: &[&str]| {
        let mut a = a.to_vec();
        if encrypted {
            a.extend(["--key-file", key.to_str().unwrap()]);
        }
        strata(&a)
    };
    if encrypted {
        assert!(error(&strata(&args)).contains("permission_denied"));
    }
    assert_eq!(lines(&with_key(&args))[0]["result"], "no damage");

    // Record 1 is damaged, 2..=5 are readable; 1 and 2 are also in a segment.
    damage(&seg, at[0] + stratadb_wal::format::FRAME_HEADER_LEN);
    let before = files(&data_dir);
    let mut status = vec!["status", "--data-dir"];
    status.push(data_dir.to_str().unwrap());
    assert!(error(&with_key(&status)).contains("strata wal truncate-damaged"));
    let out = lines(&with_key(&args));
    assert_eq!(files(&data_dir), before, "a dry run changes nothing");
    let (summary, records) = out.split_last().unwrap();
    for (r, i) in records.iter().zip(1..) {
        assert_eq!(r["seq"], i + 1);
        assert_eq!(r["offset"], at[i]);
        assert_eq!(r["bytes"], at[i + 1] - at[i]);
        assert_eq!(r["also_in_segments"], i == 1);
    }
    assert_eq!(records.len(), 4);
    let tail = &before[&seg][at[0]..];
    assert_eq!(summary["result"], "dry run");
    assert_eq!(summary["discarded"], false);
    assert_eq!(summary["segment"], json!(seg));
    assert_eq!(summary["offset"], at[0]);
    assert_eq!(summary["bytes"], tail.len());
    assert_eq!(summary["damaged_seq"], 1);
    assert_eq!(summary["readable_records"], 4);
    assert_eq!(summary["lost_seqs"], json!({"first": 3, "last": 5}));

    args.push("--accept-data-loss");
    // Not while another process uses the directory.
    let lock = stratadb_storage::acquire_lock(&data_dir).unwrap();
    assert!(error(&with_key(&args)).contains("in use"));
    drop(lock);
    assert_eq!(files(&data_dir), before);

    let out = lines(&with_key(&args));
    let done = &out[out.len() - 1];
    assert_eq!(done["discarded"], true);
    assert_eq!(done["lost_seqs"], json!({"first": 3, "last": 5}));
    let saved = done["saved_to"].as_str().unwrap();
    assert!(saved.contains("/quarantine/"), "{saved}");
    assert_eq!(std::fs::read(saved).unwrap(), tail);
    // The name tells whether the saved records are encrypted.
    let plaintext = stratadb_storage::plaintext_files(&data_dir).unwrap();
    assert_eq!(plaintext.contains(&PathBuf::from(saved)), !encrypted);
    let mut query = vec!["query", "--data-dir", data_dir.to_str().unwrap()];
    query.extend([
        "--tenant",
        "t",
        "SELECT event_id FROM logs ORDER BY event_id",
    ]);
    assert_eq!(
        lines(&with_key(&query)),
        [json!({"event_id": "e1"}), json!({"event_id": "e2"})]
    );
    assert_eq!(lines(&with_key(&args))[0]["result"], "no damage");
}

#[test]
fn damaged_tail_is_shown_then_saved_and_discarded() {
    repair(false);
}

#[test]
fn encrypted_damaged_tail() {
    repair(true);
}

/// Even with the flag, nothing else is touched: a torn tail is left to normal
/// recovery, other damage and wrong directories are errors.
#[test]
fn other_states_are_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("db");
    let run = |d: &Path| {
        let d = d.to_str().unwrap();
        strata(&[
            "wal",
            "truncate-damaged",
            "--accept-data-loss",
            "--data-dir",
            d,
        ])
    };
    let (seg, at) = database(&dir, None);
    damage(&seg, at[4]);
    let before = files(&dir);
    let out = lines(&run(&dir));
    assert_eq!(out[0]["result"], "not needed", "{out:?}");
    assert_eq!(out[0]["bytes"], at[5] - at[4]);
    assert_eq!(files(&dir), before);

    damage(&seg, 3); // the header
    let before = files(&dir);
    assert!(error(&run(&dir)).contains("corruption"));
    assert_eq!(files(&dir), before);

    let empty = tmp.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert!(error(&run(&empty)).contains("MANIFEST"));
    assert!(files(&empty).is_empty());
}
