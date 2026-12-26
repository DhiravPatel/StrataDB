# Runbook: upgrading StrataDB

1. Read the release notes and docs/project/COMPATIBILITY.md for format changes.
2. Stop the server (the CLI needs the data-directory lock).
   **Encrypted data directory, and the running server is from before
   2026-12-26:** do not stop it straight away. That version can delete the WAL
   file in use, and acknowledged writes are then lost at the next stop, also a
   clean one. First stop all writers, then create a backup on the running
   server (`POST /api/v1/admin/backup`, which writes everything in memory to
   segments; needs `--backup-dir`), check that it succeeded, and only then
   stop the server. A server started without `--backup-dir` cannot do that:
   save the recent events with queries before the stop, to send them again.
3. Install the new binaries next to the old ones (keep the old ones for rollback).
4. `strata doctor --data-dir D` — must not report `fail`.
5. `strata upgrade --data-dir D --dry-run` — shows segments per format version
   and what would be rewritten, and writes nothing to the directory. New
   binaries read every older format, so this step is optional: compaction also
   upgrades segments gradually.
6. To upgrade everything now: `strata upgrade --data-dir D --backup-to /backups/pre-upgrade`
   (creates and **verifies** a backup first; checks free disk before each segment;
   each segment is rewritten with the crash-safe compaction protocol, so an
   interrupted run can simply be re-run). On an encrypted data directory, pass
   `--key-file` to this and every other `strata` command here; the backup is
   verified with the same key. On a plaintext directory, `--key-file` turns
   encryption on for good: see [encryption.md](encryption.md).
7. Start the server with the new binary; check `/api/v1/ready` and `strata doctor`.

**Keeping a rollback window (WAL).** Since WAL v3 (columnar payloads),
releases that predate it cannot open a directory that holds a v3 WAL segment.
To upgrade with a way back:
1. Set `[storage] wal_format_version = 2` before starting the new binary.
   It then writes v2 WAL segments, which the old binary reads.
2. Once the upgrade is final, remove the setting (or set it to 3) and
   restart. New WAL segments are v3 from then on.

**Rollback:** older binaries cannot read segments in newer formats. Roll back by
stopping the server and `strata backup restore /backups/pre-upgrade --data-dir NEW`
with the old binary, accepting the loss of writes made after the backup.
