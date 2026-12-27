//! The files of the audit log (ADR-0069): a tail torn by a crash is moved
//! aside and reported, an altered log is refused, rotation keeps one chain
//! through all files, and old files leave a record when they are removed.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use serde_json::{json, Value};
use stratadb_common::ErrorKind;
use stratadb_server::audit::{check, show, verify, AuditLog, Filter, Rotation};

/// Written by the version before ADR-0069: `strata-server token create`,
/// `token revoke`, `serve` with one failed login, and a stop.
const V1: &str = r#"{"hash":"bcd84b37975cd615e257dd62b3759b2e9a80503cd725e4d48c85b0fd12c4824a","record":{"details":{"expires_ms":1800900718519,"permissions":["ingest","query"],"source":"cli"},"event":"token_create","prev":"genesis","seq":0,"tenant":"acme","token_id":"bba301b372d7b02c","ts":"2026-12-26T18:11:58.572405000Z"}}
{"hash":"80d43c231833970c553beb371dd130d020e43bc3d28ea45b05583c0df72e4f6c","record":{"details":{"expires_ms":null,"permissions":["cluster.admin"],"source":"cli"},"event":"token_create","prev":"bcd84b37975cd615e257dd62b3759b2e9a80503cd725e4d48c85b0fd12c4824a","seq":1,"tenant":"other","token_id":"15f1f1ffd83e8d18","ts":"2026-12-26T18:11:58.670282000Z"}}
{"hash":"0c2a36468f5e68a73df88025d631e06c06b983537040da9291b4dc9e4803418f","record":{"details":{"id":"bba301b372d7b02c","source":"cli"},"event":"token_revoke","prev":"80d43c231833970c553beb371dd130d020e43bc3d28ea45b05583c0df72e4f6c","seq":2,"tenant":null,"token_id":null,"ts":"2026-12-26T18:11:58.718003000Z"}}
{"hash":"b02a9f2129339e28f5c87e2569a8fa8020d41cd2f81f9495649d8c9a4e6634ea","record":{"details":{"listen":"127.0.0.1:18471","tls":false},"event":"server_start","prev":"0c2a36468f5e68a73df88025d631e06c06b983537040da9291b4dc9e4803418f","seq":3,"tenant":null,"token_id":null,"ts":"2026-12-26T18:11:58.968939000Z"}}
{"hash":"d0c8b297db6c090a6e1b7c078a40abdc4ca71b5956d804ebbfb7652b20408e35","record":{"details":{"permission":"any","reason":"unauthenticated"},"event":"auth_failure","prev":"b02a9f2129339e28f5c87e2569a8fa8020d41cd2f81f9495649d8c9a4e6634ea","seq":4,"tenant":null,"token_id":null,"ts":"2026-12-26T18:12:10.851370000Z"}}
{"hash":"5f3269ae56f94da7f0b4b079fa91fe67054b21291c182f10bcb48adf6f4f6094","record":{"details":{},"event":"server_stop","prev":"d0c8b297db6c090a6e1b7c078a40abdc4ca71b5956d804ebbfb7652b20408e35","seq":5,"tenant":null,"token_id":null,"ts":"2026-12-26T18:12:10.861280000Z"}}
"#;

/// Rotate with every record after the first of a file.
fn always() -> Rotation {
    Rotation {
        max_bytes: Some(1),
        ..Rotation::default()
    }
}

fn rotating(dir: &Path, r: Rotation) -> AuditLog {
    AuditLog::open(dir).unwrap().with_rotation(r)
}

fn log_with(text: &[u8]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    AuditLog::open(dir.path()).unwrap();
    std::fs::write(AuditLog::path_for(dir.path()), text).unwrap();
    dir
}

/// Names of the audit files, sorted: the rotated ones, then `audit.log`.
fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir.join("audit"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    out.sort();
    out
}

fn file(dir: &Path, name: &str) -> PathBuf {
    dir.join("audit").join(name)
}

