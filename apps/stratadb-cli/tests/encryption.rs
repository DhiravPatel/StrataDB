//! Encryption-at-rest operator workflow through the `strata` binary (ADR-0024).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};

const SECRET: &str = "SSN-078-05-1120";

fn strata(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_strata"))
        .args(args)
        .env_remove("STRATADB_KEY_FILE")
        .output()
        .unwrap()
}

fn ok(o: &Output) -> serde_json::Value {
    assert!(
        o.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    let s = String::from_utf8_lossy(&o.stdout);
    serde_json::from_str(s.trim().lines().last().unwrap_or("null"))
        .unwrap_or(serde_json::Value::Null)
}

fn err_kind(o: &Output) -> String {
    assert!(
        !o.status.success(),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    let e: serde_json::Value = serde_json::from_str(
        String::from_utf8_lossy(&o.stderr)
            .trim()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    e["error"].as_str().unwrap().to_owned()
}

fn contains_secret(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if std::fs::read(&p)
                .unwrap()
                .windows(SECRET.len())
                .any(|w| w == SECRET.as_bytes())
            {
                return true;
            }
        }
    }
    false
}

#[test]
fn encrypted_workflow() {
    let t = tempfile::tempdir().unwrap();
    let p = |n: &str| t.path().join(n).to_str().unwrap().to_owned();
    // Keys: created 0600, never overwritten.
    ok(&strata(&["keys", "generate", "--output", &p("k1")]));
    ok(&strata(&["keys", "generate", "--output", &p("k2")]));
    assert!(!strata(&["keys", "generate", "--output", &p("k1")])
        .status
        .success());
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(p("k1")).unwrap().permissions().mode();
        assert_eq!(m & 0o777, 0o600);
    }
    let mut f = std::fs::File::create(p("in.ndjson")).unwrap();
    for i in 0..30 {
        writeln!(
            f,
            r#"{{"service":"hr","body":"{SECRET} record {i}","event_id":"e{i}"}}"#
        )
        .unwrap();
    }
    drop(f);

    let d = p("data");
    ok(&strata(&["init", "--data-dir", &d, "--key-file", &p("k1")]));
    ok(&strata(&[
        "ingest",
        "--data-dir",
        &d,
        "--tenant",
        "t",
        "--file",
        &p("in.ndjson"),
        "--key-file",
        &p("k1"),
    ]));
    assert!(
        !contains_secret(Path::new(&d)),
        "plaintext found in data dir"
    );
    let q = |key: Option<&str>| {
        let mut a = vec![
            "query",
            "--data-dir",
            &d,
            "--tenant",
            "t",
            "SELECT count(*) AS n FROM logs",
        ];
        if let Some(k) = key {
            a.extend(["--key-file", k]);
        }
        strata(&a)
    };
    assert_eq!(ok(&q(Some(&p("k1"))))["n"], 30);
    assert_eq!(err_kind(&q(None)), "permission_denied");
    assert_eq!(err_kind(&q(Some(&p("k2")))), "permission_denied");

    // doctor: warns without the key, verifies everything with it.
    let doc = |key: Option<&str>| {
        let mut a = vec!["doctor", "--data-dir", &d];
        if let Some(k) = key {
            a.extend(["--key-file", k]);
        }
        let o = strata(&a);
        serde_json::from_slice::<serde_json::Value>(&o.stdout).unwrap()
    };
    let without = doc(None);
    assert!(without.to_string().contains("pass --key-file"), "{without}");
    let with = doc(Some(&p("k1")));
    let checks = with["checks"].as_array().unwrap();
    let get = |n: &str| checks.iter().find(|c| c["check"] == n).cloned().unwrap();
    assert_eq!(get("encryption")["status"], "ok", "{with}");
    assert_eq!(get("manifest")["status"], "ok", "{with}");
    assert_eq!(get("segments")["status"], "ok", "{with}");

    // Rotation: new data key, then a new key-encryption key.
    let s = ok(&strata(&[
        "keys",
        "status",
        "--data-dir",
        &d,
        "--key-file",
        &p("k1"),
    ]));
    assert_eq!(s["active_data_key"], 1);
    ok(&strata(&[
        "keys",
        "rotate-dek",
        "--data-dir",
        &d,
        "--key-file",
        &p("k1"),
    ]));
    ok(&strata(&[
        "keys",
        "rotate-kek",
        "--data-dir",
        &d,
        "--key-file",
        &p("k1"),
        "--new-key-file",
        &p("k2"),
    ]));
    assert_eq!(err_kind(&q(Some(&p("k1")))), "permission_denied");
    assert_eq!(ok(&q(Some(&p("k2"))))["n"], 30);
    let s = ok(&strata(&[
        "keys",
        "status",
        "--data-dir",
        &d,
        "--key-file",
        &p("k2"),
    ]));
    assert_eq!(s["active_data_key"], 2);
    assert_eq!(s["data_keys"], serde_json::json!([1, 2]));

    // Backups stay encrypted; verify/restore need the key.
    ok(&strata(&[
        "backup",
        "create",
        "--data-dir",
        &d,
        "--output",
        &p("bk"),
        "--key-file",
        &p("k2"),
    ]));
    assert!(!contains_secret(Path::new(&p("bk"))));
    assert_eq!(
        err_kind(&strata(&["backup", "verify", &p("bk")])),
        "permission_denied"
    );
    ok(&strata(&[
        "backup",
        "verify",
        &p("bk"),
        "--key-file",
        &p("k2"),
    ]));
    ok(&strata(&[
        "backup",
        "restore",
        &p("bk"),
        "--data-dir",
        &p("restored"),
        "--key-file",
        &p("k2"),
    ]));
    let o = strata(&[
        "query",
        "--data-dir",
        &p("restored"),
        "--tenant",
        "t",
        "--key-file",
        &p("k2"),
        "SELECT count(*) AS n FROM logs",
    ]);
    assert_eq!(ok(&o)["n"], 30);
    // Rotating on an unencrypted directory is refused.
    ok(&strata(&["init", "--data-dir", &p("plain")]));
    assert!(!strata(&[
        "keys",
        "rotate-dek",
        "--data-dir",
        &p("plain"),
        "--key-file",
        &p("k1")
    ])
    .status
    .success());
}

