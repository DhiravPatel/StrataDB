# Runbook: encryption at rest

See ADR-0024 for the design and docs/storage-format/encryption-v1.md for formats.

## Enable
```bash
strata keys generate --output /etc/stratadb/kek.hex        # 0600, never overwrites
# Back the key file up NOW, separately from the data and from data backups.
strata init --data-dir /var/lib/stratadb --key-file /etc/stratadb/kek.hex
```
Server: `[encryption] key_file = "/etc/stratadb/kek.hex"` or
`STRATADB_KEY_FILE` / `--key-file`. CLI commands take `--key-file` or
`STRATADB_KEY_FILE`.

**Existing plaintext database:** stop the server, then

```bash
strata upgrade --data-dir D --key-file K --dry-run              # changes nothing
strata upgrade --data-dir D --key-file K --backup-to /safe/place
strata doctor --data-dir D --key-file K                         # `encryption` must be `ok`
```

Encryption cannot be turned off again. The upgrade
1. creates the KEYRING; every new file is encrypted from then on;
2. takes and verifies the backup;
3. flushes the rows that only the WAL holds and rewrites plaintext segments,
   encrypted, then deletes the old files;
4. deletes the old WAL files, once the committed manifest covers all their
   records. Idempotency keys and the sequence position are kept;
5. does 3 and 4 for the query log in `D/system/query_log` too.

If it is interrupted, run it again: nothing is lost, and it finishes the rest.

**Exit code 3** means files are left in the clear. `plaintext_files` in the
output counts them, `warning` names them, and `strata doctor` warns about them
until they are gone. That is what happens with segments and WAL tails set aside
in `D/quarantine/`: they may be the only copy of some events, so nothing
deletes them automatically. Inspect them
([recovery.md](recovery.md)), then encrypt them elsewhere or delete them.

Two things the upgrade cannot do:
- **The backup's segments are still plaintext**, although it needs `K` to
  verify or restore. Protect it, and delete it once you no longer need to roll
  back.
- Deleting a file does not erase its blocks from the device, nor from
  filesystem or volume snapshots. If that matters, move the database to a fresh
  volume and discard the old one.

Enabling encryption without `upgrade` (starting the server with a key, or any
command that writes) encrypts new files only. Old segments stay plaintext until
compaction rewrites them, and old WAL files until the next flush of new rows.
Dry runs, checks and commands that only read (`query`, `export`, `shell`,
`status`, `segments`, `indexes list|verify`) never turn encryption on.

## Rotate
* **Key-encryption key** (e.g. yearly, or when a key file may have leaked):
  `strata keys generate --output kek-2.hex` then
  `strata keys rotate-kek --data-dir D --key-file kek-1.hex --new-key-file kek-2.hex`.
  Instant (rewraps the KEYRING, and the one of the query log). Point the
  server at the new file. If the server then answers `permission_denied` for the
  query log (older versions left its KEYRING out), run the same command again
  with the same two keys. **Keep the
  old key file until every backup taken with it has expired** — a backup
  carries the KEYRING of its time.
* **Data key:** `strata keys rotate-dek --data-dir D --key-file K`. New files
  use the new key, of the database and of its query log (each has its own data
  keys). Old files keep theirs until compaction or a rewrite (below) replaces
  them; `strata upgrade` leaves segments alone that are encrypted already,
  whatever their data key.

Both need exclusive access (stop the server), and name both databases in the
output (`databases`). They change one after the other. If a rotation stops in
between, nothing is lost and each database opens as it is: run the same command
again, and it does only what is missing. Do that before you start the server:
after half a `rotate-kek` the two need different key files, and the server, which
has one, does not start with either.

### Move everything to the new data key
After `rotate-dek`, for example because the old data key may be known to someone:

```bash
strata keys status  --data-dir D --key-file K                      # who uses which key
strata keys rewrite --data-dir D --key-file K --dry-run            # changes nothing
strata keys rewrite --data-dir D --key-file K --remove-old-keys
```

It rewrites every segment that is not under the newest data key (plaintext ones
too), flushes and deletes old WAL files, and does the same for the query log.
- **Contents:** segments are copied, not rebuilt. Rows, sequence numbers,
  idempotency keys, filters and statistics stay as they are; only segment ids
  change.
- **Space:** old files are deleted after every batch, so it needs room for 64 MiB
  (or the largest segment) on top of the disk reserve. If that is not free, it
  stops before it writes anything.
- **Interrupting it** is safe at any time; the next run continues. Progress goes
  to standard error, one JSON line per batch.
- **`--remove-old-keys`** removes each older data key that no file needs any
  more. Without it the old keys stay in the KEYRING, wrapped, and nothing depends
  on them. Backups are not affected: they carry their own KEYRING.
- **Exit code 3** means that an older key had to stay. `needed_by` names the
  files: usually something in `D/quarantine/`, which may be the only copy of
  some events. Inspect it ([recovery.md](recovery.md)), delete it, and run the
  command again. While there is a discarded WAL tail (`*.encrypted-from-*`), a
  file StrataDB does not recognise or a symbolic link, every older key stays:
  these do not tell which key is needed.
- **Files you moved elsewhere are not seen.** It looks at `MANIFEST`, `wal/`,
  `segments/` and `quarantine/` with everything below them. Before you use
  `--remove-old-keys`, copy `D/KEYRING` to any file of this database that you
  keep outside of them: without it, nobody can read that file again.

### What `keys status` shows
`usage` has the files and bytes of each data key, in total and by kind
(`segments`, `wal`, `manifest`, `quarantine`); `not_encrypted`, `key_not_known`,
`key_missing` (the KEYRING does not have the key: the file cannot be read) and
`not_recognized` count the rest. `query_log` has the same for the query log.
Judged by file headers, also while the server runs. Exit code 3: the KEYRING of
the query log does not open with this key.

## Lost or wrong key
* Wrong key → `permission_denied: the configured key (...) is not the
  key-encryption key of this data directory (keyring expects key <id>)`.
  `strata keys status` shows the expected id; compare with
  `strata keys generate`'s output stored at creation time.
* **Lost key → the data and every backup made under it are unrecoverable.**
  There is no recovery path by design.

## Backups
Backups of an encrypted database stay encrypted and include the KEYRING.
Segments are copied as they are, so any that were written before encryption
was enabled and not rewritten since are plaintext in the backup too.
`strata backup verify|restore ... --key-file K` needs the key that was current
when the backup was taken. Without it, `strata backup verify --without-key` can
still tell whether the files are damaged
([backup-restore.md](backup-restore.md)).

## Not covered
Memory, swap and core dumps (disable core dumps, use encrypted swap); file
names/sizes/timestamps; the token store and audit log (no event data). Use
full-disk encryption as well where possible.
