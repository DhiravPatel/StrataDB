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
| During retention | see "Retention" below | expired segments and their replacements all or nothing | ✅ tested (`crash_during_retention`) |
| During backup: segment copied, manifest copied, `BACKUP` written | `backup::after_segment_copy`, `manifest::*`, `backup::before_rename`, `backup::after_rename` | nothing at the destination; database unaffected; the next attempt succeeds | ✅ tested (`crash_concurrent.rs`, below) |

¹ The engine acknowledges *after* memtable insert, so this point is "after
durable commit, before ack + visibility".
² With process crashes the rename is already visible; the "old manifest"
branch is covered by the power-loss simulation below (states captured before
the directory fsync that follows the manifest rename).

## Retention — `crash.rs::crash_during_retention`
Retention drops the segments that are expired entirely with one manifest commit
for all tenants, then rewrites each segment that has some expired rows
(ADR-0071). Workload: two tenants, each with three expired segments, one that is
half expired and one to be kept. The child runs retention once and is killed at
the failpoint.

Checked each time: every row to be kept is there; no row of a dropped segment
comes back once the drop was committed, and all of them are there before; no
file is quarantined; the next run finishes the work and leaves exactly the files
of the committed segments; the idempotency keys of batches with rows to be kept
are known; the next write gets the next sequence number.

| Crash point | Failpoint | Left behind | Status |
|---|---|---|---|
| Drop commit written, not renamed | `manifest::before_rename` (1st) | all segments, still committed | ✅ |
| Drop committed, still visible, files not deleted | `manifest::after_rename` (1st), `retention::after_drop_commit` | dropped segments recorded as obsolete; deleted on open | ✅ |
| Rewriting a segment | `segment::torn_write`, `compaction::after_output_write` (1st, 2nd) | output deleted as orphan; its input committed | ✅ |
| Rewrite committed | `compaction::after_manifest_commit` | input recorded as obsolete; deleted on open | ✅ |
| Obsolete files being deleted | `compaction::after_delete_obsolete` (1st, 3rd) | the rest deleted on open | ✅ |
| Files deleted, still recorded as obsolete | `manifest::before_rename` (4th) | the record; cleared on open | ✅ |
| One rewrite failed, the next one took its segment id | `compaction::after_output_write=error` (1st), then `compaction::after_delete_obsolete` (1st) | nothing of the failed output; its input committed | ✅ |

## Temporary files of queries — `crash.rs::killed_while_spilling`
An encrypted database whose process is killed while a query writes temporary
files (ADR-0066). Nothing durable depends on them, so there is one property to
check at each point: the files left are unreadable, opening the database removes
them and nothing else in the directory, and all events are there.

| Killed at | Failpoint | Status |
|-----------|-----------|--------|
| creating the second file | `spill::create=exit@2` | ✅ tested |
| writing the 21st block, over two files | `spill::write=exit@21` | ✅ tested |

`power_cut.rs` has such queries in its workload, so cuts and kills leave their files
at any step; the second recovery must find none. `combined.rs` checks them against
data keys, backups and clean starts.

`spill::read` exists for injecting read errors; a kill there leaves the same
files as one while writing.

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

## Moving to a new data key — `crash.rs::crash_while_rewriting_to_a_new_data_key`
`strata keys rewrite --remove-old-keys` (ADR-0070) replaces every file that holds
data and then removes the key of the old ones. Workload: 24 idempotent encrypted
batches, 20 of them in a segment each (a batch of 16 copies and one of 4), the
rest only in the WAL; then a new data key. The child rewrites, removes the old
key, and is killed at the failpoint.

Checked each time: the KEYRING has lost the old key only if its replacement was
in place; every batch is present once and every segment verifies; a second run
completes, leaves only the new key and quarantines nothing; every retry is a
duplicate with its original `commit_seq`, and the next batch gets the next one.