/// A key pair, 30 rows holding `SECRET`, and `<dir>/data` ingested with
/// `key` (plaintext without one).
fn ingested(dir: &Path, key: Option<&str>) {
    let p = |n: &str| dir.join(n).to_str().unwrap().to_owned();
    for k in ["k1", "k2"] {
        ok(&strata(&["keys", "generate", "--output", &p(k)]));
    }
    let lines: String = (0..30)
        .map(|i| format!("{{\"body\":\"{SECRET} record {i}\"}}\n"))
        .collect();
    std::fs::write(p("in.ndjson"), lines).unwrap();
    ok(&with_key(
        &[
            "ingest",
            "--data-dir",
            &p("data"),
            "--tenant",
            "t",
            "--file",
            &p("in.ndjson"),
        ],
        key,
    ));
}

fn with_key(args: &[&str], key: Option<&str>) -> Output {
    let mut a = args.to_vec();
    if let Some(k) = key {
        a.extend(["--key-file", k]);
    }
    strata(&a)
}

/// `segments list` and `retention inspect` read the MANIFEST directly: they
/// need the key of an encrypted directory, and work with it.
#[test]
fn manifest_listings_use_the_key() {
    let t = tempfile::tempdir().unwrap();
    let p = |n: &str| t.path().join(n).to_str().unwrap().to_owned();
    let (d, k1, k2) = (p("data"), p("k1"), p("k2"));
    ingested(t.path(), Some(&k1));
    ok(&with_key(
        &[
            "retention",
            "set",
            "--data-dir",
            &d,
            "--tenant",
            "t",
            "--max-age-days",
            "30",
        ],
        Some(&k1),
    ));
    let list = ["segments", "list", "--data-dir", &d];
    let inspect = ["retention", "inspect", "--data-dir", &d];
    let s = ok(&with_key(&list, Some(&k1)));
    assert_eq!((&s["tenant"], &s["rows"]), (&"t".into(), &30.into()), "{s}");
    let r = ok(&with_key(&inspect, Some(&k1)));
    assert_eq!(r["tenant"], "t", "{r}");
    assert_eq!(r["max_age_ms"], 30 * 86_400_000i64, "{r}");
    // The environment variable is the same setting.
    let o = Command::new(env!("CARGO_BIN_EXE_strata"))
        .args(list)
        .env("STRATADB_KEY_FILE", &k1)
        .output()
        .unwrap();
    assert_eq!(ok(&o)["rows"], 30);
    // Still refused, printing nothing, without the key or with another one.
    for args in [&list, &inspect] {
        for key in [None, Some(k2.as_str())] {
            let o = with_key(args, key);
            assert_eq!(err_kind(&o), "permission_denied", "{args:?} {key:?}");
            assert!(o.stdout.is_empty(), "{args:?} {key:?}");
        }
    }
}

