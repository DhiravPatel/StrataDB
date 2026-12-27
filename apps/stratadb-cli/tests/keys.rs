//! `strata keys` on a database and its query log, and `strata backup` where it
//! may not write (ADR-0070).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use serde_json::{json, Value as J};
use stratadb_common::TenantId;
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const SECRET: &str = "SSN-078-05-1120";

fn strata(args: &[&str], key: Option<&Path>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_strata"));
    c.args(args).env_remove("STRATADB_KEY_FILE");
    if let Some(k) = key {
        c.arg("--key-file").arg(k);
    }
    c.output().unwrap()
}

/// The one line of output, with the exit code it came with.
fn out(o: &Output) -> (i32, J) {
    let err = String::from_utf8_lossy(&o.stderr);
    let v = serde_json::from_slice(&o.stdout);
    (o.status.code().unwrap(), v.unwrap_or_else(|_| json!(err)))
}

fn ok(o: &Output) -> J {
    let (code, v) = out(o);
    assert_eq!(code, 0, "{v:#}");
    v
}

/// Kind and message of the error a command failed with.
fn failed(o: &Output) -> (String, String) {
    assert_eq!(o.status.code(), Some(1), "{:?}", out(o));
    assert!(o.stdout.is_empty());
    let err = String::from_utf8_lossy(&o.stderr);
    let e: J = serde_json::from_str(err.lines().last().unwrap()).unwrap();
    let text = |k: &str| e[k].as_str().unwrap().to_owned();
    (text("error"), text("message"))
}

struct Db {
    _t: tempfile::TempDir,
    root: PathBuf,
    data: String,
    key: PathBuf,
}

impl Db {
    /// A data directory and its query log, each with two segments and a row
    /// that only the WAL holds.
    fn new() -> Self {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().to_path_buf();
        let key = root.join("k1");
        for k in ["k1", "k2"] {
            stratadb_crypto::generate_key_file(&root.join(k)).unwrap();
        }
        let data = root.join("data").to_str().unwrap().to_owned();
        let db = Self {
            _t: t,
            root,
            data,
            key,
        };
        for o in db.options("k1") {
            let e = Engine::open(o).unwrap();
            let tenant = TenantId::new("t").unwrap();
            for i in 0..3 {
                let mut row = Event::new(tenant.clone(), i, i);
                row.body = Some(Value::from(format!("{SECRET} {i}")));
                e.write_batch(&tenant, vec![row]).unwrap();
                if i < 2 {
                    e.flush().unwrap();
                }
            }
        }
        db
    }

    fn log_dir(&self) -> PathBuf {
        stratadb_server::query_log::dir(Path::new(&self.data))
    }

    fn options(&self, key: &str) -> [EngineOptions; 2] {
        let data = Path::new(&self.data);
        [
            EngineOptions::new(data),
            stratadb_server::query_log::engine_options(data),
        ]
        .map(|mut o| {
            o.background = false;
            o.flush_on_close = false;
            o.wal.durability = Durability::Sync;
            let key = stratadb_crypto::FileKeyProvider::new(self.root.join(key));
            o.encryption = Some(Arc::new(key));
            o
        })
    }

    fn rows(&self, key: &str) -> [usize; 2] {
        self.options(key).map(|o| {
            let e = Engine::open(o).unwrap();
            let t = TenantId::new("t").unwrap();
            e.snapshot(&t).scan_all().unwrap().len()
        })
    }

    fn keys(&self, args: &[&str]) -> Output {
        let args = [&["keys", args[0], "--data-dir", &self.data], &args[1..]].concat();
        strata(&args, Some(&self.key))
    }

    fn status(&self) -> J {
        ok(&self.keys(&["status"]))
    }

    /// Name and content of every file.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut dirs = vec![PathBuf::from(&self.data)];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                } else {
                    out.insert(p.clone(), std::fs::read(&p).unwrap());
                }
            }
        }
        out
    }
}

/// `files` of each data key in a part of `keys status`.
fn files_per_key(status: &J) -> Vec<(u64, u64)> {
    let usage = status["usage"].as_array().unwrap();
    let n = |v: &J| v.as_u64().unwrap();
    usage
        .iter()
        .map(|u| (n(&u["data_key"]), n(&u["files"])))
        .collect()
}

