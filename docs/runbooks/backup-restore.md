# Runbook: backup and restore

## Create
- CLI (server stopped): `strata backup create --data-dir D --output /backups/2026-11-21`
- Server running: start with `--backup-dir /backups`, then
  `curl -X POST -H "Authorization: Bearer $ADMIN" -d '{"name":"2026-11-21"}' http://127.0.0.1:7070/api/v1/admin/backup`
  (token needs `backup.create`).
Copy the backup to a **different failure domain** (another disk/host). A
backup on the same disk does not protect against disk loss.

**Where it can go.** The CLI, `strata upgrade --backup-to` and the server refuse a
destination before they copy anything (`invalid_input`, HTTP 400, or
`already_exists`, HTTP 409) if it
- exists, unless it is an empty directory;
- is a symbolic link, or ends in `.` or `..` (directories on the way there may be
  links);
- is inside the data directory, or the data directory is inside it;
- has a `<name>.tmp` beside it that is something else than an unfinished backup.

A backup is assembled in `<name>.tmp` and renamed when complete. A run that fails
deletes that directory, or names it if it cannot. If the process is killed on the
way, it stays: it is not listed as a backup, and `strata doctor --config` names
it. Run the backup again with the same name to replace it, or delete it when no
backup is running.

## Verify (do this regularly)
`strata backup verify /backups/2026-11-21` — checks every SHA-256, segment
checksum, and manifest reference. Non-zero exit = do not rely on it. Nothing is
restored or changed.

An encrypted backup needs `--key-file`: only then is it known that the key
decrypts it. On a host without the key, `--without-key` checks every file against
its size and SHA-256 and nothing else; `result` is then not `ok`.

`not_checked` in the output lists what the run did not check:
- with `--without-key`, everything inside the encrypted files;
- files in the directory that are not part of the backup;
- filters and column statistics against the rows (restore a copy and run
  `strata doctor --deep`);
- for data in the clear, changes made on purpose: SHA-256 finds damage, but
  whoever changes a file can change its checksum too. Encrypted segments are
  authenticated.

## Restore
1. Stop the server. Keep the damaged data directory for analysis.
2. `strata backup restore /backups/2026-11-21 --data-dir /data/stratadb-restored`
   (target must be absent or empty; it is never overwritten). The rules above for
   a destination apply, with the backup in place of the data directory. A restore
   is assembled in `<target>.tmp`, and one that fails deletes it.
3. Inspect the output: `restored_through_seq` is the recovery point; writes
   acknowledged after the backup was taken are **not** present (RPO = time since backup).
4. Re-create API tokens (`strata-server token create`) — tokens are not in backups.
5. Start the server on the restored directory.

## Drill
Run quarterly: restore the latest backup into a scratch directory, run
`strata status` and a known query, record elapsed time (RTO) and data age (RPO).