/// `upgrade --backup-to` verifies the backup it took with the same key, on a
/// directory that is encrypted already.
#[test]
fn upgrade_of_an_encrypted_directory_with_backup() {
    let t = tempfile::tempdir().unwrap();
    let p = |n: &str| t.path().join(n).to_str().unwrap().to_owned();
    let (d, k1, bk) = (p("data"), p("k1"), p("bk"));
    ingested(t.path(), Some(&k1));
    let upgrade = ["upgrade", "--data-dir", &d, "--backup-to", &bk];
    // Without the key nothing is opened, so no backup is left behind.
    assert_eq!(err_kind(&strata(&upgrade)), "permission_denied");
    assert!(!Path::new(&bk).exists());

    let u = ok(&with_key(&upgrade, Some(&k1)));
    assert_eq!(u["backup"]["verified"], true, "{u}");
    assert_eq!(u["segments_upgraded"], 0, "{u}");
    assert!(!contains_secret(Path::new(&bk)));
    let verify = ["backup", "verify", &bk];
    assert_eq!(err_kind(&strata(&verify)), "permission_denied");
    assert_eq!(ok(&with_key(&verify, Some(&k1)))["rows"], 30);
}

/// The documented way to encrypt an existing database
/// (docs/runbooks/encryption.md): `upgrade` with a key and a backup.
#[test]
fn plaintext_to_encrypted_upgrade_with_backup() {
    let t = tempfile::tempdir().unwrap();
    let p = |n: &str| t.path().join(n).to_str().unwrap().to_owned();
    let (d, k1, bk) = (p("data"), p("k1"), p("bk"));
    ingested(t.path(), None);
    let segments = Path::new(&d).join("segments");
    assert!(contains_secret(&segments));
    // Listing with a key leaves a plaintext directory as it is.
    let list = ["segments", "list", "--data-dir", &d];
    assert_eq!(ok(&with_key(&list, Some(&k1)))["rows"], 30);
    assert!(!Path::new(&d).join("KEYRING").exists());

    let u = ok(&with_key(
        &["upgrade", "--data-dir", &d, "--backup-to", &bk],
        Some(&k1),
    ));
    assert_eq!(u["backup"]["verified"], true, "{u}");
    assert_eq!(u["segments_upgraded"], 1, "{u}");
    // Nothing is left in the clear, the WAL included, without another write.
    assert!(!contains_secret(Path::new(&d)), "plaintext left");
    assert_eq!(u["encryption"], "on", "{u}");
    assert_eq!(u["wal_segments_removed"], 1, "{u}");
    assert_eq!(u["plaintext_files"], 0, "{u}");
    assert!(u["warning"].is_null(), "{u}");
    assert_eq!(err_kind(&strata(&list)), "permission_denied");
    assert_eq!(ok(&with_key(&list, Some(&k1)))["rows"], 30);

    // The backup needs the key, restores, and holds the segments as they
    // were before the upgrade: still plaintext.
    assert!(contains_secret(Path::new(&bk)));
    assert_eq!(
        err_kind(&strata(&["backup", "verify", &bk])),
        "permission_denied"
    );
    let restored = p("restored");
    ok(&with_key(
        &["backup", "restore", &bk, "--data-dir", &restored],
        Some(&k1),
    ));
    for dir in [&d, &restored] {
        let q = [
            "query",
            "--data-dir",
            dir,
            "--tenant",
            "t",
            "SELECT count(*) AS n FROM logs",
        ];
        assert_eq!(ok(&with_key(&q, Some(&k1)))["n"], 30, "{dir}");
    }
}

