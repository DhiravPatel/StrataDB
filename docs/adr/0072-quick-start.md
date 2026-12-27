# ADR-0072: Quick start: clean-shutdown mark, segments and WAL records opened by several threads

- **Status:** Accepted
- **Spec references:** §9 (recovery), Appendix E (durability rules)
- **Extends:** ADR-0009 (durability), ADR-0017 (synchronous engine), ADR-0027
  (I/O engine), ADR-0035 (lifecycle states, unchanged)
- **Format:** none. The `LOCK` file, empty until now, may hold a short text that
  every version may ignore or lose.

## Context
Opening a database read each segment's header, trailer and footer one after
another, decoded the WAL one record at a time, and did four fsyncs (the data
directory, `segments/`, `wal/`, the last WAL segment) even if nothing needed
them. A clean shutdown could leave a whole WAL segment (64 MiB by default) of flushed records,
which the next start read only to skip them.

The four fsyncs are needed after a process was killed. What it wrote but did not
sync is visible to the next process, which builds on it (it deletes files and
acknowledges writes), while power loss can still take it. The power-loss
simulation found a lost database for each of the four when it is left out
(docs/testing/crash-matrix.md). A fifth, of the directory that holds the data
directory, is needed for the same reason: a killed process may have created the
data directory without making its name durable. It came with the simulation of
concurrent power cuts, after the measurements below.

## Decision
### The mark of a clean shutdown
`Engine::close`, after the WAL is synced:
1. starts a new WAL segment and deletes the old ones if all records are in
   committed segments and the active one is larger than 8 MiB (by the same
   `reclaim_through` as after a flush);
2. reads the state of the data directory, `segments/`, `wal/` and the last WAL
   segment: inode, change time (ns), size;
3. fsyncs each of the three directories whose state is not the one it had when
   this process had finished opening the database;
4. writes that state to `LOCK`, which it still holds locked.

`Engine::open`, after taking the lock, compares the mark with the state now, then
truncates `LOCK`. Only if the whole file is exactly the expected text does it
skip the five fsyncs (`OpenReport::clean`, and `after_clean_shutdown` in the
log).

A command that changes files without an engine (`strata keys rotate-kek`,
`rotate-dek` and `rewrite`, `strata wal truncate-damaged`) takes the same lock with
`acquire_lock`, which truncates `LOCK` too. The change times would already tell
that something happened, but some file systems keep them only to a few
milliseconds.

A failure in steps 1 to 4 is logged and leaves no mark. The shutdown still
succeeds: the data was safe before step 1. A failed engine leaves no mark either.

### Why each skipped fsync is not needed
A skipped fsync could only matter for a change that is visible but not durable.

| Skipped | Who made its last changes durable |
|---|---|
| the directory that holds the data directory | the open that created the data directory, or the first one that was not clean. Renaming the data directory moves its own change time, so the mark no longer fits |
| data directory (`MANIFEST`, `KEYRING`, `segments/`, `wal/`, `quarantine/`) | the open before (it fsynced it, or was clean itself), every manifest commit since, and step 3 if anything changed |
| `segments/` (tenant directories) | `create_dir_durable` for each, and step 3. Without step 3 one case was open: a tenant directory whose fsync failed exists, so creating it "again" succeeds without one |
| `wal/` (segment names) | every rotation and reclamation, and step 3 |
| last WAL segment | `Wal::sync` in `close`; rotation syncs a segment before the next one exists |

- **Changes after the mark.** An entry cannot be created, renamed or deleted, nor
  a file be written, without the change time of the directory or file moving, and
  no system call sets it. A new KEYRING after a key rotation, the manifest of a
  rewrite under a new data key, and files moved to `quarantine/` for the first time
  are such changes. What happens only inside a tenant's directory or
  `quarantine/` does not show in the mark and need not: an open never relied on
  an fsync of these at the start, because a segment counts only once a manifest
  names it, and both flushes and rewrites fsync the directory before that. A copy or a restored backup has other inodes. In all
  these cases the mark does not fit and the open does every fsync. That includes
  a process of an older version, which does not know the mark.
- **The next process is killed.** It removed the mark before it changed anything,
  and the process after it sees that, because the page cache survives a kill.
- **Power loss.** Neither writing nor removing the mark is fsynced, so after power
  loss there may be no mark, a torn one, or one that had been removed. The first
  two mean the fsyncs are done. The third may even fit, and that is harmless:
  after power loss everything visible was read from the disk, so there is nothing
  that an fsync would add.
- **What is not skipped:** every check. The WAL is read and verified, a torn tail
  is truncated, unreferenced files are removed or quarantined, and those steps do
  their own fsyncs as before. An encrypted database still starts a new WAL segment
  (a new frame key) at each open, with its fsyncs.

