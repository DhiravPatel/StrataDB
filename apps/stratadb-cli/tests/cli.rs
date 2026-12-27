//! End-to-end test of the `strata` binary: init → ingest (with a rejected
//! line) → query → status → segments verify.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::io::Write;
use std::process::{Command, Output};

fn strata(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_strata"))
        .args(args)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let d = data.to_str().unwrap();
    assert!(strata(&["init", "--data-dir", d]).status.success());

    let input = dir.path().join("events.ndjson");
    let mut f = std::fs::File::create(&input).unwrap();
    let now = stratadb_common::time::format_rfc3339(stratadb_common::time::now_unix_nanos());
    for i in 0..10 {
        let sev = if i % 2 == 0 { "ERROR" } else { "info" };
        writeln!(f, r#"{{"event_time":"{now}","service":"api","severity":"{sev}","body":"m{i}","attributes":{{"n":{i}}}}}"#).unwrap();
    }
    writeln!(f, "{{not json").unwrap();
    writeln!(f, r#"{{"ingest_time": 1}}"#).unwrap();
    drop(f);

    let o = strata(&[
        "ingest",
        "--data-dir",
        d,
        "--tenant",
        "acme",
        "--file",
        input.to_str().unwrap(),
    ]);
    assert_eq!(o.status.code(), Some(3), "partial rejection exit code");
    let summary: serde_json::Value = serde_json::from_str(stdout(&o).trim()).unwrap();
    assert_eq!(summary["accepted"], 10);
    assert_eq!(summary["rejected"], 2);
    let errs = String::from_utf8_lossy(&o.stderr);
    assert!(
        errs.contains(r#""line":11"#) && errs.contains(r#""line":12"#),
        "{errs}"
    );

    let o = strata(&[
        "query",
        "--data-dir",
        d,
        "--tenant",
        "acme",
        "SELECT severity, count(*) AS n FROM logs GROUP BY severity ORDER BY severity",
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        stdout(&o).trim(),
        "{\"n\":5,\"severity\":\"ERROR\"}\n{\"n\":5,\"severity\":\"INFO\"}"
    );

    // Another tenant sees nothing.
    let o = strata(&[
        "query",
        "--data-dir",
        d,
        "--tenant",
        "other",
        "SELECT count(*) AS n FROM logs",
    ]);
    assert_eq!(stdout(&o).trim(), "{\"n\":0}");

    // Bad SQL → error JSON and failure exit code.
    let o = strata(&[
        "query",
        "--data-dir",
        d,
        "--tenant",
        "acme",
        "SELECT * FROM nowhere",
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("invalid_input"));

    let o = strata(&["segments", "verify", "--data-dir", d]);
    assert!(stdout(&o).contains("\"result\":\"ok\""), "{}", stdout(&o));
    let o = strata(&["status", "--data-dir", d]);
    let s: serde_json::Value = serde_json::from_str(stdout(&o).trim()).unwrap();
    assert_eq!(s["segment_rows"], 10);
    assert_eq!(s["failed"], serde_json::Value::Null);

    // Backup → verify → restore drill through the binary.
    let bk = dir.path().join("bk");
    let o = strata(&[
        "backup",
        "create",
        "--data-dir",
        d,
        "--output",
        bk.to_str().unwrap(),
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = strata(&["backup", "verify", bk.to_str().unwrap()]);
    assert!(stdout(&o).contains("\"result\":\"ok\""));
    let restored = dir.path().join("restored");
    let o = strata(&[
        "backup",
        "restore",
        bk.to_str().unwrap(),
        "--data-dir",
        restored.to_str().unwrap(),
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = strata(&[
        "query",
        "--data-dir",
        restored.to_str().unwrap(),
        "--tenant",
        "acme",
        "SELECT count(*) AS n FROM logs",
    ]);
    assert_eq!(stdout(&o).trim(), "{\"n\":10}");
    // Retention + compaction commands.
    let o = strata(&[
        "retention",
        "set",
        "--data-dir",
        d,
        "--tenant",
        "acme",
        "--max-age-days",
        "30",
        "--hold",
    ]);
    assert!(o.status.success());
    assert!(stdout(&strata(&["retention", "inspect", "--data-dir", d])).contains("\"hold\":true"));
    assert!(strata(&["retention", "enforce", "--data-dir", d])
        .status
        .success());
    assert!(strata(&["compact", "--data-dir", d]).status.success());
}

/// A damaged segment does not stop retention for the other tenants, but the
/// command fails: expired rows are still there.
#[test]
fn retention_enforce_reports_a_segment_it_cannot_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let d = data.to_str().unwrap();
    assert!(strata(&["init", "--data-dir", d]).status.success());
    let input = dir.path().join("e.ndjson");
    let now = stratadb_common::time::now_unix_nanos();
    let lines = [now - 2 * 86_400_000_000_000, now].map(|t| {
        let t = stratadb_common::time::format_rfc3339(t);
        format!("{{\"event_time\":\"{t}\"}}\n")
    });
    std::fs::write(&input, lines.concat()).unwrap();
    let input = input.to_str().unwrap();
    for t in ["a", "b"] {
        let to = ["--data-dir", d, "--tenant", t];
        for args in [
            [&["ingest"][..], &to, &["--file", input]].concat(),
            [&["retention", "set"][..], &to, &["--max-age-days", "1"]].concat(),
        ] {
            let o = strata(&args);
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
    }
    let segments = data.join("segments").join("a");
    let file = std::fs::read_dir(segments).unwrap().next().unwrap();
    let file = file.unwrap().path();
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[24] ^= 0xFF;
    std::fs::write(&file, bytes).unwrap();

    let o = strata(&["retention", "enforce", "--data-dir", d]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && err.contains("checksum"), "{err}");
    let r: serde_json::Value = serde_json::from_str(stdout(&o).trim()).unwrap();
    let n = |k: &str| r[k].as_u64().unwrap();
    assert_eq!(
        (
            n("segments_failed"),
            n("segments_rewritten"),
            n("rows_deleted")
        ),
        (1, 1, 1),
        "{r}"
    );
}

/// A destination given as a bare name is made in the current directory.
#[test]
fn bare_relative_destinations() {
    let t = tempfile::tempdir().unwrap();
    std::fs::write(t.path().join("in.ndjson"), "{\"body\":\"x\"}\n").unwrap();
    let run = |args: &str| {
        let o = Command::new(env!("CARGO_BIN_EXE_strata"))
            .args(args.split(' '))
            .current_dir(t.path())
            .env_remove("STRATADB_KEY_FILE")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(o.status.success(), "{args}: {err}");
        stdout(&o)
    };
    run("init --data-dir db");
    run("ingest --data-dir db --tenant t --file in.ndjson --report rep.json");
    run("backup create --data-dir db --output b1");
    run("upgrade --data-dir db --backup-to b2");
    run("backup restore b1 --data-dir r1");
    run("export --data-dir r1 --tenant t --output out.ndjson");
    run("keys generate --output key");
    for made in ["rep.json", "b1/BACKUP", "b2/BACKUP", "out.ndjson", "key"] {
        assert!(t.path().join(made).is_file(), "{made}");
    }
    let status: serde_json::Value = serde_json::from_str(&run("status --data-dir r1")).unwrap();
    assert_eq!(status["segment_rows"], 1, "{status}");
}

#[test]
fn indexes_list_verify_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().join("data");
    let d = d.to_str().unwrap();
    assert!(strata(&["init", "--data-dir", d]).status.success());
    let input = dir.path().join("e.ndjson");
    let mut f = std::fs::File::create(&input).unwrap();
    for i in 0..30 {
        writeln!(
            f,
            r#"{{"body":"m{i}","trace_id":"{i:032x}","attributes":{{"request_id":"r{i}"}}}}"#
        )
        .unwrap();
    }
    drop(f);
    assert!(strata(&[
        "ingest",
        "--data-dir",
        d,
        "--tenant",
        "t",
        "--file",
        input.to_str().unwrap()
    ])
    .status
    .success());
    let o = strata(&["indexes", "list", "--data-dir", d]);
    assert!(o.status.success());
    let rows: Vec<serde_json::Value> = stdout(&o)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["bloom"].to_string().contains("request_id"));
    assert!(rows[0]["ngram"].to_string().contains("ngram(body)"));
    let o = strata(&["indexes", "verify", "--data-dir", d]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let last: serde_json::Value = serde_json::from_str(stdout(&o).lines().last().unwrap()).unwrap();
    assert_eq!(last["result"], "ok");
    let o = strata(&["indexes", "rebuild", "--data-dir", d, "--dry-run"]);
    let r: serde_json::Value = serde_json::from_str(stdout(&o).trim()).unwrap();
    assert_eq!(
        (r["stale"].as_u64(), r["rebuilt"].as_u64()),
        (Some(0), Some(0))
    );
}

/// A bare name is a directory beside the caller: its parent path is empty, and
/// fsyncing that used to fail after the backup was already published.
#[test]
fn backup_and_restore_take_a_bare_name() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_strata"))
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?}: {o:?}");
    };
    run(&["init", "--data-dir", "d"]);
    run(&["backup", "create", "--data-dir", "d", "--output", "b"]);
    run(&["backup", "verify", "b"]);
    run(&["backup", "restore", "b", "--data-dir", "r"]);
}

/// `strata` does not know how long the server remembers idempotency keys, so a
/// merge it does keeps those of the longest window a server can have.
#[test]
fn a_merge_keeps_keys_older_than_the_default_window() {
    use stratadb_storage::idempotency::{encode_record, IdempotencyKey, MAX_WINDOW};
    use stratadb_storage::{Engine, EngineOptions};
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.idempotency_window = MAX_WINDOW;
        Engine::open(o).unwrap()
    };
    let t = stratadb_common::TenantId::new("t").unwrap();
    let event = |i| stratadb_schema::Event::new(t.clone(), i, 0);
    let key = IdempotencyKey::new("three-days-old", [1; 32]).unwrap();
    open().close().unwrap();
    // A batch committed three days ago.
    let wal = stratadb_wal::Wal::open(
        &dir.path().join("wal"),
        stratadb_wal::WalOptions::default(),
        0,
        |_, _, _| Ok(()),
    );
    let (wal, _) = wal.unwrap();
    let then = stratadb_common::time::now_unix_millis() - 3 * 86_400_000;
    let batch = stratadb_schema::codec::encode_batch(&[event(0)]);
    let record = encode_record(&key, then, &batch);
    let seq = wal
        .append(stratadb_wal::RecordType::IdempotentEventBatch, &record)
        .unwrap();
    drop(wal);
    // Four segments, the first with the key.
    let e = open();
    for i in 1..=4 {
        e.flush().unwrap();
        if i < 4 {
            e.write_batch(&t, vec![event(i)]).unwrap();
        }
    }
    e.close().unwrap();
    let o = strata(&["compact", "--data-dir", dir.path().to_str().unwrap()]);
    assert!(o.status.success(), "{o:?}");
    let e = open();
    assert_eq!(e.snapshot(&t).segments().len(), 1);
    let again = e
        .write_batch_idempotent(&t, vec![event(0)], Some(key))
        .unwrap();
    assert!(again.duplicate);
    assert_eq!(again.commit_seq, seq);
}
