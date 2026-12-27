# ADR-0066: Queries over their memory limit continue on disk

- **Status:** Accepted; off by default until it has been benchmarked
- **Extends:** ADR-0030 (memory hierarchy), ADR-0043 (sorted runs), ADR-0045
  (partial results per segment), ADR-0028 (the executor knows no file formats).
- **Spec references:** STRATA-SYS-09-002/011, STRATA-SYS-14-001,
  STRATA-ARCH-01-003; Appendix E (no optimization may change results).
- **Format:** none. Temporary files are not a persistent format: one query
  writes and reads them, and nothing reads them after a restart.

## Context
A `GROUP BY` with many groups, or an `ORDER BY` without a small `LIMIT`, holds
all its groups or rows in memory. Beyond the memory limit it failed with
`MEMORY_LIMIT_EXCEEDED`, and the user could only ask for less.

## Decision
### Rows go to disk, not split sums
The usual way (write partial states when memory is full, start again, merge the
parts) adds floating-point numbers in another order, so a sum would depend on
the memory limit. Instead, when the group table may not grow any further:
- **the groups in it stay** and go on aggregating in memory;
- **rows of other groups go to disk**: key and argument values, partitioned by 4
  bits of the key's hash, each with its place in scan order.

At the end each partition is replayed on its own: the same additions in the same
order, with the same partial result per segment as in memory. A partition that
does not fit is split by the next 4 bits, at most 5 times (16⁶ parts); then the
query fails with the limit error.

States are written only where memory adds up states too: the partial result of
a segment (`Closed`), and the table when even the groups held must go (`Open`:
the state so far, which rows of the group may follow). Once a segment has
spilled, every partial result of the query goes to disk, in segment order.

### Order of the output
Every group carries `(segment, rank in it)`, its place in first-seen order. The
result rows of the partitions pass through the external sort below with that as
the last key. So groups come out first seen first without `ORDER BY`, and ties
are in that order with it.

### Sorting
Rows are sorted and cut to the `LIMIT` when they reach their share of the
memory, and written as a run. Runs are merged with the loser tree of ADR-0043,
earlier rows first on ties. At most 64 blocks are open at once, fewer when they
would take over a quarter of the limit; more runs are merged in passes. All runs
of a query share one file, and each pass writes one new file.

### Errors
`min` and `max` over values that cannot be compared fail only when two of them
meet, which for a row on disk is at the replay. The replay reports the earliest
such error in scan order. When the scan itself stops at a wrong value, what was
written, that row included, is replayed first, to see whether an earlier row or
an earlier aggregate of the same row fails.

### Memory
Of the lowest limit above the query, the largest batch of every worker and the
write buffers are set aside first, with fewer workers if there is no other way
(at least an eighth is left for groups and rows). Finished partial results may
hold half of the rest. A worker whose next batch does not fit puts its own state on
disk and then waits for the other workers of the query to give memory back;
it fails only when none is left that could. A replayed partition may take half of the limit and
result rows a quarter. If other queries hold the memory, a partition is split to
go on in what is left; one that is small already (a sixteenth of the limit)
waits for memory like any query and then fails with a retryable error. The lists of where blocks are count as memory too, beyond
their first MiB: a query that writes too much for its limit to keep track of
fails with the limit error.

### Layers
`stratadb_common::spill` has two traits: a store that creates files, and a file
that appends and reads blocks of bytes. `stratadb_storage::spill::SpillArea`
implements them. The executor gets a store in `QueryOptions::spill` and never
sees a path. An aggregate is made spillable by one arm in each of three matches
(`exec/spill/codec.rs`), which name every aggregate, so a new one does not
compile without a decision.

### States that hold values
`count(DISTINCT x)` and `approx_top_k` (ADR-0064, ADR-0065) are written as their
values, with the counters and the floor of the second. Read back or merged, a
state asks for every growth before it, as in memory.
- **A growth refused in the middle of a chunk** puts the table on disk (`Open`),
  and after it the rows of the chunk with the aggregates they were not folded
  into yet. No value is counted twice or left out.
- **Scans in waves** number their segments through, so the partial results of all
  waves, and the errors found in merging them, keep their place in scan order.
- **One group** whose values do not fit is the limit error.

### HAVING, DISTINCT and system tables
- `HAVING` (ADR-0074) is checked on each replayed partition, before its rows are
  sorted, cut to the `LIMIT` or written to a run. `SELECT DISTINCT` is a
  `GROUP BY` here too.
- The rows of a system table built for the query (ADR-0067) stay in memory. What
  they take is not there to divide between batches, groups and rows.

### Files (`<data_dir>/spill/spill-<16 hex>.tmp`)
- Mode 0600, never fsynced, a CRC-32C on every block over its offset and bytes.
- **In an encrypted database** every file is sealed (AES-256-GCM) under a key
  of its own that exists only in the memory of the process.
- Removed when the last handle is dropped, so with the query, however it ends.
  What a killed process left is removed when the database is opened, by that
  exact name pattern only.

### Limits
- `[limits] spill_max_bytes_per_query` (0 = off, the default) and
  `spill_max_bytes_total` count bytes on disk at a time.
- Nothing is written once free space is within a quarter of the engine's disk
  reserve: ingest must not stop because of a query.
- Cancellation and the deadline are checked before every block. File
  work happens where the query runs, on the blocking and scan threads.

## Equivalence
- `query/tests/spill.rs`: fixed and random queries over random data, at limits
  down to 160 KiB, with one and several workers and with the partial cache,
  compared with the query in memory by the printed form of every value (each bit
  of a float); the same errors; pages and streams; cancellation, timeout, device
  failure at the first block, in the middle and near the end; damaged files.
- `storage/src/spill.rs`, `storage/tests/crash.rs::killed_while_spilling`.

## Consequences
- Without a store the cost is a branch per chunk and per new group.
- A result that itself is over the limit must be streamed (`"stream": true`),
  paginated or limited; the error says so.
- Rows on disk take more room than states: a query with few rows per group
  writes about its input's key and argument columns once, twice when partitions
  are split.
- Replay and the last merge run on one thread.
- With a store, a query may spill, or use fewer workers, a little before it
  would have failed: half of the room is kept for groups still being built.
- When several rows would fail with different errors, a parallel scan reports
  whichever stops it first, as it does in memory.
- An `ORDER BY … LIMIT` that spills finds the row it can stop at later, or not
  at all, and may read more segments than in memory. Its rows are the same.

## Alternatives rejected
- **Partial states only** (as described above): smaller files, but other last
  bits of `sum` and `avg`, against Appendix E.
- **A sequence number per row and one external sort by key:** exact too, but
  every row goes to disk, also of the groups that would have fitted.
- **The segment or WAL format for temporary files:** both promise to be
  readable for years, which nothing here needs.
