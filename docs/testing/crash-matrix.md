# Crash-point matrix (spec §26.5)

Workload: 60 batches × 3 events (each with an idempotency key), `sync`
durability, 2 KiB WAL segments, flush every 7 batches, compaction every 14.
After recovery every batch is retried with its key: acknowledged batches must
be reported as duplicates and the final data must contain each batch once. Child process terminates at the failpoint; the parent
recovers and checks: all acknowledged batches present exactly once; batches
all-or-nothing; only the in-flight batch may additionally appear; recovery
idempotent; database writable and verifiable afterwards.

| Spec crash point | Failpoint | Expected result | Status |
|------------------|-----------|-----------------|--------|
| Before WAL append | `wal::before_write` | in-flight batch absent | ✅ tested |
| During WAL append | `wal::torn_write` (half frame written) | torn tail truncated; batch absent | ✅ tested (early + late) |
| After append before sync | `wal::before_sync` | batch may appear (in page cache) | ✅ tested |
| After sync before response | `wal::after_sync` | batch present, not acked (allowed) | ✅ tested |
| After response before memtable update¹ | `engine::after_wal_commit` | batch present via WAL replay | ✅ tested |
| WAL rotation | `wal::rotate::after_create` | empty new segment accepted | ✅ tested |
| During flush (after freeze) | `flush::after_freeze` | rows replayed from WAL | ✅ tested |
| During segment write | `segment::torn_write` | `.tmp` removed; rows from WAL | ✅ tested |
| After segment write before manifest | `flush::after_segment_write` | orphan segment deleted; rows from WAL | ✅ tested |
| During manifest update (tmp written) | `manifest::before_rename` | old manifest used; orphan deleted | ✅ tested (first & later flush) |
| After rename before dir fsync | `manifest::after_rename` | new or old manifest, both consistent | ✅ tested² |
| After manifest commit before WAL reclaim | `flush::after_manifest_commit` | flushed WAL records skipped | ✅ tested |
| During WAL reclamation | `wal::reclaim::after_delete` | remaining old segments skipped | ✅ tested |
| During compaction: output written, before manifest | `compaction::after_output_write` (1st and 2nd compaction) | output deleted as orphan; inputs authoritative | ✅ tested |
| Compaction manifest committed, before visibility swap | `compaction::after_manifest_commit` | output committed; inputs deleted on open | ✅ tested |
| During obsolete-file deletion | `compaction::after_delete_obsolete` | remaining obsolete files deleted on open | ✅ tested |
| During retention deletion | (same `rewrite` primitive and failpoints as compaction) | as above | ✅ covered via shared path |
| During backup: segment copied, manifest copied, `BACKUP` written | `backup::after_segment_copy`, `manifest::*`, `backup::before_rename`, `backup::after_rename` | nothing at the destination; database unaffected; the next attempt succeeds | ✅ tested (`crash_concurrent.rs`, below) |

¹ The engine acknowledges *after* memtable insert, so this point is "after
durable commit, before ack + visibility".
² With process crashes the rename is already visible; the "old manifest"
branch is covered by the power-loss simulation below (states captured before
the directory fsync that follows the manifest rename).

## Turning encryption on — `crash.rs::crash_while_encrypting`
`strata upgrade` with a key (ADR-0024) deletes the plaintext WAL and segments of
a directory. Workload: 40 idempotent plaintext batches, 8 of them in two
segments and the rest only in the WAL; or, for the last two rows, all in
segments, so that the flush of the upgrade has nothing to do. The child opens
the directory with a key, upgrades it, and is killed at the failpoint.

Checked each time: every batch is present once, with the key and, if the KEYRING
was not created yet, without it; a second upgrade completes and no file is left
in the clear; every retry is a duplicate with its original `commit_seq`, and the
next batch gets the next one.