| Crash point | Failpoint | Left behind | Status |
|---|---|---|---|
| Flush of the WAL's rows | `flush::after_segment_write`, `flush::after_manifest_commit`, `wal::reclaim::after_delete` | as for every flush | ✅ |
| A copy written, not renamed / renamed | `segment_copy::before_rename` (1st, 18th), `segment_copy::after_rename` (7th) | copies with ids never given out, deleted on open | ✅ |
| All copies of a batch durable, not in the manifest | `rekey::after_copy` (1st, 2nd batch), `manifest::before_rename` | the same; the old segments are authoritative | ✅ |
| Manifest has the copies | `manifest::after_rename`, `rekey::after_manifest_commit` (1st, 2nd batch) | old segments, recorded as obsolete, deleted on open | ✅ |
| Old segments being deleted | `compaction::after_delete_obsolete` (1st, 9th, 20th) | the rest of them, deleted on open | ✅ |
| The manifest forgets them | `manifest::before_rename`, `manifest::after_rename` | nothing | ✅ |
| All segments done, WAL not deleted yet | `rekey::before_wal_reclaim` | WAL segments under the old key, skipped | ✅ |
| Old key being removed | `keyring::before_rename`, `keyring::after_rename` | a KEYRING with or without it; no file needs it | ✅ |

### Rotating the keys of two databases — `crash.rs::crash_while_rotating_keys_of_two_databases`
`strata keys rotate-dek` and `rotate-kek` change the KEYRING of the database and
then the one of its query log. The child rotates either key and is killed before
or after each of the two renames (`keyring::before_rename`,
`keyring::after_rename`, 1st and 2nd). Each database must then open with the old
or the new key, and the same command again must rotate exactly the ones that are
missing. ✅ (8 cases)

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

### Moving to a new data key
`power_loss_while_rewriting_to_a_new_data_key` records `strata keys rewrite
--remove-old-keys` (ADR-0070) on an encrypted database after a data key rotation:
30 batches, 18 of them in a segment each, the rest only in the WAL. Same checks
in the states only-synced, full and 4 random. Result: 128 crash points, 768
recovered states, 0 violations. Once the old key is removed, no state
(only-synced, full, 32 random) holds a file that needs it.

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
writes. WAL rotation does run among the writers. Power loss while flushes, merges and
retention overlap with writers is covered by the simulation below.

Found and fixed by this simulation: with WAL v1, an un-synced tail persisted
out of order (earlier frame lost, later frame survived) made recovery refuse
to open — 28 of 528 `async` states (docs/storage-format/wal-v2.md).

Sensitivity (each mutation run once, then reverted): removing the directory
fsync after the manifest rename → 724 violating states; removing the segment
file fsync before publishing → 1 432; acknowledging group commits without the
WAL fsync → 579 (`sync` + `group_commit`).

### Everything at once (`power_cut.rs`)
Recorder: `stratadb_common::simfs::journal` (feature `simfs`, test builds only).
Instead of copying the tree at each fsync it writes down every write,
truncation, creation, rename, removal and fsync in order, so any number of
threads may work meanwhile and the power can be cut after any step. All of them
go through `stratadb_common::fsutil`; after each recording the test compares the
record with the real directory, so a change that bypasses it fails the test.

Workload: four writers of two tenants, two of them with idempotency keys;
explicit flushes (and WAL syncs with `async`), merges, retention for one of the
tenants, two backups, and a reader, each on its own thread, for half of the
recordings together with the engine's background thread. Every second seed has
an ingest region of 64 KiB and a background region of 1 MiB, so that many merges
are put off and writes wait for flushes. Then the engine is
closed and a second one goes on in the same directory with half as many batches:
- after a clean shutdown, so that it leaves out the fsyncs of ADR-0072;
- or, in two of three encrypted recordings, after a data key rotation at rest.
  It rewrites everything under the new key while all the others work, and the
  old key is removed afterwards: no file may need it any more (ADR-0070).

Three recordings per seed: the second and third go on from a disk the one before
could have left, either after a power cut or after a process crash, whose
un-synced writes the next cut can still take. Every durability mode runs with and
without encryption, with WAL formats 3 and 2.

