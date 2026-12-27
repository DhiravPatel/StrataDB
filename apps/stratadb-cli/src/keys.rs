//! `strata keys`: encryption keys of a data directory at rest (ADR-0024,
//! ADR-0070, docs/runbooks/encryption.md).
//!
//! The server's query log is a data directory inside the data directory, with
//! its own KEYRING and data keys. Every command covers both and names them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Subcommand;
use serde_json::{json, Value as J};
use stratadb_common::{Error, ErrorKind, Result};
use stratadb_crypto::{FileKeyProvider, KeyProvider, Keyring};
use stratadb_storage::{
    files_by_key, idempotency, Engine, EngineOptions, FileKey, KeyRewriteReport, KeyedFile,
    OfflineSegments, RotatedKeyring,
};

#[derive(Subcommand)]
pub enum KeysCmd {
    /// Create a new random 256-bit key file (mode 0600; never overwrites).
    Generate {
        #[arg(long)]
        output: PathBuf,
    },
    /// Show whether a data directory is encrypted, with which keys, and how
    /// many files and bytes each data key is still needed for.
    Status {
        #[arg(long)]
        data_dir: PathBuf,
    },
    /// Re-wrap the data keys with a new key-encryption key (no data rewrite).
    /// Keep the old key until backups made with it have expired.
    RotateKek {
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long)]
        new_key_file: PathBuf,
    },
    /// Start a new data key for new files. Older files keep theirs until
    /// compaction rewrites them, or `strata keys rewrite` does.
    RotateDek {
        #[arg(long)]
        data_dir: PathBuf,
    },
    /// Move every file to the newest data key, after `rotate-dek`. Nothing in
    /// the segments changes. Can be interrupted; the next run continues.
    Rewrite {
        #[arg(long)]
        data_dir: PathBuf,
        /// Only report what would be done; writes nothing.
        #[arg(long)]
        dry_run: bool,
        /// Then remove the older data keys that no file needs any more.
        /// Existing backups are not affected: they carry their own.
        #[arg(long)]
        remove_old_keys: bool,
    },
}

/// Said of a query log that has no keys to change.
const NO_KEYRING: &str = "no KEYRING: absent or not encrypted";

/// The data directory and its query log, as output names them.
fn databases(data_dir: &Path) -> [(&'static str, PathBuf); 2] {
    [
        ("data", data_dir.to_path_buf()),
        ("query_log", stratadb_server::query_log::dir(data_dir)),
    ]
}

fn need_key() -> Result<Arc<dyn KeyProvider>> {
    crate::key_provider()
        .ok_or_else(|| Error::invalid_input("this command needs the current key: pass --key-file"))
}

fn require_encrypted(dir: &Path) -> Result<()> {
    if Keyring::exists(dir) {
        Ok(())
    } else {
        Err(Error::invalid_input(
            "the data directory is not encrypted (no KEYRING); open it once with --key-file to enable encryption",
        ))
    }
}

/// `false` (exit code 3): done, but something the output names is left.
pub fn run(cmd: KeysCmd) -> Result<bool> {
    match cmd {
        KeysCmd::Generate { output } => {
            let k = stratadb_crypto::generate_key_file(&output)?;
            println!(
                "{}",
                json!({"key_file": output, "key_id": k.fingerprint(),
                       "note": "store this file outside the data directory and back it up separately; without it encrypted data and backups cannot be read"})
            );
            Ok(true)
        }
        KeysCmd::Status { data_dir } => status(&data_dir),
        KeysCmd::RotateKek {
            data_dir,
            new_key_file,
        } => {
            require_encrypted(&data_dir)?;
            let old = need_key()?;
            let new = FileKeyProvider::new(&new_key_file);
            let (first, all) = rotate(&data_dir, |dirs| {
                stratadb_storage::rotate_key_encryption_key(dirs, old.as_ref(), &new)
            })?;
            println!(
                "{}",
                json!({"rotated": "key-encryption key", "key_id": first.key_id,
                       "databases": all,
                       "note": "use the new key file from now on; keep the old one for older backups"})
            );
            Ok(true)
        }
        KeysCmd::RotateDek { data_dir } => {
            require_encrypted(&data_dir)?;
            let key = need_key()?;
            let (first, all) = rotate(&data_dir, |dirs| {
                stratadb_storage::rotate_data_keys(dirs, key.as_ref())
            })?;
            println!(
                "{}",
                json!({"rotated": "data key", "active_data_key": first.active_data_key,
                       "databases": all,
                       "note": "new files use the new data key; older segments keep theirs until compaction rewrites them, or `strata keys rewrite`"})
            );
            Ok(true)
        }
        KeysCmd::Rewrite {
            data_dir,
            dry_run,
            remove_old_keys,
        } => rewrite(&data_dir, dry_run, remove_old_keys),
    }
}

/// Run `rotation` on both databases; returns what it did to the data directory
/// itself, and the output for each.
fn rotate(
    data_dir: &Path,
    rotation: impl FnOnce(&[&Path]) -> Result<Vec<Option<RotatedKeyring>>>,
) -> Result<(RotatedKeyring, J)> {
    let dbs = databases(data_dir);
    let done = rotation(&dbs.each_ref().map(|(_, d)| d.as_path()))?;
    let mut out = serde_json::Map::new();
    for ((name, _), r) in dbs.iter().zip(&done) {
        let j = match r {
            Some(r) => json!({"rotated": r.rotated, "key_id": r.key_id,
                              "active_data_key": r.active_data_key}),
            None => json!({"rotated": false, "note": NO_KEYRING}),
        };
        out.insert((*name).to_owned(), j);
    }
    let first = done.into_iter().next().flatten();
    let first = first.ok_or_else(|| Error::internal("KEYRING disappeared"))?;
    Ok((first, J::Object(out)))
}

/// Files and bytes of `files`, in total and by kind.
fn count<'a>(files: impl Iterator<Item = &'a KeyedFile>) -> J {
    let (mut n, mut bytes) = (0u64, 0u64);
    let mut kinds = serde_json::Map::new();
    for f in files {
        n += 1;
        bytes += f.bytes;
        let of_kind = kinds.get(f.kind).and_then(J::as_u64).unwrap_or(0);
        kinds.insert(f.kind.to_owned(), json!(of_kind + 1));
    }
    json!({"files": n, "bytes": bytes, "by_kind": kinds})
}