| Crash point | Failpoint | Left behind | Status |
|---|---|---|---|
| KEYRING written, not renamed / renamed | `keyring::before_rename`, `keyring::after_rename` | a plaintext directory; an encrypted one with plaintext files | ✅ |
| New encrypted WAL segment created | `wal::rotate::after_create` | all plaintext files | ✅ |
| Flush of the WAL's rows, up to its manifest commit | `flush::after_freeze`, `segment::torn_write`, `flush::after_segment_write`, `manifest::before_rename`, `manifest::after_rename` | all plaintext files; the rows come from the WAL or the new segment, never both | ✅ |
| Manifest committed, WAL not deleted yet | `flush::after_manifest_commit` | plaintext WAL, skipped | ✅ |
| WAL segments being deleted | `wal::reclaim::after_delete` (1st, 2nd) | the later plaintext WAL segments, skipped | ✅ |
| Plaintext segments being rewritten | `compaction::after_output_write` (1st, 2nd), `compaction::after_manifest_commit` | plaintext inputs, authoritative before the commit and obsolete after | ✅ |
| Replaced segments being deleted | `compaction::after_delete_obsolete` | recorded as obsolete; deleted on open | ✅ |
| All rows in sealed segments, WAL not deleted yet | `upgrade::before_wal_reclaim` (WAL rows flushed by the upgrade / before it) | plaintext WAL, skipped | ✅ |
| Last plaintext WAL segment deleted, directory not fsynced | `wal::reclaim::after_delete` (rows flushed before the upgrade) | nothing | ✅ |

## Concurrent writers — `crates/stratadb-storage/tests/crash_concurrent.rs`
The matrix above crashes one writer of one tenant with no background thread.
These tests crash the production setup: 6 writers of 3 tenants (two each, all
using the same idempotency keys for different content) share group commits
(`group_commit`, 2 ms) while the background thread flushes every 64 rows and
compacts; 8 KiB WAL segments. The child writes until it dies, so the point is
always reached, on whichever thread gets there.

Checked after each crash: every acknowledged batch is present once, whole, with
the content sent and the sequence number of its receipt, in its own tenant; per
writer at most the one batch in flight appears besides; the batches use the
sequence numbers `1..=n`, each once, in each writer's order; nothing is
quarantined; a second recovery finds the same. Then every client retries all
its stored batches at once and must get the original receipt (same `commit_seq`
and `accepted`, `duplicate`), sends the batch it never got an answer for, and
retries again after a flush and a restart, when the keys come from segments.

| Test | Crash | Result |
|---|---|---|
| `concurrent_writers_killed_at_every_failpoint` | each of the 16 failpoints above, once, at a seeded hit; 4 crashes in a row per database | ✅ |
| `concurrent_writers_killed_at_random_moments` | `SIGKILL` after a seeded number of acknowledgements (1–250); 12 crashes, 4 in a row per database | ✅ |
| `backup_killed_at_every_failpoint` | 7 points of a backup taken while all writers go on | ✅ |
| `backup_killed_at_random_moments` | `SIGKILL` at a seeded acknowledgement during the backup, once it is assembled, and as soon as it is published | ✅ |
| `power_loss_concurrent_group_commit`, `power_loss_concurrent_async` | power loss at every fsync, see below | ✅ |
| `killed_backup_is_not_listed` | `backup::after_rename` | ✅ (found the defect³) |

After a killed backup the destination is absent or an empty directory, or, if
the process died after publishing, a complete backup that verifies. A repeated
backup then succeeds (or is refused if the first was published), replaces
`<name>.tmp`, and restores to a database that passes the checks above.

A failure prints its seed; `STRATADB_CRASH_SEED=<n>` runs another one. The seed
fixes the crash points, not the interleaving of the threads.

Defects put in on purpose, and what noticed them:

| Defect | Noticed by |
|---|---|
| frames appended during a group's fsync count as durable | `power_loss_concurrent_group_commit` (101 of 796 states); **not** by the one-writer tests |
| memtable frozen without the write gate | the four process-kill tests; **not** by the one-writer tests |
| group commit without the fsync | `power_loss_concurrent_group_commit` (179 of 448 states) |
| idempotency keys missing from flushed segments | the four process-kill tests, `power_loss_concurrent_group_commit` |
| backup written straight into its destination | `backup_killed_at_every_failpoint` |

³ A backup killed after its `BACKUP` file is written but before it is renamed
into place stays behind as `<name>.tmp`. `GET /api/v1/admin/backup` and
`strata doctor` took every directory with a `BACKUP` file for a backup, so they
listed it. Now `<name>.tmp` is never listed (doctor names it as unfinished) and
is refused as a destination. Its files are complete at that point, so
`strata backup verify` and `restore` still accept it when it is named.