/// The query log (statements, tenants, users) is an engine directory of its
/// own and is encrypted too. What cannot be removed safely is named, and
/// `doctor` keeps naming it.
#[test]
fn upgrade_encrypts_the_query_log_and_names_what_stays() {
    let t = tempfile::tempdir().unwrap();
    let p = |n: &str| t.path().join(n).to_str().unwrap().to_owned();
    let (d, k1) = (p("data"), p("k1"));
    ingested(t.path(), None);
    let mut log = stratadb_server::query_log::engine_options(Path::new(&d));
    log.background = false;
    log.flush_on_close = false; // rows stay in its WAL, as after a kill
    let log_dir = log.data_dir.clone();
    let e = stratadb_storage::Engine::open(log).unwrap();
    let tenant = stratadb_common::TenantId::new("t").unwrap();
    for flush in [true, false] {
        let mut row = stratadb_schema::Event::new(tenant.clone(), 1, 1);
        row.body = Some(SECRET.into());
        e.write_batch(&tenant, vec![row]).unwrap();
        if flush {
            e.flush().unwrap();
        }
    }
    drop(e);
    let kept = Path::new(&d).join("quarantine").join("t-seg-1.sseg");
    std::fs::create_dir(kept.parent().unwrap()).unwrap();
    std::fs::write(&kept, SECRET).unwrap();

    let upgrade = ["upgrade", "--data-dir", &d, "--skip-backup"];
    let o = with_key(&upgrade, Some(&k1));
    assert_eq!(o.status.code(), Some(3), "completed with problems");
    let u: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(u["query_log_segments_upgraded"], 1, "{u}");
    assert!(!contains_secret(&log_dir), "plaintext in the query log");
    assert_eq!(u["plaintext_files"], 1, "{u}");
    let named = kept.to_str().unwrap();
    assert!(u["warning"].as_str().unwrap().contains(named), "{u}");
    assert!(kept.exists(), "may be the only copy");

    // `[encryption] key_file` of the server's configuration serves as the key.
    let config = p("strata.toml");
    std::fs::write(
        &config,
        format!("config_version = 1\ndata_dir = \"{d}\"\n[encryption]\nkey_file = \"{k1}\"\n"),
    )
    .unwrap();
    let doctor = || {
        let o = strata(&["doctor", "--data-dir", &d, "--config", &config]);
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        let get = |n: &str| {
            let checks = v["checks"].as_array().unwrap();
            let c = checks.iter().find(|c| c["check"] == n).unwrap();
            (c["status"].as_str().unwrap().to_owned(), c.to_string())
        };
        (get("encryption"), get("segments"))
    };
    let (encryption, segments) = doctor();
    assert_eq!(encryption.0, "warn", "{}", encryption.1);
    assert!(encryption.1.contains(named), "{}", encryption.1);
    assert_eq!(segments.0, "ok", "{}", segments.1);

    std::fs::remove_file(&kept).unwrap();
    let u = ok(&with_key(&upgrade, Some(&k1)));
    assert_eq!(u["plaintext_files"], 0, "{u}");
    assert_eq!(doctor().0 .0, "ok");
}

