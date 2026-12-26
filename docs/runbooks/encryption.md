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
  server at the new file. If it is interrupted, or the server then answers
  `permission_denied` for the query log (older versions left its KEYRING out),
  run the same command again with the same two keys. **Keep the
  old key file until every backup taken with it has expired** — a backup
  carries the KEYRING of its time.
* **Data key:** `strata keys rotate-dek --data-dir D --key-file K`. New files
  use the new key. Old segments keep theirs until compaction rewrites them;
  `strata upgrade` leaves segments alone that are encrypted already, whatever
  their data key. The query log keeps its own data key.

Both need exclusive access (stop the server).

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
when the backup was taken.

## Not covered
Memory, swap and core dumps (disable core dumps, use encrypted swap); file
names/sizes/timestamps; the token store and audit log (no event data). Use
full-disk encryption as well where possible.
