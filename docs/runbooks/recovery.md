# Runbook: startup recovery and corruption

Recovery runs automatically on every open (`strata status --data-dir D` shows the report).

**First step for any incident:** `strata doctor --data-dir D` — read-only (never runs
recovery, never modifies files, prints no secrets). It checks formats, permissions,
lock, disk reserve, manifest, every segment (full verify + Bloom decode), WAL
(torn tail vs mid-log corruption), unreferenced/quarantined files, clock skew,
token-store mode and the audit chain; with `--config` also TLS expiry and
backup age, with `--deep` index false negatives; plus the open-file limit and
memory budget. Non-zero exit if any check fails. See docs/operations/doctor.md.

| Symptom (error) | Meaning | Action |
|-----------------|---------|--------|
| `unavailable: data directory … is in use` | another process holds `LOCK` | stop the other process; never delete `LOCK` while it runs |
| report `wal_truncated_bytes > 0` | torn WAL tail from a crash was discarded (unacknowledged data only) | none; investigate if frequent |
| `corruption: … followed by valid frames written after it was synced; refusing to truncate` | damage in the middle of the last WAL segment | see [Damaged WAL tail](#damaged-wal-tail) |
| `corruption: … in a non-final WAL segment` / `WAL gap` | WAL damaged or segments deleted | restore from backup |
| `corruption: MANIFEST …` | manifest damaged | restore from backup (do not hand-edit) |
| `MANIFEST is missing but WAL or segment files exist` | manifest deleted | restore from backup; StrataDB refuses to reinitialize over data |
| `segment referenced by the manifest is missing` / `does not match its manifest entry` | segment deleted/replaced | restore from backup |
| report `segments_quarantined > 0` | unreferenced segment moved to `quarantine/` | inspect; delete manually only if proven redundant (it stays plaintext if it was: [encryption.md](encryption.md)) |
| `engine is in failed state` | WAL/manifest I/O failed (e.g. disk full) | free space / fix disk, restart; recovery re-establishes the durable state |

Always copy the whole data directory before manual intervention.

## Damaged WAL tail
Records after the damage are readable, but StrataDB cannot replay them without
the damaged one, so it refuses to start rather than drop writes it may have
acknowledged. First compare with the newest backup: this procedure keeps
everything up to the damage, a restore keeps everything up to the backup.

1. Stop the server and copy the whole data directory.
2. Show what would be lost. This changes nothing (add `--key-file K` for an
   encrypted directory):

   ```bash
   strata wal truncate-damaged --data-dir D
   ```

   It prints one JSON line per record that is still readable after the damage
   (`seq`, `offset`, `bytes`, `record_type`, `also_in_segments`), then a
   summary: the file, `offset` and `bytes` that would be cut off, the reason,
   and `lost_seqs`, the sequence numbers that would be lost. A sequence number
   is the `commit_seq` a write returned; one number is one batch.
   `lost_seqs: null` means committed segments already hold all of them. A
   damaged record at the very end of the file cannot be counted.
3. To accept that loss, run the same command with `--accept-data-loss`. It
   first writes the bytes to `D/quarantine/<segment>.from-<offset>.<ms>`
   (`.encrypted-from-` when the segment is encrypted) and fsyncs the copy, then
   cuts them off the segment (`saved_to` in the output).
4. Run `strata doctor --data-dir D`, start the server, and have clients resend
   the lost batches. Their idempotency keys went with them, so a resend is
   stored, not reported as a duplicate. Doctor counts the saved copy as a
   quarantined file until you remove it.

To undo step 3 before the database has been opened again, append the saved file
to the segment (`cat saved >> segment`): the segment is then as it was.

The command refuses while another process uses the directory. It does nothing
to a tail that a normal start truncates by itself (`"result": "not needed"`),
and it cannot repair the other WAL errors in the table (damage in a non-final
segment, a gap, a damaged segment header): those need a restore.