#[test]
fn status_shows_what_each_data_key_is_needed_for() {
    let db = Db::new();
    let s = db.status();
    assert_eq!(s["data_keys"], json!([1]), "{s:#}");
    for part in [&s, &s["query_log"]] {
        let u = &part["usage"][0];
        assert_eq!((&u["data_key"], &u["active"]), (&json!(1), &json!(true)));
        assert_eq!(u["by_kind"]["segments"], 2, "{s:#}");
        assert_eq!(u["by_kind"]["manifest"], 1, "{s:#}");
        assert_eq!(part["not_encrypted"]["files"], 0, "{s:#}");
    }
    let on_disk: u64 = db
        .files()
        .iter()
        .filter(|(p, _)| p.starts_with(db.log_dir()))
        .filter(|(p, _)| !p.ends_with("KEYRING") && !p.ends_with("LOCK"))
        .map(|(_, b)| b.len() as u64)
        .sum();
    assert_eq!(s["query_log"]["usage"][0]["bytes"], on_disk, "{s:#}");

    // A query log under another key does not hide the rest.
    let ring = db.log_dir().join("KEYRING");
    std::fs::remove_file(&ring).unwrap();
    let k2 = stratadb_crypto::FileKeyProvider::new(db.root.join("k2"));
    stratadb_crypto::Keyring::create(&db.log_dir(), &k2).unwrap();
    let (code, s) = out(&db.keys(&["status"]));
    assert_eq!((code, &s["active_data_key"]), (3, &json!(1)), "{s:#}");
    assert_eq!(s["query_log"]["error"], "permission_denied", "{s:#}");
    // And one in the clear is said to be.
    std::fs::remove_file(&ring).unwrap();
    let s = db.status();
    assert_eq!(s["query_log"], json!({"encrypted": false, "exists": true}));
}

/// Both databases get a new data key. A rotation that fails at the second
/// leaves both usable, says so, and the next one finishes it.
#[test]
fn rotate_dek_covers_the_query_log_and_finishes_what_stopped() {
    use std::os::unix::fs::PermissionsExt;
    let db = Db::new();
    let log_dir = db.log_dir();
    let mode = |m| std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    let failed_at_second = db.keys(&["rotate-dek"]);
    mode(0o700);
    let (kind, message) = failed(&failed_at_second);
    assert_eq!(kind, "io", "{message}");
    assert!(message.contains("query_log"), "{message}");
    assert!(message.contains("repeat the same command"), "{message}");
    let active = |s: &J| {
        let of = |s: &J| s["active_data_key"].as_u64().unwrap();
        (of(s), of(&s["query_log"]))
    };
    assert_eq!(active(&db.status()), (2, 1));

    let r = ok(&db.keys(&["rotate-dek"]));
    assert_eq!(
        (&r["rotated"], &r["active_data_key"]),
        (&json!("data key"), &json!(2))
    );
    assert_eq!(r["databases"]["data"]["rotated"], false, "{r:#}");
    assert_eq!(r["databases"]["query_log"]["rotated"], true, "{r:#}");
    assert_eq!(active(&db.status()), (2, 2));
    assert_eq!(db.rows("k1"), [3, 3]);

    let r = ok(&db.keys(&["rotate-dek"]));
    assert_eq!(r["databases"]["query_log"]["active_data_key"], 3, "{r:#}");
    assert_eq!(active(&db.status()), (3, 3));
    assert_eq!(db.rows("k1"), [3, 3]);

    let k2 = db.root.join("k2");
    let r = ok(&db.keys(&["rotate-kek", "--new-key-file", k2.to_str().unwrap()]));
    assert_eq!(r["key_id"], r["databases"]["query_log"]["key_id"], "{r:#}");
    assert_eq!(r["databases"]["data"]["rotated"], true, "{r:#}");
    assert_eq!(db.rows("k2"), [3, 3]);
}

