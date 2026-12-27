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
| report `tmp_files_removed > 0` | unfinished files of a killed process were deleted: segments being written, and temporary files of queries in `spill/` | none; they held no acknowledged data that is not elsewhere |
| query error `corruption: temporary spill file …` | a temporary file of that query was damaged on disk (ADR-0066); stored events are not affected | run the query again; if it recurs, check the disk and run `strata doctor --deep` |
| `engine is in failed state` | WAL/manifest I/O failed (e.g. disk full) | free space / fix disk, restart; recovery re-establishes the durable state |
| `corruption: … audit/…` | the audit log was altered, or one of its files is missing | see [Audit log](#audit-log) |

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

## Audit log
After a crash the last line may be cut off. The next process that writes moves it
to `D/audit/audit-<number>-<hash>.torn` and adds a record `audit_tail_moved`
(doctor shows `warn` until then). Nothing to do.

A corruption error for a file in `D/audit` means that something else changed the
log (or, very rarely, a power loss during a flood of failed logins: ADR-0069,
"Not covered"). If the damage is at the end, or `audit.log` is missing, the
server refuses to start and refuses administrative actions, because it could not
record them. Damage further up is found by `audit-verify` and doctor only.

1. Copy `D/audit` to a safe place, with its times and modes. It is evidence.
2. Find out what is affected. `audit-verify` names the file and the line, and
   `audit-show` prints every record that still matches its own hash, also those
   after the damage:

   ```bash
   strata-server audit-verify --data-dir D
   strata-server audit-show --data-dir D --last 20
   ```
3. If a complete copy exists (finished files are shipped off the host, or a file
   system snapshot), stop the server, put the original files back, and verify.
4. Otherwise start a new log: stop the server, move the whole directory away
   (`mv D/audit D-audit-<date>`), and start it. Do not edit the files and do not
   delete single lines. Keep the old directory; it still verifies up to the
   damage.