/// The query log has a keyring of its own under the same key: after a rotation
/// everything opens with the new key. One stopped between the two keyrings is
/// finished by repeating it.
#[test]
fn rotating_the_key_covers_the_query_log() {
    let t = tempfile::tempdir().unwrap();
    let p = |n: &str| t.path().join(n).to_str().unwrap().to_owned();
    let d = p("data");
    ingested(t.path(), Some(&p("k1")));
    let open_log = |k: &str| {
        let mut o = stratadb_server::query_log::engine_options(Path::new(&d));
        o.background = false;
        o.encryption = Some(std::sync::Arc::new(stratadb_crypto::FileKeyProvider::new(
            p(k),
        )));
        stratadb_storage::Engine::open(o).unwrap()
    };
    let tenant = stratadb_common::TenantId::new("t").unwrap();
    let e = open_log("k1");
    let row = stratadb_schema::Event::new(tenant.clone(), 1, 1);
    e.write_batch(&tenant, vec![row]).unwrap();
    drop(e);

    let ring = stratadb_server::query_log::dir(Path::new(&d)).join("KEYRING");
    let under_k1 = std::fs::read(&ring).unwrap();
    let rotate = || {
        let to = ["--new-key-file", &p("k2")];
        with_key(
            &[&["keys", "rotate-kek", "--data-dir", &d][..], &to].concat(),
            Some(&p("k1")),
        )
    };
    let upgrade = || {
        with_key(
            &["upgrade", "--data-dir", &d, "--skip-backup"],
            Some(&p("k2")),
        )
    };
    ok(&rotate());
    ok(&upgrade());

    std::fs::write(&ring, under_k1).unwrap();
    assert_eq!(err_kind(&upgrade()), "permission_denied");
    ok(&rotate());
    ok(&upgrade());
    assert_eq!(err_kind(&rotate()), "invalid_input", "nothing left to do");
    let rows = open_log("k2").snapshot(&tenant).scan_all().unwrap();
    assert_eq!(rows.len(), 1);
}

/// A backup destination that is refused stops the upgrade before the key turns
/// encryption on: that cannot be undone, and there is no backup to go back to.
#[test]
fn a_refused_backup_destination_does_not_turn_encryption_on() {
    let t = tempfile::tempdir().unwrap();
    let p = |n: &str| t.path().join(n).to_str().unwrap().to_owned();
    ingested(t.path(), None);
    std::fs::create_dir(p("used")).unwrap();
    std::fs::write(t.path().join("used").join("file"), "x").unwrap();
    for (dest, why) in [("used", "already_exists"), ("new.tmp", "invalid_input")] {
        let args = ["upgrade", "--data-dir", &p("data"), "--backup-to", &p(dest)];
        assert_eq!(err_kind(&with_key(&args, Some(&p("k1")))), why);
        assert!(!t.path().join("data").join("KEYRING").exists(), "{dest}");
    }
}

/// A key set for another directory (`STRATADB_KEY_FILE`) does not turn
/// encryption on for a plaintext one that is only read.
#[test]
fn reading_with_a_key_does_not_turn_encryption_on() {
    let t = tempfile::tempdir().unwrap();
    let p = |n: &str| t.path().join(n).to_str().unwrap().to_owned();
    let (d, k1, out) = (p("data"), p("k1"), p("out.ndjson"));
    ingested(t.path(), None);
    let query = "SELECT count(*) AS n FROM logs";
    let at = ["--data-dir", &d, "--tenant", "t"];
    let n = ok(&with_key(
        &[&["query"][..], &at, &[query]].concat(),
        Some(&k1),
    ));
    assert_eq!(n["n"], 30);
    ok(&with_key(&["status", "--data-dir", &d], Some(&k1)));
    ok(&with_key(&[&["shell"][..], &at].concat(), Some(&k1)));
    ok(&with_key(
        &[&["export"][..], &at, &["--output", &out]].concat(),
        Some(&k1),
    ));
    assert!(!Path::new(&d).join("KEYRING").exists());
    // Writing does, as the help of --key-file says.
    let input = p("in.ndjson");
    ok(&with_key(
        &[&["ingest"][..], &at, &["--file", &input]].concat(),
        Some(&k1),
    ));
    assert!(Path::new(&d).join("KEYRING").exists());
}