## Power-loss model (partial) — `crates/stratadb-storage/tests/power_loss.rs`
Model: WAL frames with `seq > durable_seq` are discarded from an image of the
data directory (unsynced page cache lost); segments and manifest are fsynced
before being referenced. Checks per mode:

| Mode | Expected | Status |
|------|----------|--------|
| `sync` | every acknowledged batch survives | ✅ tested |
| `group_commit` | every acknowledged batch survives | ✅ tested |
| `async` | flushed / synced batches survive; WAL may end below the manifest boundary and recovery must not reuse sequence numbers | ✅ tested (asserts the WAL-behind-manifest path is exercised) |

The simulation below supersedes this model; it is kept as a fast regression test.

## Power-loss simulation — `crates/stratadb-storage/tests/power_loss_sim.rs`
Recorder: `stratadb_common::simfs` (feature `simfs`, test builds only). Every
data-file fsync (`fsutil::sync_file`) and directory fsync (`fsutil::fsync_dir`)
records the durable state; a crash image is captured immediately before and
after each of them. Every image is recovered as: only-synced state; full
state (process crash); and random states in which each un-synced 512-byte
sector is new or old/zero (lost, torn or reordered writes), file sizes revert,
and un-synced creates/renames/unlinks are lost (atomically per connected
component, so renames — including replace-renames — stay atomic). Model and
assumptions: docs/storage-format/durability.md.

Workload: 30 idempotent batches × 3 events, 2 KiB WAL segments (rotation every
few batches), flush every 5 batches, compaction every 12. Invariants per
state: the engine opens without operator action; acknowledged (`sync`,
`group_commit`) or flushed (`async`) batches present exactly once; batches
all-or-nothing; nothing not yet written appears; `async` survivors form a
prefix; sampled states (1 in 7) also retry every acknowledged batch with its
key (must be a duplicate), write, flush and reopen.

| Mode | Crash points | Recovered states | Result |
|------|--------------|------------------|--------|
| `sync` | 190 | 1 140 | ✅ 0 violations |
| `group_commit` | 190 | 760 | ✅ 0 violations |
| `async` | 132 | 528 | ✅ 0 violations (28 states need the WAL v2 reordered-tail rule; asserted > 0) |
| `sync`, encrypted (ADR-0024) | 194 | 776 | ✅ 0 violations (KEYRING creation, sealed manifest/segments, encrypted WAL) |
| `async`, encrypted | 136 | 544 | ✅ 0 violations (46 reordered encrypted tails) |

### Turning encryption on
`power_loss_while_encrypting` records `strata upgrade` with a key on a plaintext
directory: 30 batches, 10 of them in two segments, the rest only in the WAL.
Power is lost at every fsync, with the checks of the table above in the states
only-synced, full and 4 random. Result: 49 crash points, 294 recovered states,
0 violations. Once the upgrade has returned, no state (only-synced,
full, 32 random) holds a plaintext file.
`encrypting_upgrade_makes_the_wal_deletion_durable`: the same when the flush
inside the upgrade deleted the WAL files but could not sync `wal/`.

### Concurrent writers (`crash_concurrent.rs`)
Same recorder; two states per crash point: only-synced and one random (the
process-kill tests cover the full page cache). 6 writers of 3 tenants write 144
batches in 8 rounds. Every state gets the checks above; every 13th
`group_commit` state also the second recovery and the retries. The number of
fsyncs, and so of crash points, varies with the grouping (range of 20 runs).

| Mode | Crash points | Recovered states | Result |
|------|--------------|------------------|--------|
| `group_commit` | 378–456 | 756–912 | ✅ 0 violations |
| `async` | 226 | 452 | ✅ 0 violations |

The recorder copies the tree while other threads run, and takes a file's
content after its fsync as durable. With several writers both would be wrong: a
frame appended during the fsync would count as durable, and a rename during the
copy could mix two files. So the test's I/O engine lets no write overlap an
fsync (a frame lands just before it, or just after it and before the group's
leader publishes the result), and flushes and compactions run between rounds of
writes. WAL rotation does run among the writers. **Not covered:** power loss
while a flush or compaction overlaps with writers; that needs hooks for rename
and unlink in `simfs`. The process-kill tests above do overlap them.

Found and fixed by this simulation: with WAL v1, an un-synced tail persisted
out of order (earlier frame lost, later frame survived) made recovery refuse
to open — 28 of 528 `async` states (docs/storage-format/wal-v2.md).

