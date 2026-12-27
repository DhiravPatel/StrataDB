//! System tables without a server (ADR-0067): `strata query` and `strata
//! shell` read those that come from the data directory and the program, and
//! say of the others that they need a server.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn strata(args: &[&str], input: &str) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_strata"))
        .args(args)
        .env_remove("STRATADB_KEY_FILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that reads no input may have closed it already.
    let _ = c.stdin.take().unwrap().write_all(input.as_bytes());
    c.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A data directory with 12 rows of tenant `acme` in one segment.
fn data(dir: &Path, key: &[&str]) -> String {
    let path = |n: &str| dir.join(n).to_str().unwrap().to_owned();
    let (d, file) = (path("data"), path("in.ndjson"));
    let line = |i: i32| format!("{{\"service\":\"web\",\"body\":\"line {i}\"}}\n");
    std::fs::write(&file, (0..12).map(line).collect::<String>()).unwrap();
    let run = |args: &[&str]| {
        let o = strata(&[args, key].concat(), "");
        assert!(o.status.success(), "{args:?}: {}", text(&o.stderr));
    };
    run(&["init", "--data-dir", &d]);
    let tenant = ["--data-dir", &d, "--tenant", "acme"];
    run(&[&["ingest"], &tenant[..], &["--file", &file]].concat());
    run(&["flush", "--data-dir", &d]);
    d
}

fn query(d: &str, tenant: &str, sql: &str, key: &[&str]) -> Vec<serde_json::Value> {
    let args = ["query", "--data-dir", d, "--tenant", tenant, sql];
    let o = strata(&[&args[..], key].concat(), "");
    assert!(o.status.success(), "{sql}: {}", text(&o.stderr));
    let out = text(&o.stdout);
    out.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn query_reads_the_tables_that_need_no_server() {
    let t = tempfile::tempdir().unwrap();
    let d = data(t.path(), &[]);
    let parts = "SELECT table_name, rows, encrypted FROM system.parts";
    assert_eq!(
        query(&d, "acme", parts, &[]),
        [serde_json::json!({"table_name": "logs", "rows": 12, "encrypted": false})]
    );
    assert!(query(&d, "other", parts, &[]).is_empty());
    let info = query(&d, "acme", "SELECT version FROM system.build_info", &[]);
    assert_eq!(info[0]["version"], env!("CARGO_PKG_VERSION"));
    let columns = "SELECT count(*) AS n FROM system.columns WHERE table_name = 'system.parts'";
    assert_eq!(query(&d, "acme", columns, &[])[0]["n"], 12);

    for table in ["query_log", "snapshots", "workload_stats", "metrics"] {
        let sql = format!("SELECT * FROM system.{table}");
        let args = ["query", "--data-dir", &d, "--tenant", "acme", &sql];
        let o = strata(&args, "");
        let e: serde_json::Value =
            serde_json::from_str(text(&o.stderr).trim().lines().last().unwrap()).unwrap();
        assert!(!o.status.success());
        assert_eq!(e["error"], "unsupported");
        let message = e["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("system.{table} needs a running server")),
            "{message}"
        );
    }
}

#[test]
fn encrypted_segments_say_so() {
    let t = tempfile::tempdir().unwrap();
    let k = t.path().join("key").to_str().unwrap().to_owned();
    assert!(strata(&["keys", "generate", "--output", &k], "")
        .status
        .success());
    let key = ["--key-file", &k];
    let d = data(t.path(), &key);
    assert_eq!(
        query(&d, "acme", "SELECT rows, encrypted FROM system.parts", &key),
        [serde_json::json!({"rows": 12, "encrypted": true})]
    );
}

#[test]
fn the_shell_shows_them() {
    let t = tempfile::tempdir().unwrap();
    let d = data(t.path(), &[]);
    let args = ["shell", "--data-dir", &d, "--tenant", "acme"];
    let input = "\\format csv\n\
                 SELECT rows, encrypted, table_name FROM system.parts;\n\
                 SELECT * FROM system.metrics;\n\
                 SELECT name, type FROM system.columns WHERE table_name = 'system.metrics'\n\
                 ORDER BY position;\n\\help\n";
    let o = strata(&args, input);
    let out = text(&o.stdout);
    for part in [
        "rows,encrypted,table_name\n12,false,logs\n",
        "ERROR: unsupported: ",
        "system.metrics needs a running server",
        "name,type\nname,string\nlabels,string\nvalue,float\n",
        "Tables: logs,\nsystem.parts",
    ] {
        assert!(out.contains(part), "{part:?} is not in: {out}");
    }
    assert_eq!(o.status.code(), Some(3), "a statement failed");

    // The default format, with a NULL and a timestamp.
    let sql = "SELECT version, git_commit, event_encoding FROM system.build_info;\n\
               SELECT * FROM system.parts;\n";
    let o = strata(&args, sql);
    let out = text(&o.stdout);
    assert!(o.status.success(), "{out}");
    assert!(
        out.contains("git_commit") && out.contains("max_event_time"),
        "{out}"
    );
}