The disk after a cut: an fsync covers the writes to its file that returned
before it started; a directory fsync covers the names changed in that directory
before it started. Everything else is, independently per file, kept, lost, kept
up to one write (torn at a sector boundary), or mixed sector by sector; and,
independently per group of related names, kept up to one of the changes. Some
disks instead keep name changes in the order of a journal, or all names and no
un-synced contents, or the reverse.

Checked on each disk, against what the threads knew at that step:

| Invariant | How |
|---|---|
| Acknowledged batches are there once, whole, with their sequence number | `sync`, `group_commit`: all; `async`: those covered by a flush, WAL sync or backup that returned |
| So is what a reader saw | `sync`, `group_commit` |
| Unacknowledged batches are whole or absent; no sequence number is missing below the last without a reason | all modes |
| Rows deleted by retention stay deleted; the other tenant's old rows stay; the policy survives | after `enforce_retention` or `set_retention` returned |
| Every file the manifest names is there; nothing is quarantined; a second recovery finds the same and has nothing to clean up | each disk opened twice |
| A backup that returned verifies; one that did not is absent, or published and complete | each disk |
| Retries get the original receipt; writes, flush, merge, retention, repeated backups, restores, a rewrite under one more data key with the removal of all older ones, and a clean restart work | every 9th disk |

`STRATADB_POWER_CUT_SECONDS=<n>` makes each of the three tests go on with new
seeds for that long. The short version uses seed 1 for `sync`, 2 for `group_commit`
(small memory regions, as with every even seed) and 3 for `async`. A failure
prints the seed, the step with the operations before it, and how the disk was
chosen, and keeps that disk in the temporary directory.

Defects put in on purpose, one at a time, in a copy of the source; each run used
one seed of the short version unless noted:

| Defect | Noticed by |
|---|---|
| WAL: commit without the fsync; rotation without the fsync, or with it after the new segment exists; new segment's header or name not fsynced | `sync`, `group_commit`, `async` |
| WAL: frames written during a group's fsync count as durable | `sync`, `group_commit` |
| Segment, manifest or `KEYRING` written without its fsync; segment, manifest or new directory without the directory fsync; manifest renamed before its fsync | all three |
| WAL files deleted before the manifest that covers them | all three |
| Memtable frozen without the write gate; idempotency keys missing from flushed segments | all three |
| Replaced segments struck from the manifest before their deletion is durable, by a merge | all three |
| The same, by recovery | `group_commit`, `async` |
| Backup: files, directories or the final name not fsynced | all three |
| Opening after a crash: parent of the data directory, backup or restore not fsynced | `names_left_by_a_killed_process` |
| Opening after a crash: `segments/` not fsynced | `names_left_by_a_killed_process`, `recovery_makes_durable_what_it_relies_on` |
| Opening after a crash: the data directory not fsynced; the last WAL segment or `wal/` not fsynced before the segment is reused | `recovery_makes_durable_what_it_relies_on` |
| Opening after a crash: the last WAL segment not fsynced before a new one is created | `group_commit`, `async` (not with every seed) |
| WAL reclaimed one record too far; manifest claims records that arrived after the flush began; torn WAL tail left in place | all three |
| Manifest overwritten in place; retention policy kept only in memory; idempotency keys dropped by a merge | all three |
| Backup without the flush before it | all three |
| Merge inputs deleted before the manifest commit; flush boundary read before the write gate; segment id not advanced by a merge | the threads themselves, before any power cut |
| Truncated WAL tail not fsynced | nothing: opening fsyncs the same file again before it is used |

Long version (`STRATADB_POWER_CUT_SECONDS=1200`, seeds 2000–2002 in each mode;
macOS, debug build, 28 minutes on a busy machine). It ran before the second
engine, the data key rewrite and the small memory regions were part of the
workload:

| Mode | Recordings | Steps | Cuts | Recovered disks | of them used further | Result |
|---|---|---|---|---|---|---|
| `sync` | 36 | 24 965 | 2 371 | 7 113 | 790 | ✅ 0 violations |
| `group_commit` | 36 | 25 252 | 2 358 | 7 074 | 786 | ✅ 0 violations |
| `async` | 36 | 22 742 | 2 362 | 7 086 | 787 | ✅ 0 violations |