fn lines(dir: &Path, filter: &Filter) -> Vec<Value> {
    let mut out = Vec::new();
    let s = show(dir, filter, |raw| {
        out.push(serde_json::from_slice::<Value>(raw).unwrap()["record"].take());
        Ok(())
    })
    .unwrap();
    assert!(s.broken.is_none(), "{:?}", s.broken);
    out
}

fn events(dir: &Path) -> Vec<String> {
    lines(dir, &Filter::default())
        .iter()
        .map(|r| r["event"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_log_of_the_first_version_is_read_continued_and_rotated_in_place() {
    let dir = log_with(V1.as_bytes());
    let dir = dir.path();
    let s = check(dir).unwrap();
    assert!(s.broken.is_none());
    assert_eq!((s.files, s.bytes, s.records), (1, V1.len() as u64, 6));
    assert_eq!(s.last.unwrap().1, V1.lines().last().unwrap()[9..73]);

    // Without rotation the file only grows.
    AuditLog::open(dir)
        .unwrap()
        .record("token_create", Some(("t", "acme")), json!({}))
        .unwrap();
    assert_eq!(names(dir), ["audit.log"]);
    let v1_and_one = std::fs::read_to_string(AuditLog::path_for(dir)).unwrap();
    assert!(v1_and_one.starts_with(V1));

    rotating(dir, always())
        .record("server_start", None, json!({}))
        .unwrap();
    let old = "audit-00000000000000000000.log";
    assert_eq!(names(dir), [old, "audit.log"]);
    assert_eq!(
        std::fs::read_to_string(file(dir, old)).unwrap(),
        v1_and_one,
        "the old lines are not touched"
    );
    let r = lines(dir, &Filter::default());
    assert_eq!(r.len(), 9);
    assert_eq!(r[7]["event"], "audit_rotated");
    assert_eq!(r[7]["seq"], 7);
    assert_eq!(r[7]["details"]["format"], 2);
    assert_eq!(r[7]["details"]["previous_file"], old);
    assert_eq!(r[7]["details"]["previous_hash"], r[7]["prev"]);
    assert_eq!(verify(dir).unwrap(), 9);
}

#[test]
fn a_torn_tail_is_moved_aside_and_reported() {
    let last = V1.trim_end().rfind('\n').unwrap() + 1;
    // Every cut inside the last record, but for its newline.
    for cut in [last + 1, last + 70, last + 200, V1.len() - 2] {
        let dir = log_with(&V1.as_bytes()[..cut]);
        let dir = dir.path();
        let tail = &V1.as_bytes()[last..cut];
        // Reading reports it and changes nothing.
        let s = check(dir).unwrap();
        assert!(s.broken.is_none());
        assert_eq!((s.records, s.torn_bytes), (5, tail.len() as u64));
        assert_eq!(names(dir), ["audit.log"]);

        AuditLog::open(dir)
            .unwrap()
            .record("server_start", None, json!({}))
            .unwrap();
        assert_eq!(verify(dir).unwrap(), 7);
        let r = lines(dir, &Filter::default());
        assert_eq!(r[5]["event"], "audit_tail_moved");
        let moved = &r[5]["details"]["files"][0];
        assert_eq!(moved["bytes"], tail.len());
        let name = moved["file"].as_str().unwrap();
        let hash = moved["sha256"].as_str().unwrap();
        assert_eq!(
            name,
            format!("audit-00000000000000000005-{}.torn", &hash[..16])
        );
        assert_eq!(std::fs::read(file(dir, name)).unwrap(), tail);
        assert_eq!(names(dir), [name, "audit.log"]);
        // Once: later records do not report it again.
        AuditLog::open(dir)
            .unwrap()
            .record("server_stop", None, json!({}))
            .unwrap();
        assert_eq!(
            events(dir)[5..],
            ["audit_tail_moved", "server_start", "server_stop"]
        );
    }
}

/// The very first record can be cut off too, and blocks the disk never got
/// read as zero bytes, wherever they are in what was being written.
#[test]
fn other_ends_a_crash_leaves() {
    for (text, kept) in [
        (b"{\"hash\":\"12".to_vec(), 0),
        (vec![0; 700], 0),
        ([V1.as_bytes(), &[0; 700]].concat(), 6),
        (
            [V1.as_bytes(), &[0; 300], b"\"ts\":\"2026\"}}\n"].concat(),
            6,
        ),
        (
            [V1.as_bytes(), b"{\"hash\":\"12", &[0; 300], b"\"}}\n{\"ha"].concat(),
            6,
        ),
    ] {
        let dir = log_with(&text);
        let dir = dir.path();
        AuditLog::open(dir)
            .unwrap()
            .record("server_start", None, json!({}))
            .unwrap();
        assert_eq!(verify(dir).unwrap(), kept + 2, "{text:?}");
        assert_eq!(
            events(dir)[kept as usize..],
            ["audit_tail_moved", "server_start"]
        );
    }
}

#[test]
fn a_complete_record_without_its_newline_is_kept() {
    let dir = log_with(V1.trim_end().as_bytes());
    let dir = dir.path();
    let s = check(dir).unwrap();
    assert!(s.broken.is_none());
    assert_eq!((s.records, s.torn_bytes), (6, 0));
    AuditLog::open(dir)
        .unwrap()
        .record("server_start", None, json!({}))
        .unwrap();
    assert_eq!(verify(dir).unwrap(), 7);
    assert_eq!(names(dir), ["audit.log"]);
    assert_eq!(events(dir)[5..], ["server_stop", "server_start"]);
}

#[test]
fn an_altered_end_is_refused_not_repaired() {
    let last = V1.trim_end().rfind('\n').unwrap() + 1;
    let altered = V1.replace("server_stop", "server_sto0");
    let cases = [
        // A whole line that is wrong, with and without its newline.
        altered.clone(),
        altered.trim_end().to_owned(),
        // Text that no append of ours can leave.
        format!("{V1}garbage\n"),
        // A break further up, below a torn line.
        format!("{}{{\"ha", V1.replace("\"seq\":2", "\"seq\":9")),
        // Zeros over a record that others follow.
        format!("{}{}\n{}", &V1[..last - 40], "\0".repeat(39), &V1[last..]),
    ];
    for text in cases {
        let dir = log_with(text.as_bytes());
        let dir = dir.path();
        assert!(check(dir).unwrap().broken.is_some(), "{text}");
        for r in [None, Some(always())] {
            let mut log = AuditLog::open(dir).unwrap();
            if let Some(r) = r {
                log = log.with_rotation(r);
            }
            let e = log.record("server_start", None, json!({}));
            // Zeros above an intact last line are found by verification only.
            if !text.contains('\0') {
                assert_eq!(e.unwrap_err().kind(), ErrorKind::Corruption, "{text}");
                assert_eq!(
                    std::fs::read(AuditLog::path_for(dir)).unwrap(),
                    text.as_bytes()
                );
                assert_eq!(names(dir), ["audit.log"]);
            }
        }
        assert_eq!(verify(dir).unwrap_err().kind(), ErrorKind::Corruption);
        assert!(check(dir).unwrap().broken.is_some());
    }
}

/// The hash covers the parsed record. Text that a JSON parser drops would be
/// shown by `audit-show`, and read by tools that keep the first of two keys.
#[test]
fn text_that_the_hash_does_not_cover_is_refused() {
    let last = V1.trim_end().rfind('\n').unwrap() + 1;
    for (from, to) in [
        (r#""event":"#, r#""event":"nothing","event":"#),
        (r#""record":"#, r#""record":{},"record":"#),
        (r#""record":"#, r#""note":"nothing","record":"#),
        (r#""record":"#, r#""record": "#),
    ] {
        // In the last line, which every append reads, and in the first.
        let end = format!("{}{}", &V1[..last], V1[last..].replacen(from, to, 1));
        for (text, line) in [(end, 6), (V1.replacen(from, to, 1), 1)] {
            let dir = log_with(text.as_bytes());
            let e = verify(dir.path()).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Corruption);
            assert!(e.to_string().contains(&format!("line {line}:")), "{e}");
            if line == 6 {
                let log = AuditLog::open(dir.path()).unwrap();
                let e = log.record("server_start", None, json!({})).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::Corruption);
                let stored = std::fs::read(AuditLog::path_for(dir.path())).unwrap();
                assert_eq!(stored, text.as_bytes());
            }
        }
    }
}

/// `n` files of two records each and `audit.log`, all kept.
fn rotated(n: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let log = rotating(dir.path(), always());
    for i in 0..=n + 1 {
        log.record("test", Some(("tok", "acme")), json!({"i": i}))
            .unwrap();
    }
    assert_eq!(names(dir.path()).len(), n + 1);
    dir
}

#[test]
fn replaced_and_removed_files_are_detected() {
    let dir = rotated(4);
    let all = names(dir.path());
    let n = verify(dir.path()).unwrap();
    assert_eq!(n, 10);
    let s = check(dir.path()).unwrap();
    assert_eq!((s.files, s.first_seq, s.last.unwrap().0), (5, Some(0), 9));
    let broken = |dir: &Path, what: &str| {
        let e = verify(dir).expect_err(what);
        assert_eq!(e.kind(), ErrorKind::Corruption, "{what}: {e}");
    };
    for name in &all {
        let p = file(dir.path(), name);
        let content = std::fs::read(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        broken(dir.path(), "a file is missing");
        std::fs::write(&p, b"").unwrap();
        broken(dir.path(), "a file is empty");
        std::fs::write(&p, &content[..50]).unwrap();
        broken(dir.path(), "a file has no complete record");
        if name == "audit.log" {
            // Not a torn end: a writer would begin a second chain.
            let log = AuditLog::open(dir.path()).unwrap();
            let e = log.record("test", None, json!({})).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Corruption);
            assert_eq!(std::fs::read(&p).unwrap(), &content[..50]);
        }
        // The end of a finished file is gone: no crash does that.
        std::fs::write(&p, &content[..content.len() - 1]).unwrap();
        if name != "audit.log" {
            broken(dir.path(), "a finished file is cut");
        }
        // A chain of its own under the name of the file.
        let other = rotated(4);
        std::fs::copy(file(other.path(), name), &p).unwrap();
        broken(dir.path(), "a file is replaced");
        std::fs::write(&p, &content).unwrap();
        assert_eq!(verify(dir.path()).unwrap(), n);
    }
    // Nor under another name.
    std::fs::rename(
        file(dir.path(), &all[1]),
        file(dir.path(), "audit-00000000000000000001.log"),
    )
    .unwrap();
    broken(dir.path(), "a file is renamed");
    // A writer refuses to begin a new log beside old files.
    std::fs::remove_file(AuditLog::path_for(dir.path())).unwrap();
    let e = AuditLog::open(dir.path())
        .unwrap()
        .record("test", None, json!({}))
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Corruption);
    assert!(!AuditLog::path_for(dir.path()).exists());
}

#[test]
fn old_files_are_removed_with_a_record() {
    let keep_two = Rotation {
        keep_files: Some(2),
        ..always()
    };
    let dir = rotated(5);
    let d = dir.path();
    let before = names(d);
    let torn = "audit-00000000000000000001-0123456789abcdef.torn";
    std::fs::write(file(d, torn), b"x").unwrap();
    rotating(d, keep_two.clone())
        .record("test", None, json!({"i": 7}))
        .unwrap();
    // The rotation this record caused made a sixth file; four went.
    let after = names(d);
    assert_eq!(after.len(), 3);
    assert_eq!(after[..1], before[4..5]);
    let removed = lines(
        d,
        &Filter {
            events: vec!["audit_file_removed".into()],
            ..Filter::default()
        },
    );
    let files: Vec<_> = removed.iter().map(|r| &r["details"]["file"]).collect();
    assert_eq!(files, before[..4].iter().collect::<Vec<_>>());
    assert_eq!(removed[0]["details"]["torn_files"], json!([torn]));
    let s = check(d).unwrap();
    assert!(s.broken.is_none(), "{:?}", s.broken);
    assert_eq!(s.first_seq, Some(8));

    // Again and again, also when the records about it are removed in turn.
    let log = rotating(d, keep_two);
    for i in 0..6 {
        log.record("test", None, json!({"i": i})).unwrap();
        assert!(names(d).len() <= 3);
        verify(d).unwrap();
    }
    // Without the record that explains it, a missing file is a break.
    std::fs::remove_file(file(d, &names(d)[0])).unwrap();
    let e = verify(d).unwrap_err().to_string();
    assert!(e.contains("no record says"), "{e}");
}

/// A damaged file, and one the next file does not continue, are evidence.
#[test]
fn damaged_files_are_not_removed() {
    let keep_one = Rotation {
        max_bytes: None,
        keep_files: Some(1),
        ..Rotation::default()
    };
    let damaged = rotated(4);
    let p = file(damaged.path(), &names(damaged.path())[1]);
    let text = std::fs::read(&p).unwrap();
    std::fs::write(&p, &text[..text.len() - 9]).unwrap();
    let missing = rotated(4);
    std::fs::remove_file(file(missing.path(), &names(missing.path())[1])).unwrap();
    for dir in [damaged, missing] {
        let d = dir.path();
        let before = names(d);
        rotating(d, keep_one.clone())
            .record("test", None, json!({}))
            .unwrap();
        assert_eq!(names(d), before);
        assert_eq!(verify(d).unwrap_err().kind(), ErrorKind::Corruption);
    }
}

#[test]
fn age_rotates_and_removes_files() {
    let day = Duration::from_secs(86_400);
    let by_age = |max_age, keep_age| Rotation {
        max_bytes: None,
        max_age,
        keep_files: None,
        keep_age,
    };
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let rec = |r| rotating(d, r).record("test", None, json!({})).unwrap();
    for _ in 0..3 {
        rec(by_age(Some(day), None));
    }
    assert_eq!(names(d).len(), 1, "younger than the limit");
    rec(by_age(Some(Duration::from_nanos(1)), Some(day)));
    assert_eq!(names(d).len(), 2, "rotated, and kept");
    rec(by_age(None, Some(Duration::from_nanos(1))));
    assert_eq!(
        names(d),
        ["audit.log"],
        "removed, and the current one is not"
    );
    let s = check(d).unwrap();
    assert!(s.broken.is_none(), "{:?}", s.broken);
    assert_eq!(s.first_seq, Some(3));
}

/// A rotation that cannot be done does not keep records from being written.
#[test]
fn a_failed_rotation_does_not_stop_the_log() {
    let dir = log_with(V1.as_bytes());
    let d = dir.path();
    // In the way: not part of this log.
    std::fs::write(file(d, "audit-00000000000000000000.log"), "x\n").unwrap();
    let log = rotating(d, always());
    for _ in 0..2 {
        log.record("test", None, json!({})).unwrap();
    }
    let text = std::fs::read_to_string(AuditLog::path_for(d)).unwrap();
    assert_eq!(text.lines().count(), 8);
    assert_eq!(verify(d).unwrap_err().kind(), ErrorKind::Corruption);
    std::fs::remove_file(file(d, "audit-00000000000000000000.log")).unwrap();
    log.record("test", None, json!({})).unwrap();
    assert_eq!(names(d).len(), 2);
    assert_eq!(verify(d).unwrap(), 10);
}

/// A copy of a directory in which a crash stopped a rotation: what was one
/// file under two names is two files.
#[test]
fn a_copied_unfinished_rotation_is_finished() {
    let dir = log_with(V1.as_bytes());
    let d = dir.path();
    let old = file(d, "audit-00000000000000000000.log");
    std::fs::copy(AuditLog::path_for(d), &old).unwrap();
    AuditLog::open(d)
        .unwrap()
        .record("test", None, json!({}))
        .unwrap();
    assert_eq!(verify(d).unwrap(), 7, "the older copy does not count");
    rotating(d, always())
        .record("test", None, json!({}))
        .unwrap();
    assert_eq!(verify(d).unwrap(), 9);
    assert_eq!(std::fs::read_to_string(old).unwrap().lines().count(), 7);
}

const CHILD_DIR: &str = "STRATADB_AUDIT_DIR";
const CHILD_ROTATES: &str = "STRATADB_AUDIT_ROTATES";
const PER_CHILD: usize = 40;

/// A process writing to the log. A no-op unless started by the test below.
#[test]
fn audit_writer_child() {
    let Ok(dir) = std::env::var(CHILD_DIR) else {
        return;
    };
    let mut log = AuditLog::open(Path::new(&dir)).unwrap();
    if std::env::var(CHILD_ROTATES).is_ok() {
        log = log.with_rotation(Rotation {
            max_bytes: Some(2000),
            ..Rotation::default()
        });
    }
    let pid = std::process::id().to_string();
    for i in 0..PER_CHILD {
        log.record("test", Some((&pid, "acme")), json!({"i": i}))
            .unwrap();
    }
}

#[test]
fn processes_append_while_another_rotates() {
    let dir = tempfile::tempdir().unwrap();
    let children: Vec<_> = [true, true, false, false]
        .into_iter()
        .map(|rotates| {
            let mut c = Command::new(std::env::current_exe().unwrap());
            c.args(["audit_writer_child", "--exact", "--test-threads=1"])
                .env(CHILD_DIR, dir.path());
            if rotates {
                c.env(CHILD_ROTATES, "1");
            }
            c.stdout(std::process::Stdio::null()).spawn().unwrap()
        })
        .collect();
    let pids: Vec<String> = children.iter().map(|c| c.id().to_string()).collect();
    // A reader at the same time sees an intact log at every moment.
    let mut children: Vec<_> = children.into_iter().map(Some).collect();
    while children.iter().any(Option::is_some) {
        let s = check(dir.path()).unwrap();
        assert!(s.broken.is_none(), "{:?}", s.broken);
        assert_eq!(s.torn_bytes, 0);
        for c in &mut children {
            if let Some(status) = c.as_mut().and_then(|c| c.try_wait().unwrap()) {
                assert!(status.success());
                *c = None;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let r = lines(dir.path(), &Filter::default());
    assert!(names(dir.path()).len() > 5);
    for pid in pids {
        let own: Vec<_> = r
            .iter()
            .filter(|r| r["token_id"] == pid.as_str())
            .map(|r| r["details"]["i"].as_u64().unwrap())
            .collect();
        assert_eq!(own, (0..PER_CHILD as u64).collect::<Vec<_>>());
    }
}

fn strata_server(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_strata-server"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn commands_cover_all_files_filter_and_exit_with_a_clear_code() {
    let dir = log_with(V1.as_bytes());
    let d = dir.path();
    rotating(d, always())
        .record("test", Some(("tok", "acme")), json!({}))
        .unwrap();
    let data = d.to_str().unwrap();
    let run = |cmd: &str, args: &[&str]| {
        let o = strata_server(&[&[cmd, "--data-dir", data][..], args].concat());
        let out = String::from_utf8(o.stdout).unwrap();
        let err = String::from_utf8(o.stderr).unwrap();
        (o.status.code().unwrap(), out, err)
    };
    let (code, out, _) = run("audit-verify", &[]);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["result"], "ok");
    assert_eq!((&v["records"], &v["files"]), (&json!(8), &json!(2)));
    assert_eq!((&v["first_seq"], &v["last_seq"]), (&json!(0), &json!(7)));
    assert_eq!(v["torn_tail_bytes"], 0);

    // Lines as stored.
    let (code, all, _) = run("audit-show", &[]);
    assert_eq!(code, 0);
    assert!(all.starts_with(V1), "{all}");
    let seqs = |args: &[&str]| -> Vec<u64> {
        let (code, out, err) = run("audit-show", args);
        assert_eq!(code, 0, "{err}");
        out.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["record"]["seq"].take())
            .map(|s| s.as_u64().unwrap())
            .collect()
    };
    assert_eq!(seqs(&["--tenant", "acme"]), [0, 7]);
    assert_eq!(
        seqs(&["--event", "token_create", "--event", "token_revoke"]),
        [0, 1, 2]
    );
    assert_eq!(
        seqs(&[
            "--since",
            "2026-12-26T18:12:00Z",
            "--until",
            "2026-12-26T18:12:10.861280Z"
        ]),
        [4]
    );
    assert_eq!(
        seqs(&["--until", "2026-12-26T18:13:00Z", "--last", "2"]),
        [4, 5]
    );
    assert_eq!(run("audit-show", &["--since", "yesterday"]).0, 2);

    // A torn tail is reported, and is not a break.
    let path = AuditLog::path_for(d);
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    f.write_all(b"{\"hash\"").unwrap();
    let (code, out, _) = run("audit-verify", &[]);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["torn_tail_bytes"], 7);

    // What follows a break is still shown.
    let old = file(d, "audit-00000000000000000000.log");
    std::fs::write(&old, V1.replace("token_revoke", "token_revok3")).unwrap();
    for cmd in ["audit-verify", "audit-show"] {
        let (code, out, err) = run(cmd, &[]);
        assert_eq!(code, 3, "{err}");
        assert!(err.contains("audit line 3: record hash mismatch"), "{err}");
        let shown = if cmd == "audit-show" { 7 } else { 0 };
        assert_eq!(out.lines().count(), shown, "{out}");
    }
    // Not a data directory: not an intact log.
    let nowhere = d.join("nowhere");
    let o = strata_server(&["audit-verify", "--data-dir", nowhere.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
}

/// The server rotates as configured; the token commands only append.
#[test]
fn the_server_rotates_as_configured_and_the_token_commands_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().join("data");
    let log = AuditLog::open(&d).unwrap();
    // Two records of 600 KB pass the smallest limit that can be configured.
    for _ in 0..2 {
        log.record("test", None, json!({"pad": "x".repeat(600 << 10)}))
            .unwrap();
    }
    let data = d.to_str().unwrap();
    let token = |tenant: &str| {
        let args = ["token", "create", "--data-dir", data, "--tenant", tenant];
        let o = strata_server(&[&args[..], &["--permissions", "query"]].concat());
        assert!(o.status.success());
    };
    token("acme");
    assert_eq!(names(&d), ["audit.log"]);
    let config = dir.path().join("strata.toml");
    std::fs::write(
        &config,
        format!(
            "config_version = 1\ndata_dir = {data:?}\nlisten = \"127.0.0.1:0\"\n\
             [audit]\nrotate_bytes = 1048576\n"
        ),
    )
    .unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_strata-server"))
        .args(["serve", "--config", config.to_str().unwrap()])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while !names(&d).iter().any(|n| n.starts_with("audit-")) || verify(&d).unwrap() < 5 {
        assert!(started.elapsed() < Duration::from_secs(60), "not rotated");
        assert!(server.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(20));
    }
    token("other");
    server.kill().unwrap();
    server.wait().unwrap();
    assert_eq!(
        events(&d),
        [
            "test",
            "test",
            "token_create",
            "audit_rotated",
            "server_start",
            "token_create"
        ]
    );
}