/// The keys of the encrypted directory `dir`, and what needs each.
fn key_status(dir: &Path, key: &dyn KeyProvider) -> Result<J> {
    let ring = Keyring::load(dir, key)?.ok_or_else(|| Error::internal("KEYRING disappeared"))?;
    let files = files_by_key(dir)?;
    let active = ring.active().0;
    let usage: Vec<J> = ring
        .dek_ids()
        .into_iter()
        .map(|id| {
            let mut j = count(files.iter().filter(|f| f.key == FileKey::DataKey(id)));
            j["data_key"] = json!(id);
            j["active"] = json!(id == active);
            j
        })
        .collect();
    let of = |key: FileKey| count(files.iter().filter(|f| f.key == key));
    // Set aside from another database, say: they cannot be read here.
    let missing =
        |f: &&KeyedFile| matches!(f.key, FileKey::DataKey(id) if !ring.dek_ids().contains(&id));
    Ok(
        json!({"encrypted": true, "key_id": ring.kek_id(), "data_keys": ring.dek_ids(),
               "active_data_key": active, "usage": usage,
               "not_encrypted": of(FileKey::Plaintext),
               "key_not_known": of(FileKey::Encrypted),
               "key_missing": count(files.iter().filter(missing)),
               "not_recognized": of(FileKey::Unrecognized)}),
    )
}

fn status(data_dir: &Path) -> Result<bool> {
    if !Keyring::exists(data_dir) {
        println!("{}", json!({"encrypted": false}));
        return Ok(true);
    }
    let key = need_key()?;
    let mut out = key_status(data_dir, key.as_ref())?;
    let log = stratadb_server::query_log::dir(data_dir);
    let mut ok = true;
    out["query_log"] = if Keyring::exists(&log) {
        key_status(&log, key.as_ref()).unwrap_or_else(|e| {
            // The keys of the data directory itself are fine and shown.
            ok = false;
            json!({"encrypted": true, "error": e.kind().as_str(), "message": e.to_string()})
        })
    } else {
        json!({"encrypted": false, "exists": log.join("MANIFEST").exists()})
    };
    println!("{out}");
    Ok(ok)
}

fn options(data_dir: &Path, dir: &Path, key: &Arc<dyn KeyProvider>) -> EngineOptions {
    let mut o = if dir == data_dir {
        EngineOptions::new(dir)
    } else {
        stratadb_server::query_log::engine_options(data_dir)
    };
    o.background = false;
    o.flush_on_close = false;
    // Like every tool: whatever is rewritten keeps the keys the server wants.
    o.idempotency_window = idempotency::MAX_WINDOW;
    o.idempotency_max_keys = idempotency::MAX_KEYS;
    o.encryption = Some(Arc::clone(key));
    o
}

/// Files of `dir` that a rewrite replaces or deletes. Not what is in
/// `quarantine/`: that stays, since it may be the only copy of some events.
fn old_files(dir: &Path, active: u32) -> Result<(Vec<KeyedFile>, Vec<KeyedFile>)> {
    Ok(files_by_key(dir)?
        .into_iter()
        .filter(|f| f.key != FileKey::DataKey(active))
        .partition(|f| f.kind != "quarantine"))
}

/// How many files there are, and the first ones by name.
fn named<'a>(files: impl ExactSizeIterator<Item = &'a PathBuf>) -> J {
    let n = files.len();
    let first: Vec<_> = files.take(crate::MAX_PLAINTEXT_SHOWN).collect();
    json!({"files": n, "first": first})
}