#[test]
fn rewrite_moves_both_databases_and_removes_the_old_key() {
    let db = Db::new();
    let nothing = json!({"encrypted": false});
    let plain = db.root.join("plain");
    drop(Engine::open(EngineOptions::new(&plain)).unwrap());
    let args = ["keys", "rewrite", "--data-dir", plain.to_str().unwrap()];
    assert_eq!(failed(&strata(&args, Some(&db.key))).0, "invalid_input");
    let args = ["keys", "status", "--data-dir", plain.to_str().unwrap()];
    assert_eq!(ok(&strata(&args, Some(&db.key))), nothing);

    ok(&db.keys(&["rotate-dek"]));
    assert_eq!(files_per_key(&db.status())[1], (2, 0));

    let before = db.files();
    let r = ok(&db.keys(&["rewrite", "--dry-run", "--remove-old-keys"]));
    assert!(db.files() == before, "a dry run changed files");
    for name in ["data", "query_log"] {
        let d = &r["databases"][name];
        assert_eq!(d["segments_to_rewrite"], 2, "{r:#}");
        assert!(d["files_to_replace"].as_u64().unwrap() >= 4, "{r:#}");
        assert!(d["free_bytes_needed"].as_u64().unwrap() > 0, "{r:#}");
        assert!(d.get("segments_rewritten").is_none(), "{r:#}");
    }

    // Without the option, the old key stays.
    let o = db.keys(&["rewrite"]);
    let r = ok(&o);
    assert_eq!(r["databases"]["data"]["segments_rewritten"], 2, "{r:#}");
    let left = &r["databases"]["query_log"]["files_left"];
    assert_eq!(*left, json!({"files": 0, "first": []}), "{r:#}");
    let progress = String::from_utf8_lossy(&o.stderr);
    assert!(progress.contains(r#""database":"query_log""#), "{progress}");
    let s = db.status();
    assert_eq!(s["data_keys"], json!([1, 2]), "{s:#}");
    assert_eq!(files_per_key(&s)[0], (1, 0), "{s:#}");
    assert_eq!(files_per_key(&s["query_log"])[0], (1, 0), "{s:#}");

    // A file set aside keeps it, and is named; the query log's own key goes.
    let old = |(p, _): &(&PathBuf, &Vec<u8>)| {
        p.starts_with(Path::new(&db.data).join("segments")) && p.extension().unwrap() == "sseg"
    };
    let aside = Path::new(&db.data).join("quarantine/t-seg-1.sseg");
    std::fs::create_dir(aside.parent().unwrap()).unwrap();
    std::fs::write(&aside, before.iter().find(old).unwrap().1).unwrap();
    let (code, r) = out(&db.keys(&["rewrite", "--remove-old-keys"]));
    assert_eq!(code, 3, "{r:#}");
    let d = &r["databases"]["data"];
    assert_eq!(d["data_keys_kept"], json!([1]), "{r:#}");
    assert_eq!(d["needed_by"], json!({"files": 1, "first": [&aside]}));
    assert!(d["warning"].as_str().unwrap().contains("quarantine"));
    assert_eq!(r["databases"]["query_log"]["data_keys_removed"], json!([1]));
    std::fs::remove_file(&aside).unwrap();
    let r = ok(&db.keys(&["rewrite", "--remove-old-keys"]));
    assert_eq!(r["databases"]["data"]["data_keys_removed"], json!([1]));
    assert_eq!(db.status()["data_keys"], json!([2]));
    // A file that needs a key which is not there is not passed over.
    std::fs::write(&aside, before.iter().find(old).unwrap().1).unwrap();
    assert_eq!(db.status()["key_missing"]["by_kind"]["quarantine"], 1);
    std::fs::remove_file(&aside).unwrap();
    assert_eq!(db.rows("k1"), [3, 3]);

    // Without a query log, that is said.
    std::fs::remove_dir_all(db.log_dir()).unwrap();
    for args in [&["rotate-dek"][..], &["rewrite", "--dry-run"], &["rewrite"]] {
        let r = ok(&db.keys(args));
        let note = r["databases"]["query_log"]["note"].as_str().unwrap();
        assert!(note.contains("absent"), "{args:?}: {r:#}");
        assert!(r["databases"]["data"]["active_data_key"] == 3, "{r:#}");
    }
}

/// Every command needs the databases at rest, and finds that out before it
/// changes the first of them.
#[test]
fn a_database_in_use_stops_the_commands() {
    let db = Db::new();
    let before = db.files();
    let lock = stratadb_storage::acquire_lock(&db.log_dir()).unwrap();
    let k2 = db.root.join("k2");
    for args in [
        &["rotate-dek"][..],
        &["rotate-kek", "--new-key-file", k2.to_str().unwrap()],
        &["rewrite"],
    ] {
        let (kind, message) = failed(&db.keys(args));
        assert_eq!(kind, "unavailable", "{args:?}: {message}");
    }
    drop(lock);
    let changed = db.files() != before;
    assert!(!changed, "something was changed");
}

/// A server killed during its very first start leaves a query log with a
/// KEYRING and nothing else. That does not keep the database from a new key,
/// and the query log is as good as new afterwards.
#[test]
fn rewrite_goes_past_a_query_log_that_was_never_started() {
    let db = Db::new();
    let log = db.log_dir();
    for f in ["wal", "segments"] {
        std::fs::remove_dir_all(log.join(f)).unwrap();
    }
    let manifest = std::fs::read(log.join("MANIFEST")).unwrap();
    std::fs::remove_file(log.join("MANIFEST")).unwrap();
    ok(&db.keys(&["rotate-dek"]));
    ok(&db.keys(&["rotate-dek"]));
    let before = db.files();
    let r = ok(&db.keys(&["rewrite", "--dry-run"]));
    assert!(db.files() == before, "a dry run changed files");
    assert_eq!(r["databases"]["query_log"]["segments_to_rewrite"], 0);

    // With a file in it, it is damaged, not new. And neither is the database.
    let stray = log.join("wal/1");
    std::fs::create_dir(log.join("wal")).unwrap();
    std::fs::write(&stray, manifest).unwrap();
    let (kind, message) = failed(&db.keys(&["rewrite"]));
    assert_eq!(kind, "not_found", "{message}");
    assert!(message.contains("query_log"), "{message}");
    std::fs::remove_file(&stray).unwrap();
    assert!(db.files() == before, "a refused rewrite changed files");
    let main = Path::new(&db.data).join("MANIFEST");
    std::fs::rename(&main, db.root.join("away")).unwrap();
    assert_eq!(failed(&db.keys(&["rewrite"])).0, "not_found");
    std::fs::rename(db.root.join("away"), &main).unwrap();

    let r = ok(&db.keys(&["rewrite", "--remove-old-keys"]));
    assert_eq!(r["databases"]["data"]["segments_rewritten"], 2, "{r:#}");
    let s = db.status();
    for part in [&s, &s["query_log"]] {
        assert_eq!(part["data_keys"], json!([part["active_data_key"]]));
        assert_eq!(part["usage"][0]["by_kind"]["manifest"], 1, "{s:#}");
    }
    assert_eq!(db.rows("k1"), [3, 0]);
}

#[test]
fn backup_verify_says_what_it_did_not_check() {
    let db = Db::new();
    let bk = db.root.join("bk");
    let bk = bk.to_str().unwrap();
    let args = ["backup", "create", "--data-dir", &db.data, "--output", bk];
    ok(&strata(&args, Some(&db.key)));
    let verify = |extra: &[&str], key: Option<&Path>| {
        strata(&[&["backup", "verify", bk], extra].concat(), key)
    };
    let not_checked = |v: &J| v["not_checked"].to_string();
    let v = ok(&verify(&[], Some(&db.key)));
    assert_eq!((&v["result"], &v["rows"]), (&json!("ok"), &json!(3)));
    assert_eq!(v["contents_checked"], true, "{v:#}");
    assert!(not_checked(&v).contains("statistics"), "{v:#}");
    assert!(!not_checked(&v).contains("decrypt"), "{v:#}");

    let (kind, message) = failed(&verify(&[], None));
    assert_eq!(kind, "permission_denied");
    assert!(message.contains("--without-key"), "{message}");
    for key in [None, Some(db.key.as_path())] {
        let v = ok(&verify(&["--without-key"], key));
        assert_ne!(v["result"], "ok", "{v:#}");
        assert_eq!(v["contents_checked"], false, "{v:#}");
        assert!(not_checked(&v).contains("decrypt"), "{v:#}");
    }
    let segments = Path::new(bk).join("segments/t");
    let first = std::fs::read_dir(segments).unwrap().next().unwrap();
    std::fs::write(first.unwrap().path(), "damaged").unwrap();
    assert_eq!(failed(&verify(&["--without-key"], None)).0, "corruption");
}

/// A refused destination is refused before the data directory is opened, which
/// would create it, and with a key turn encryption on for good.
#[test]
fn a_refused_backup_destination_changes_nothing() {
    let db = Db::new();
    let plain = db.root.join("plain");
    drop(Engine::open(EngineOptions::new(&plain)).unwrap());
    let plain = plain.to_str().unwrap();
    let list = |d: &str| {
        let mut names: Vec<_> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = list(plain);
    let inside = format!("{plain}/backups/b1");
    let dot = format!("{}/new/.", db.root.display());
    for to in [&inside, &dot] {
        for args in [
            ["backup", "create", "--data-dir", plain, "--output", to],
            [
                "upgrade",
                "--data-dir",
                plain,
                "--backup-to",
                to,
                "--skip-backup",
            ],
            [
                "upgrade",
                "--data-dir",
                plain,
                "--backup-to",
                to,
                "--dry-run",
            ],
        ] {
            assert_eq!(failed(&strata(&args, Some(&db.key))).0, "invalid_input");
            assert_eq!(list(plain), before, "{args:?}");
        }
    }
    let bk = db.root.join("bk");
    let bk = bk.to_str().unwrap();
    ok(&strata(
        &["backup", "create", "--data-dir", plain, "--output", bk],
        None,
    ));
    let target = format!("{bk}/restored");
    let args = ["backup", "restore", bk, "--data-dir", &target];
    let (kind, message) = failed(&strata(&args, None));
    assert_eq!(kind, "invalid_input");
    assert!(message.contains("is inside the backup"), "{message}");
    ok(&strata(&["backup", "verify", bk], None));
}