With all of these (`STRATADB_POWER_CUT_SECONDS=420`, seed 5000, small memory
regions, 15 minutes):

| Mode | Recordings | Steps | Cuts | Recovered disks | of them used further | Merges put off | Result |
|---|---|---|---|---|---|---|---|
| `sync` | 12 | 16 237 | 803 | 2 409 | 267 | 3 049 | ✅ 0 violations |
| `group_commit` | 12 | 15 753 | 811 | 2 433 | 270 | 2 758 | ✅ 0 violations |
| `async` | 12 | 15 189 | 803 | 2 409 | 267 | 3 601 | ✅ 0 violations |

The seed fixes the choices, not the interleaving of the threads: another run
with the same seed records other steps.

Found and fixed by this simulation: a process killed between `mkdir` and the
fsync of the parent leaves a directory whose name is not durable. The next
process found it there and went on; power loss then took the data directory with
acknowledged writes, or a backup or restored database reported as complete. See
the last row of the next section's table.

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
| the parent of the data directory, or of a backup or restore destination | the directory lost by name with everything in it: acknowledged writes, or a backup reported as complete | found by `power_cut.rs` ("backup is lost"); all three in `names_left_by_a_killed_process` |

The last row has a test of its own. `names_left_by_a_killed_process`
(`power_cut.rs`) kills a process after every single create, rename and removal
of opening a new database, writing, backing up, restoring into new directories,
a clean shutdown, and writes after the next, quick start; a second process does
the same again, and then only what was synced is on the disk. Its writes, its
backup and its restored database must be there. With encryption there is a new
data key between shutdown and start. `strata-server token create` has the same
test: `a_killed_token_command_takes_nothing_with_it` (`shared_directory.rs`).

### Clean shutdowns (`startup.rs`, ADR-0072)
After a clean shutdown the next open skips all fsyncs of the table above.
These tests record across several processes of one directory without a break, so
a skipped fsync whose work nobody did shows up as lost data.

| Test | Workload | Recovered states | Result |
|---|---|---|---|
| `power_loss_across_clean_shutdowns` | 12 rounds of open, write, flush or compact, and close or kill (every 4th), in `sync` and `async`; power lost at every fsync and after every close | 1 900 at 380 crash points | ✅ 0 violations |
| `a_clean_shutdown_syncs_the_directories_that_changed` | a tenant directory that exists without its fsync, then a clean shutdown and more writes | 66 at 11 | ✅ 0 violations |
| `a_clean_shutdown_retires_a_large_flushed_wal_segment` | the rotation and deletion of a 9 MiB WAL segment during `close` | 60 at 15 | ✅ 0 violations |

`a_clean_start_after_everything_was_changed` (`power_cut.rs`) does the same after
a retention run, a merge, a data key rotation, a rewrite under the new key, a
quarantined file and a restored backup: a clean shutdown, a quick start and more
writes, with the power cut at each step from there on. 0 violations.

Defects put in on purpose, and what noticed them:

| Defect | Noticed by |
|---|---|
| `close` does not fsync the directories that changed | `a_clean_shutdown_syncs_the_directories_that_changed` (44 of 66 states) |
| every open skips the fsyncs, also after a kill | `power_loss_across_clean_shutdowns` and four other tests |
| open leaves the mark in place | `power_loss_across_clean_shutdowns`, `a_mark_that_does_not_fit_is_ignored` |
| any mark counts, whatever it says | `a_mark_that_does_not_fit_is_ignored` |
| a tool that changes the directory leaves the mark | `a_mark_that_does_not_fit_is_ignored` |
| a rewrite under a new data key leaves the old files listed as obsolete | `a_clean_start_after_everything_was_changed`, and all three modes above |
| a rewrite under a new data key does not fsync `wal/` before it returns | nothing: `remove_unused_data_keys` fsyncs all directories itself before it removes a key |
| the mark is written although the WAL was not synced | `a_shutdown_that_cannot_sync_leaves_no_mark`; **not** by the power-loss tests, because dropping the engine syncs once more |