### Segments
- **One read instead of four.** A file of up to 64 KiB is read whole. Of a larger
  one the header and the last 64 KiB are read, and the rest of the footer only if
  it is longer than that. The checks and their order are unchanged. If such a read
  fails, exactly the header, trailer and footer are read as before: a bad sector or a
  damaged encrypted block that holds only rows fails the queries that need
  it, not the start.
- **Up to 8 threads**, one per 8 segments (`stratadb_common::ordered::try_map`).
  They take entries in manifest order and always finish the one they took. So
  every entry before a failing one has its result, and the reported error is that
  of the first bad segment in the manifest, as with one thread. The threads exist
  only during the open, and all reads go through the I/O engine and its limits.
- **Everything is still checked before the database is ready:** every file the
  manifest names exists, its header, trailer and footer checksum are right, and it
  is the segment the entry describes. Nothing moved to first use.
- **The file cache** closes 1/16 of its budget at once instead of searching the
  oldest file at every open beyond the budget.

### Filters
Bloom filters, trigram filters, statistics and sketches were already decoded on
first use, charged to the cache memory then. A damaged one is ignored with a
warning and the query scans. Their bytes are in the footer, under its checksum.
Not reading them at open would mean checking the footer without them, and that
needs a format change. With one read per file they cost no extra call.

### WAL replay
Checking frames stays on the opening thread and in order. Decrypting and decoding
the records (85% of the replay in a profile of 500,000 rows) run on up to 8
threads, not more than the effective CPUs, for a window of at most 4 MiB of
payload plus one record. Then the window is applied in sequence order
(`Wal::open_with`). Decoded rows go into the memtable anyway, so the window is
the only extra memory. The outcome is that of a replay record by record: the first
bad record is reported, also before damage that is found behind it.

The order of the recovery steps, quarantine and the lifecycle states are unchanged.

## Consequences
Measured with `strata-bench startup --open` (docs/benchmarks/harness.md) on one
developer machine (Apple silicon, 10 CPUs, APFS, release build, warm page
cache), the build before this change and this one in turns on clones of the same
directory. Other builds and tests ran all the time, so there are two rounds: at a
load average of 150 to 280, and of 45 to 60. Times only compare the two builds
of one round. Calls and bytes are exact; instructions are those of the second
round.

| Database | Open, median ms, high load | lower load | Instructions per open and close, millions | Reads | Fsyncs |
|---|---|---|---|---|---|
| 10 segments, clean shutdown | 72.5 → 7.6 | 1.9 → 1.8 | 11.1 → 11.1 | 42 → 12 | 4 → 0 |
| 300 segments, clean | 287 → 154 | 91 → 74 | 190 → 174 | 1 202 → 302 | 4 → 0 |
| 3 000 segments, clean | 1 762 → 538 | 1 076 → 284 | 1 692 → 1 406 | 12 002 → 3 002 | 4 → 0 |
| 6 segments, 44 MiB of flushed WAL, clean | 39.6 → 3.3 | 34.2 → 1.6 | 44 → 9 | 26 → 20 | 4 → 0 |
| 300 segments, killed | 353 → 269 | 104 → 37 | 205 → 176 | 1 202 → 302 | 4 → 4 |
| 500 000 rows in the WAL, killed | 9 400 → 3 844 | 4 338 → 1 187 | 6 676 → 7 209 | 42 → 12 | 4 → 4 |

- The skipped fsyncs only save time while something else writes to the device. On
  a calm one an fsync with nothing to write costs next to nothing, and a small
  database opens as fast as before.
- Decoding on several threads costs CPU: 0.86 s → 0.90 s for the last row, and
  1.08 s → 1.38 s at high load.
- Reading small files whole reads more bytes: 5.9 MB → 8.1 MB at 300 segments of
  about 12 KB.
- At 3 000 segments a part of the gain is 42 MB of flushed WAL that is no longer
  read.
- Reads of a cold disk were not measured.
- `close` does up to three more directory fsyncs when something changed, and
  sometimes a WAL rotation. They replace those of the next open.
- An open still grows with the number of segments: every file is opened, and
  every footer is read, checked and kept in memory.

## Alternatives
- **An fsynced mark:** costs what it is meant to save, and gains nothing (see
  "Power loss").
- **A mark without directory state** (a plain "clean" flag): a file changed by hand
  or by a tool between two runs would go unnoticed.
- **Opening segments on first use:** a missing or damaged file would only show up
  in a query. Open keeps failing instead.
- **Footers cached in one file:** a second source of truth that must be kept in
  step with the manifest. Not needed for the sizes measured.
