# ADR-0071: Background work in bounded steps

- **Status:** Accepted
- **Spec references:** §10.4, §16; STRATA-SYS-01-021 (I/O and CPU budget for
  compaction), VIII.5.2 (`merge_memory_limit`)
- **Extends:** ADR-0020 (compaction and retention), ADR-0030 (memory regions),
  ADR-0059 (write throttle, flushes first)
- **Format:** none

## Context
Found by reading the code, and reproduced by the tests named below:
- **Retention could be stuck for good.** It rewrote all fully expired segments
  of a tenant in one step that kept no row, and reserved memory for all of
  their rows. A backlog larger than the background region (a first policy on
  old data) was refused. The pass ended there, tenants sorting later were not
  looked at, and the same plan failed again a minute later. A damaged segment
  had the same effect.
- **A retention pass ran to its end** whatever flush was due.
- **A merge group larger than the background region** was postponed at every
  pass, forever. So was every group with one segment that does not fit.
- **One failing merge** ended the pass for the tenants after it.
- **Index builders** (Bloom, trigram, statistics, distributions) were in no
  region (ADR-0030, "Not yet").
- **Compaction had a write limit only.**

## Decision
### Retention: drop, then rewrite
- **Drop.** Segments whose rows are all expired leave the manifest in one
  commit, for all tenants together: moved from `segments` to
  `obsolete_segments`. Nothing is read, written or reserved. Their files are
  deleted like those of any replaced segment, after the commit.
- **Why they were rewritten before:** only because one primitive did
  everything. The rewrite read every row to count it and produced no output;
  the row count is in the manifest. What has to outlive the rows is there too:
  `flushed_through_seq` (sequence numbers) and `next_segment_id`.
- **Idempotency keys:** unchanged. A rewrite without output had no footer to
  put them in, so they were already lost with the segment at the next restart
  (ADR-0020). The running engine still knows them.
- **Rewrite.** Segments with some expired rows are rewritten one at a time.
  Tenants take turns, starting after the tenant served last. The manifest lock
  is taken per segment, and the policy read again under it, so that a legal
  hold set meanwhile is respected.
- **A segment that does not fit the region, or fails,** is skipped, counted
  and tried again by the next pass; the others go on. One that never fits is
  dropped when its last row expires. Until then its expired rows stay: a
  warning names `merge_memory_ratio`. It is tried again behind the other
  segments of its tenant: passes can keep ending after one attempt, and it
  would take every turn of the tenant.
- **Early end.** As for compaction, a pass ends after the rewrite in progress
  when foreground work waits, a flush is due, or the engine closes, and goes on
  after the flush instead of a minute later. Each pass attempts at least one
  rewrite. Deleting obsolete files stops in the same way, but not before 64
  files, or an eighth of those that are due, are gone: with less, files would
  pile up under steady ingest, where a flush is always due.

### Merges that fit
- **Group size** is limited by the background region besides `max_inputs` and
  `target_segment_bytes`.
- **A segment that needs more than half of the region** is no candidate: two
  of them can never be merged.
- **Two segments can need more together** than the sum of what each needs: the
  statistics take memory for the keys of one times the rows of the other. When
  the first two of a group do not fit, the group starts again at the second.
- **A failing group** does not stop the others; the pass returns the first
  error at its end.
- **A failing rewrite removes its output.** The pass goes on, and the next
  rewrite takes the same segment id. An output left behind would then look like
  an allocated segment, which recovery moves to `quarantine/` and keeps.
- **The manifest lock** is taken per merge, not per pass.

### Memory of the index builders
- **The estimate** (`stratadb_segment::index_memory`) follows the builders'
  structures. Its inputs are rows, attribute values, keys and body text, from
  the footers before a merge reads anything, and from the rows once they are
  in memory. A test compares it with the peak memory of processes that build
  the indexes (`tests/index_memory.rs`). One run on macOS, in MiB, 150 000 rows
  each: distinct ids 15.0 allocated and 18.7 estimated, 13 attributes 36.5 and
  63.3, ASCII text 5.8 and 20.4, text outside ASCII 51.7 and 140.9.
- **Region:** background, for rewrites and flushes alike. Both run on the
  maintenance thread, one at a time. The ingest region stays exactly the
  memtables' bytes, so what a flush releases is what writers reserved.
- **Rewrites** reserve it together with their rows and are postponed without
  it.
- **Flushes never ask.** They track it without a limit check. A flush that
  waited for the region would hold back the memory that ingest waits for. The
  region can therefore be over its limit for the length of a flush.
- **Index verification** (`indexes --verify`, rebuilds) tracks one segment at a
  time, without a limit check: an operator asked for it.