The random kills and cuts of `power_cut.rs` rarely meet the few steps in which
recovery acts on something un-synced: without the fsync of the data directory at
open they found nothing in seven attempts. So
`recovery_makes_durable_what_it_relies_on` takes them in turn: a process that
writes, flushes, sets and enforces retention and merges is killed after every
name change and every WAL write (79), and the power is cut after every fsync
and acknowledgement of the next process, from the first step of its recovery
(2 881 disks with only what was synced; with
`STRATADB_POWER_CUT_SECONDS` also with encryption, and three random disks per
cut).

**Not covered:** an fsync that fails and leaves the data only in the page cache,
followed by a restart and a power cut. The engine stops at the failed fsync
(`tests/io_write_faults.rs`), but on Linux an fsync by the next process may then
succeed without writing the data.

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

## Audit log — `apps/stratadb-server/tests/audit_crash.rs`
Workload: records with increasing numbers, about five per file, the newest two
finished files kept (ADR-0069). Checked after each crash: the log verifies as it
is; every acknowledged record is there unless its file was removed with a record;
at most the one being written is there besides; every end that was cut off is
kept in a file of its own and reported once, with its size and hash. Then a
process that only appends and one that rotates write on, and the same holds.

| Crash point | Failpoint | Left behind | Status |
|---|---|---|---|
| Half a record written (the 1st, the 20th) | `audit::torn_write` | torn end, moved to a `.torn` file and reported | ✅ |
| Record written, not fsynced (1st, 20th) / fsynced | `audit::before_sync`, `audit::after_sync` | a complete record that was not acknowledged | ✅ |
| Finished file has its name, `audit.log` not replaced (1st, 4th rotation) | `audit::rotate::after_link`, `audit::rotate::before_rename` | one file with two names, counted once; `audit.log.tmp`, deleted | ✅ |
| `audit.log` replaced, directory not fsynced (1st, 4th) | `audit::rotate::after_rename` | a new file with only its first record | ✅ |
| Record about a removal written, file not deleted (1st, 3rd removal) | `audit::prune::after_record` | the file, still in the chain; removed later with another record | ✅ |
| File deleted, directory not fsynced (1st, 3rd) | `audit::prune::after_delete` | nothing | ✅ |
| Torn end copied, not renamed / renamed | `audit::tail::before_rename`, `audit::tail::after_rename` | the end, still in `audit.log`; copied again under the same name | ✅ |
| Torn end cut off, not reported | `audit::tail::after_truncate` | the copy, whose number shows that its record is missing | ✅ |
| The record about the torn end is torn itself, or not fsynced | `audit::torn_write`, `audit::before_sync` | two copies in one record; a complete record | ✅ |

The same points as errors in a process that lives on (a full disk), in
`a_step_that_fails_is_done_later`: a record that cannot be stored and a torn end
that cannot be moved refuse the record; a rotation or a removal that fails does
not; the next record finds an intact log and finishes the work.

Power loss, with the simulation above (`simfs`): `power_loss_at_every_fsync` cuts
power at every file and directory fsync of 20 records with three torn writes and
their repairs, four rotated files or more and their removal (durable-only,
everything, and two random states each); `power_loss_while_removing_many_files`
does the same while four files are removed at once (eight random states each);
`power_loss_while_repairing_a_torn_end` while an end that had reached the disk is
moved (40 random states before each fsync of `audit.log`, 4 elsewhere; the end is
on disk in every one of them);
`power_loss_after_a_crash` restarts from a selection of the points of the first
test, mostly those with a record that was written and not fsynced, and cuts power
again under the second process.

`apps/stratadb-server/tests/shared_directory.rs`: the audit log and an encrypted
database at work in one data directory, on two threads, recorded with
`simfs::journal` through a data key rotation and a clean restart. After a cut at
every 5th step (only-synced and one random state) every acknowledged batch and
record is there, and both go on.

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
