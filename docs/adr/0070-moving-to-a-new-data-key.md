# ADR-0070: Moving a database to a new data key, and where backups may go

- **Status:** Accepted
- **Extends:** ADR-0024 (encryption at rest), ADR-0010 (backup and restore).
- **Spec references:** §18.6, §19.1, §19.4, §36.3.
- **Format:** none. A KEYRING may have gaps in its data key ids.

## Context
- **A data key rotation stopped half-way by design.** `strata keys rotate-dek`
  gave new files a new key. Old segments kept theirs until a merge happened to
  rewrite them; segments over 16 MiB are never merged again. No command moved
  them, and none told what still needed the old key. An operator who rotates
  because a key may have leaked needs both.
- **The query log was left out.** It is a data directory of its own under
  `system/query_log`, with its own KEYRING and data keys under the same
  key-encryption key. `rotate-dek` and `keys status` did not look at it.
- **A backup could fail after all the copying**, or do harm: with a symbolic
  link or `name/.` as the destination the final rename failed; `<name>.tmp` was
  deleted whatever it held, which could be the data directory or the backup
  being restored; a backup inside the data directory was accepted.

## Decision
### Segments are copied, not rebuilt
`SegmentReader::copy_sealed` decrypts the stored bytes, changes the segment id
(the first field of the footer in every format version) and the footer's CRC,
and seals the result with the active data key. Nothing is decoded. So rows,
sequence numbers, idempotency keys, statistics, filters, shredding, format
version and even extensions this build does not know stay as they are.

`Shared::rewrite`, which compaction and `strata upgrade` use, was not an option:
it drops idempotency keys outside their window and builds filters and statistics
from the settings of the *command*, which does not read the server's
configuration.

### The order of steps
Per batch of at most 16 segments or 64 MiB (or one larger segment):
1. each copy is written (temporary file, fsync, rename, directory fsync) and
   read back completely;
2. one manifest commit replaces the old segments by the copies, and records the
   old ones as obsolete;
3. the old files are deleted, and the manifest forgets them.

This is the protocol of a compaction, and recovery needs no new rule: before
step 2 the copies have ids the manifest never gave out and are deleted; after it
the obsolete files are. What is left to do is read off the file headers, so
there is no state to resume from: the next run rewrites what is still under
another key.

Before the segments, the rows that only the WAL holds are flushed; after them
the manifest is committed again if nothing else did, and the old WAL segments
are deleted.

**Rejected: replacing a file in place** with a rename over the same name and id.
It needs no manifest commit, but a committed segment would no longer be
immutable, and the rule that source data is deleted only once the manifest has
its replacement (§36.3) would have an exception.

### Space
One batch exists twice. The free space for the largest one on top of the disk
reserve is checked for both databases before anything is written, and again
before each batch.

### Removing the old key
Only with `--remove-old-keys`. Under the lock of the directory, every directory
is fsynced first: a deleted file that power loss brings back would need its key.
Then every file in `wal/`, `segments/` and `quarantine/`, at any depth, and the
manifest are judged by their headers. A data key goes only if none is under it.
While there is an encrypted file that does not tell its key (a WAL tail set
aside), one that is not recognised, or a symbolic link (links are not followed),
no key goes at all. Files that keep a key are named, and the exit code is 3.
What an operator moved out of these directories is not seen; the runbook says so. Ids are not used again: the newest key is
always the active one and stays.

Backups are not affected. Each carries the KEYRING of its time.

### Two databases, one command
`rotate-dek`, `rotate-kek`, `rewrite` and `status` cover the data directory and
the query log, and name both in the output. A rotation locks both and loads both
KEYRINGs before it changes one.

KEYRINGs are replaced one after the other. In between, both databases are usable,
since each KEYRING is complete on its own; but after half a `rotate-kek` they
need different keys, so the server does not start. A second run finishes the job:
- **`rotate-kek`** leaves a KEYRING alone that the new key opens;
- **`rotate-dek`** needs a sign that a rotation stopped half-way. After one, no
  file needs the new data key until an engine opens the directory. So if one
  database has such an unused key and the other does not, only the other one is
  rotated. If neither key is in use, the last rotation was complete, and this is
  a request for another one.

  **Rejected:** a marker file (one more thing to recover), comparing creation
  times (a database whose log was never rotated would look half-done), and always
  rotating both (correct, but every retry leaves another key behind).

`rotate-dek` no longer opens an engine, so it does not run recovery.

A server killed during its very first start leaves a query log with a KEYRING
and nothing else. `rewrite` takes it for empty and creates the empty database,
as the next start would, instead of holding up the other one. The data directory
itself without a MANIFEST is refused.

### Destinations
`engine/destination.rs` decides for `backup create`, `upgrade --backup-to`,
`backup restore` and `POST /api/v1/admin/backup`, before anything is copied,
flushed or deleted. Refused are a symbolic link, a name that ends in `.` or `..`,
anything that exists except an empty directory, and a place inside, around or
equal to what is copied. Links on the way there are followed, and directories
are compared by identity, because names may differ in case only. The same goes
for `<name>.tmp`, which must also hold nothing but what an unfinished backup or
restore leaves. A run that fails deletes its `<name>.tmp`, or names it in the
error when it cannot.

An empty directory stays acceptable, as ADR-0010 promises: nothing can be lost.
It is replaced, not filled, so its owner and mode are not kept, and it cannot be
a mount point: that is only noticed at the final rename.

### Checking a backup without its key
`strata backup verify --without-key` checks the envelope and every file against
its size and SHA-256. The output of every verification has `not_checked`.

## Consequences
- A rewrite reads and writes every old segment once and reads the copy back. It
  holds one segment in memory twice.
- It is offline, like the rotation: the server must be stopped. The first start
  after a rotation is not held up, since a rewrite can be done later.
- Obsolete files are deleted at once here, not after `old_segments_lifetime`.
- A backup directory inside the data directory, which worked before, is refused;
  `strata doctor --config` warns about one.
- An operator who wants an old key gone must deal with `quarantine/`.

## Evidence
- `segment/src/copy.rs`: only the id and the checksum differ; an unknown
  extension survives.
- `storage/tests/rekey.rs`: rows, footers and retries with idempotency keys are
  the same after a rewrite of segments from before encryption, with other index
  settings and in the WAL; at most one batch exists twice; a stopped run is
  continued; no space, damage, and keys that are still needed.
- `storage/tests/crash.rs`: a process killed at 20 points of a rewrite and 8 of
  a rotation. `power_loss_sim.rs`: power lost at every fsync of a rewrite
  including the removal of the key: 128 crash points, 768 states, 0 violations
  (docs/testing/crash-matrix.md).
- Nine deliberate breakages, among them old files deleted before the manifest
  commit, no space check, links accepted and keys removed while a file does not
  tell which one it needs, each fail one of these tests.
- `storage/tests/backup.rs`, `cli/tests/keys.rs`, `server/tests/http.rs`:
  destinations, failed runs, output.

## Revisit conditions
Rotation while the server runs; a key provider that revokes old keys itself.