/// Whether opening `dir` failed with `e` because a server was killed during its
/// very first start: the KEYRING is there, and nothing else yet. The rewrite of
/// the database itself does not wait for that.
fn never_started(dir: &Path, e: &Error) -> Result<bool> {
    Ok(e.kind() == ErrorKind::NotFound
        && !dir.join("MANIFEST").exists()
        && files_by_key(dir)?.is_empty())
}

/// Nothing to rewrite. Opening `dir` for it then creates the empty database, as
/// the next start of the server would, and refuses if there are files after all.
fn empty_plan(dir: &Path, key: &dyn KeyProvider) -> Result<KeyRewriteReport> {
    let ring = Keyring::load(dir, key)?.ok_or_else(|| Error::internal("KEYRING disappeared"))?;
    Ok(KeyRewriteReport {
        active_data_key: ring.active().0,
        free_bytes: fs4::available_space(dir)
            .map_err(|e| Error::io(format!("measuring free space at {}", dir.display()), e))?,
        ..Default::default()
    })
}

fn rewrite(data_dir: &Path, dry_run: bool, remove_old_keys: bool) -> Result<bool> {
    require_encrypted(data_dir)?;
    let key = need_key()?;
    let (dbs, without): (Vec<_>, Vec<_>) = databases(data_dir)
        .into_iter()
        .partition(|(_, d)| Keyring::exists(d));
    // Every directory is opened and has the space before anything changes.
    let mut plans = Vec::new();
    for (name, dir) in &dbs {
        let plan = OfflineSegments::open(options(data_dir, dir, &key))
            .and_then(|s| s.key_rewrite_plan())
            .or_else(|e| {
                if *name == "query_log" && never_started(dir, &e)? {
                    empty_plan(dir, key.as_ref())
                } else {
                    Err(e)
                }
            })
            .and_then(|p| {
                if dry_run {
                    Ok(p)
                } else {
                    p.check_space().map(|()| p)
                }
            })
            .map_err(|e| about(name, dir, &e))?;
        plans.push(plan);
    }
    let mut out = json!({"dry_run": dry_run, "databases": {}});
    for (name, _) in without {
        out["databases"][name] = json!({"note": NO_KEYRING});
    }
    let mut complete = true;
    for ((name, dir), plan) in dbs.iter().zip(plans) {
        let (old, quarantined) = old_files(dir, plan.active_data_key)?;
        let bytes: u64 = old.iter().map(|f| f.bytes).sum();
        let mut j = json!({
            "active_data_key": plan.active_data_key,
            "files_to_replace": old.len(),
            "bytes_to_replace": bytes,
            "segments_to_rewrite": plan.segments_to_rewrite,
            "free_bytes": plan.free_bytes,
            "free_bytes_needed": plan.free_bytes_needed,
        });
        if !dry_run {
            let done = rewrite_one(name, options(data_dir, dir, &key))
                .map_err(|e| about(name, dir, &e))?;
            let (left, _) = old_files(dir, done.active_data_key)?;
            j["segments_rewritten"] = json!(done.segments_rewritten);
            j["bytes_rewritten"] = json!(done.bytes_rewritten);
            j["files_left"] = named(left.iter().map(|f| &f.path));
            complete &= left.is_empty();
        }
        if !quarantined.is_empty() {
            j["quarantined"] = json!(quarantined.len());
            j["warning"] = json!(format!(
                "{} file(s) in {} stay as they are, and may need an older data key: check them \
                 (docs/runbooks/recovery.md) and delete them yourself",
                quarantined.len(),
                dir.join("quarantine").display()
            ));
        }
        if remove_old_keys && !dry_run {
            let r = stratadb_storage::remove_unused_data_keys(dir, key.as_ref())
                .map_err(|e| about(name, dir, &e))?;
            complete &= r.kept.is_empty();
            j["data_keys_removed"] = json!(r.removed);
            j["data_keys_kept"] = json!(r.kept);
            if !r.kept.is_empty() {
                j["needed_by"] = named(r.needed_by.iter());
            }
        }
        out["databases"][*name] = j;
    }
    println!("{out}");
    Ok(complete)
}

fn rewrite_one(name: &str, options: EngineOptions) -> Result<KeyRewriteReport> {
    let e = Engine::open(options)?;
    let done = e.rewrite_to_active_key(&mut |r| {
        eprintln!(
            "{}",
            json!({"database": name, "segments_rewritten": r.segments_rewritten,
                   "segments_to_rewrite": r.segments_to_rewrite,
                   "bytes_rewritten": r.bytes_rewritten,
                   "bytes_to_rewrite": r.bytes_to_rewrite})
        );
    })?;
    e.close()?;
    Ok(done)
}

/// `e` with the database it is about. What was done before stays valid, and
/// the next run continues from there.
fn about(name: &str, dir: &Path, e: &Error) -> Error {
    Error::new(e.kind(), format!("{name} ({}): {e}", dir.display()))
}
