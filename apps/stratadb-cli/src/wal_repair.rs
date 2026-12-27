//! `strata wal truncate-damaged`: offline repair of a WAL that recovery
//! refuses to truncate because the damage may cover acknowledged records
//! (docs/runbooks/recovery.md).

use std::path::Path;

use serde_json::json;
use stratadb_common::{fsutil, time, Error, ErrorKind, Result};
use stratadb_crypto::{KeyProvider, Keyring};
use stratadb_storage::Manifest;
use stratadb_wal::format::InvalidTail;
use stratadb_wal::Wal;

/// Print what discarding the damaged tail of the last WAL segment would lose
/// and, with `accept_data_loss`, save the tail to `quarantine/` and discard it.
/// The directory is locked throughout, so no server can be using it.
pub fn truncate_damaged(
    data_dir: &Path,
    key: Option<&dyn KeyProvider>,
    accept_data_loss: bool,
) -> Result<()> {
    if !data_dir.join("MANIFEST").is_file() {
        return Err(Error::not_found("no MANIFEST in data directory"));
    }
    // Without the flag nothing is written, not even a missing LOCK file.
    let _lock = if accept_data_loss {
        Some(stratadb_storage::acquire_lock(data_dir)?)
    } else {
        stratadb_storage::acquire_lock_read_only(data_dir)?
    };
    let keys = match key {
        _ if !Keyring::exists(data_dir) => None,
        Some(k) => Keyring::load(data_dir, k)?,
        None => {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "this data directory is encrypted: pass --key-file",
            ))
        }
    };
    let flushed = Manifest::load(data_dir, keys.as_ref())?
        .ok_or_else(|| Error::not_found("no MANIFEST in data directory"))?
        .flushed_through_seq;
    // Damage this command cannot repair (another segment, a gap, a header)
    // is an error here, with the message a normal start would give.
    let Some(tail) = Wal::inspect_tail(&data_dir.join("wal"), keys.as_ref(), flushed)? else {
        println!("{}", json!({"result": "no damage", "discarded": false}));
        return Ok(());
    };
    if tail.kind != InvalidTail::PossiblyDurableDamage {
        println!(
            "{}",
            json!({"result": "not needed", "discarded": false, "segment": tail.segment,
                   "offset": tail.offset, "bytes": tail.bytes,
                   "note": "an un-synced tail left by a crash; the next normal start truncates it"})
        );
        return Ok(());
    }

    let records = tail.records()?;
    for r in &records {
        println!(
            "{}",
            json!({"seq": r.seq, "offset": r.offset, "bytes": r.bytes, "record_type": r.record_type,
                   "also_in_segments": r.seq <= flushed})
        );
    }
    // Records are dense: everything from the damaged one through the last
    // readable one goes, except what a committed segment already holds.
    let last = records.last().map_or(tail.expected_seq, |r| r.seq);
    let first_lost = tail.expected_seq.max(flushed + 1);
    let mut out = json!({
        "result": if accept_data_loss { "discarded" } else { "dry run" },
        "discarded": accept_data_loss,
        "segment": tail.segment,
        "offset": tail.offset,
        "bytes": tail.bytes,
        "reason": tail.reason.to_string(),
        "damaged_seq": tail.expected_seq,
        "readable_records": records.len(),
        "flushed_through_seq": flushed,
        "lost_seqs": (first_lost <= last).then(|| json!({"first": first_lost, "last": last})),
    });
    if accept_data_loss {
        let dir = data_dir.join("quarantine");
        fsutil::create_dir_durable(&dir)?;
        // A killed process may have left the MANIFEST read above or the
        // quarantine/ entry un-synced; the loss reported and the copy rely on them.
        fsutil::fsync_dir(data_dir)?;
        let name = tail.segment.file_name().unwrap_or_default();
        // The copy has no header to tell whether it is encrypted.
        let from = if tail.encrypted {
            stratadb_storage::ENCRYPTED_TAIL
        } else {
            stratadb_storage::PLAINTEXT_TAIL
        };
        let saved = dir.join(format!(
            "{}{from}{}.{}",
            name.to_string_lossy(),
            tail.offset,
            time::now_unix_millis()
        ));
        tail.discard(&saved)?;
        out["saved_to"] = json!(saved);
    } else {
        out["note"] = json!("nothing was changed; --accept-data-loss saves these bytes to quarantine/ and then discards them");
    }
    println!("{out}");
    Ok(())
}