### Read and CPU budgets
- **Settings:** `merge_max_read_bytes_per_sec` and `merge_max_cpu_percent` (of
  one CPU), both 0 = unlimited by default, for compaction and retention.
- **Paid afterwards.** The write throttle sleeps while it holds the manifest
  lock, with a bypass. These budgets do not: a rewrite runs at full speed, is
  charged for what it used, and the next one waits, without any lock, until it
  is paid. The time the rewrite took counts, so work slower than the budget
  never waits. The token bucket is that of ADR-0059, with nanoseconds as bytes
  for the CPU.
- **Consequence:** they hold on average. The burst is one rewrite, at most
  `target_segment_bytes` (64 MiB) of files.
- **Foreground:** a flush that is due, a waiter for the manifest lock and
  shutdown end the wait and the pass. The debt remains, unlike with the write
  throttle, or frequent flushes would undo the budget.
- **Behind:** while some tenant has more small segments than one merge takes
  (`max_inputs`, 32), both budgets are suspended and the debt is dropped.
- **Not covered:** `strata upgrade` and index rebuilds. An operator started
  them, and they hold the lock from the first segment to the last.

### Observability
`EngineStats::maintenance`, and the series in `docs/operations/metrics.md`:
postponed for memory, split for memory, passes paused, retention failures,
segments dropped, and rate, use and waiting time of both budgets.

## Crash safety
The order is unchanged: replacement durable, manifest commit, visible set, then
deletion. The new transition is the drop commit (`retention::after_drop_commit`).
`crash.rs::crash_during_retention` kills a retention run at eleven points.

## A second size level: not now
Compaction never merges a segment of 16 MiB or more. For a tenant that writes
for months:

| Stored per day | Final segments per day | After a year | Manifest |
|---|---|---|---|
| 1 GiB | 16–64 (64 to 16 MiB each) | 5 800–23 400 | 3–22 MiB |
| 10 GiB | 160–640 | 58 000–234 000 | 27–216 MiB |

The table is computed, from 490 bytes per manifest entry (a flushed segment) to
970 (one merged from 32), both measured.
- **Manifest:** it is written and fsynced whole at each flush, merge and drop,
  and refused above 256 MiB when read. That is the first limit met.
- **Open files:** no problem; the descriptor budget closes cold ones.
- **Start-up:** every segment is opened and its footer read and decoded, one
  after the other. Measured with a release build on directories of copies of
  one segment (82.8 KB, footer 14.6 KB): 1.2 billion instructions and 0.35 s of
  CPU for 1 000 segments, 11.2 billion and 5.6 s for 8 000. With a machine load
  of 43 to 60 that was 1.3–5.7 s and 34–36 s of wall time. So a year at
  1 GiB/day costs up to 16 s of CPU at each start.
- **Memory:** footers stay in memory with their index filters: 591 KB for a
  segment of 19.8 MB (app-logs profile), and 3.0–3.3% of each of three such
  files. That grows with the data, not with
  the number of files; merging would not change it.
- **Why not simply merge up to 256 MiB:** a rewrite holds all rows in memory,
  estimated at three times their encoded size, and the same thread runs the
  flushes. Such a merge needs gigabytes of the background region, and no flush
  runs meanwhile, so writers are refused after 5 s. ADR-0059 already reports
  24–47 s for 123 MiB on a loaded laptop.
- **What it needs first:** a merge that streams (inputs read by row range), or
  a flush thread of its own; then a manifest of deltas.

## Alternatives rejected
- **Expired segments in batches that fit:** still reads data only to drop it.
- **Keep idempotency keys of dropped segments:** needs a manifest field (a
  format change), or a rewrite of some other segment.
- **Let a rewrite that never fits exceed the region:** the process budget is
  shared, so ingest and queries could be refused for a rewrite.
- **Sleep during a merge, outside the lock,** by reading the inputs before
  taking it: smoother, but two passes could then rewrite the same segments,
  and the rows stay in memory while it sleeps.
- **Sleep during a merge, under the lock,** as the write throttle does: every
  bypass would be a budget that does not hold.

## Not done
- Rewriting a segment that does not fit in parts, with several outputs in one
  commit.
- A segment at the edge of the retention period is rewritten at every pass that
  finds expired rows in it, each minute under steady ingest. Rewriting only
  when enough rows are expired would save most of that; it changes how promptly
  rows disappear.
- One damaged small segment still fails its own tenant's merges at each pass.
- Buffers of the segment encoder are not tracked.
- A call of `POST /admin/compaction` waits for the budgets, too, and occupies a
  blocking thread meanwhile.