Sensitivity (each mutation run once, then reverted): removing the directory
fsync after the manifest rename → 724 violating states; removing the segment
file fsync before publishing → 1 432; acknowledging group commits without the
WAL fsync → 579 (`sync` + `group_commit`).

### Process crash, restart, then power loss
A killed process leaves its un-synced writes in the page cache; the next one
recovers them and builds on them, and power loss can still take them.
`simfs::resume` restarts from a crash point with only the synced state counted
as durable. The restarted process opens the engine, writes three batches,
flushes, and is itself cut at every fsync. Same invariants, one durable-only
and one random state per crash point; everything recovered counts as
acknowledged once a WAL sync returned.

| Test | Killed at | Kills | Recovered states | Result |
|------|-----------|-------|------------------|--------|
| `restart_async_encrypted` (new WAL segment at open) | every 5th file or directory fsync | 13 | 760 | ✅ 0 violations |
| `restart_async_other_wal_version` (new WAL segment at open) | every 5th file or directory fsync | 12 | 692 | ✅ 0 violations |
| `restart_sync` (last WAL segment reused) | every directory fsync | 31 | 1 796 | ✅ 0 violations |

The number of kills varies by one or two between runs. Found and fixed by this
simulation; violating states with that one fsync removed:

| Fsync at open | Without it | Violations |
|---|---|---|
| the last WAL segment, before a new one is created | un-synced tail in a non-final segment, or a gap: the database does not open | 145 of 724 (encrypted) |
| the data directory, before recovery acts on `MANIFEST` | `wal/` lost with acknowledged writes; compaction inputs deleted under a manifest that power loss reverts | 31 of 1 612 |
| `segments/` | a tenant directory lost with the segments flushed into it: the database does not open | 9 of 1 624 |
| `wal/`, before appending to a reused segment | a just created segment lost with the acknowledged records appended to it | 70 of 1 692 |

### Discarding a damaged WAL tail
`strata wal truncate-damaged --accept-data-loss` saves the tail (tmp file,
fsync, rename, directory fsync), then truncates the segment and fsyncs it.
`discarding_a_damaged_wal_tail_always_leaves_a_copy` cuts power or the process
at every fsync of that (34 states each): the records before the damage are
intact, and the discarded bytes are still in the segment or complete in the
saved copy.

Not modelled: lying hardware (flushes ignored), bit rot, sub-sector tearing,
cross-file write ordering beyond fsync boundaries is modelled but not
exhaustively enumerated (random sampling, 2–4 variants per crash point).

## Format compatibility — `crates/stratadb-storage/tests/compat.rs`
Golden v1 data directory in `tests/fixtures/storage-v1/` (2 tenants, 2 segments,
6 unflushed WAL rows, all value types). Must decode exactly; never regenerate
to fix a failure.

## Injected I/O faults (spec STRATA-SYS-04-002; `tests/io_write_faults.rs`, `query/tests/io_faults.rs`)
Real engine, faults injected by `stratadb_common::io::FaultyIo` (ADR-0027).

| Fault | Where | Expected result | Status |
|---|---|---|---|
| Short writes | WAL, segments, manifest | completed by resubmission; data intact, also after reopen | ✅ tested |
| Short reads | segment reads, WAL replay, manifest load | completed by resubmission; identical results | ✅ tested |
| Read EIO once | segment read | retried once; identical results | ✅ tested |
| Read EIO persistent | segment read / manifest load | query fails naming the segment / open fails naming `MANIFEST`; no partial result | ✅ tested |
| fsync EIO | WAL group commit | `Indeterminate`, engine fails stop; recovery keeps every acknowledged row, the failed batch all-or-nothing | ✅ tested |
| ENOSPC | segment write during flush | flush fails `resource_exhausted`, engine healthy, retry succeeds, no `.tmp` left | ✅ tested |
| fsync EIO | manifest commit | fail stop; reopen uses the old manifest + WAL replay, all rows, `verify` passes | ✅ tested |

Since 2026-11-26 (ADR-0031) every case runs with WAL v3 (columnar record
types). The v1/v2 read paths stay covered by the `storage-v1`, `wal-v2` and
`encrypted-v1` fixtures and by `compat_wal_v3.rs::upgrade_and_rollback_window`.
