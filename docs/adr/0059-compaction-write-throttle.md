# ADR-0059: Compaction write throttle with foreground bypass

- **Status:** Accepted; corrected 2026-12-25 (automatic flushes and the
  `async` WAL sync, see "Automatic flushes")
- **Spec references:**
  - STRATA-SYS-04-022: compaction write bandwidth is limited by a token
    bucket (`merge.max_write_bytes_per_sec`, default 50% of the measured
    device write bandwidth), with a dynamic increase when foreground load
    is low; the setting reloads live;
  - STRATA-SYS-01-021: token-bucket I/O and CPU budget for compaction
    (the tail cause "compaction bursts");
  - STRATA-SYS-04-020: writers write in pieces of at least 1 MiB.
- **Extends:** ADR-0017 (synchronous engine), §16.3 (the rewrite safety
  protocol, unchanged).
- **Format:** none. Throttled and unthrottled writes produce identical
  bytes; only their pacing differs.

## Context
- **Bursts:** background rewrites (compaction, retention rewrites,
  upgrades, index rebuilds) write their output segment in one burst: a
  single write call, then an fsync. On a slow or shared device that burst
  competes with WAL fsyncs and query reads.
- **The constraint:** a rewrite holds the manifest lock from planning to
  commit. Flushes serialize on that lock, and so do retention changes and
  reads, and backups. So pacing the write naively would stall flushes
  (and with them ingest backpressure) for as long as the paced write
  lasts.
- **Another blocker the work exposed:** `Engine::stats()` also took the
  manifest lock. A `/metrics` scrape, and the HTTP `GET /retention`
  handler on an async worker, would wait for the whole paced rewrite.

## Decision
### Pacing
- **`stratadb_common::ratelimit::RateLimiter`:** a token bucket over bytes.
  - The rate is live (0 = unlimited) and seen by waiting callers within a
    50 ms slice.
  - A burst allowance accumulates while idle.
  - A caller takes its tokens at once, into debt if needed, then waits:
    callers queue fairly, and the debt is bounded by their request size.
  - A per-call `bypass` closure ends a wait and forgives the debt.
  - Time comes from a `Clock`, so the tests run on a manual clock.
- **`write_segment_throttled`:** writes the file in 1 MiB chunks, taking
  tokens before each. It returns the write and fsync time (excluding
  waits), the wait time, and whether it was bypassed. After a bypass the
  rest is written unthrottled. `write_segment_io` delegates to it with no
  throttle.

### The rate (`stratadb_storage::throttle::MergeThrottle`)
- **Setting:** `merge_max_write_bytes_per_sec` (engine option and
  `[storage]` setting). It is `None` = automatic, `0` = unlimited, or a
  rate of 1 MiB/s to 1 TiB/s.
- **Automatic:** 50% of the median of the last 15 device write bandwidth
  samples, never below 8 MiB/s.
  - A sample is an unthrottled segment write (a flush) of at least
    4 MiB, timed write plus fsync.
  - The median ignores fsyncs that were fast because the kernel had
    already written the pages back.
  - Before any sample the rate is 64 MiB/s.
- **Idle boost:** ×4 while no query runs or waits and no event was written
  since the last tick. The server's 1 s loop calls
  `AppState::merge_boost_tick` for this.
- **Live:** `PUT /api/v1/admin/compaction/throttle` (cluster.admin,
  audited) sets it; `GET` (cluster.read) shows it. A change is not
  persisted.

### Foreground first
- **Who waits on the lock:** `flush()` calls, retention reads and changes,
  and backups take the manifest lock through `Shared::manifest_foreground`.
  It counts the waiter, and a paced rewrite holding the lock sees the
  count in its bypass closure and writes the rest at full speed.
- **The bound:** foreground work waits no longer for a throttled rewrite
  than it did for an unthrottled one. It does wait for that rewrite.
- **Closing:** closing the engine sets a flag with the same effect, so
  shutdown is never slowed by pacing.
- **Counting:** bypasses are counted by reason.
- **Flushes are never throttled.**

### Automatic flushes (corrected 2026-12-25)
This ADR first claimed that foreground work never waits for the pacing.
That was wrong for automatic flushes, the only ones a server makes besides
backups and shutdown. They share one background thread with compaction and
retention, so a flush that became due during a background rewrite could
neither run nor count itself as waiting. A stalled writer only set a flag,
and was rejected after `write_stall_timeout` (5 s) if the paced rewrite
took longer. Now:
- **The bypass closure also asks whether a flush is due:** one was
  requested (a threshold was crossed, or a writer is stalled), a frozen
  memtable waits, or the active memtable is over a threshold (bytes, rows
  or age). It counts as a foreground bypass. Without the background thread
  nothing is due: only `flush()` calls flush, and they count themselves.
- **Between rewrites:** a compaction pass ends after the merge in progress
  when foreground work waits, and the next pass takes the rest. A pass
  starts with the tenant that has the most small segments waiting, counted
  before the limits of a merge group, so passes that keep ending early
  still reach every tenant. A due flush also runs before a retention pass
  starts. A retention pass itself is not split (it is since ADR-0071: it ends
  after the segment in progress).
- **The bound:** a due flush waits for one merge, or one retention pass,
  at unthrottled speed.
- **`async` durability:** the WAL sync ran on the same thread, so a flush
  or rewrite stretched its interval (1 s, the data a power loss can take,
  ADR-0009) to its own length. It now has a thread of its own
  (`sx-maint-wal`, only in `async` mode; one more fixed thread in the
  server's thread budget). It holds none of the engine's locks while it
  syncs, so the lock order is unchanged.

### Monitoring never waits
`stats()` uses `try_lock` on the manifest, falling back to the version
and flushed-through sequence cached when it last succeeded. This is
seeded at open.

### Unchanged
- **The rewrite protocol:** temp file, fsync, rename, directory fsync,
  verify, one manifest commit. There is no new durability transition and
  no crash-matrix row. A crash during a paced write leaves a `.tmp` file
  or an orphan above `next_segment_id`, which recovery already deletes.
- **Lock order.**

## Tests
- **`ratelimit` (manual clock):**
  - the rate holds after the burst, exactly;
  - idle time refills only the burst;
  - unlimited never waits;
  - a rate change applies to a waiting caller;
  - a change to unlimited ends a wait;
  - a bypass ends the wait and forgives the debt;
  - real threads share the rate.
- **Segment writer:** throttled output is byte-identical to unthrottled,
  paced exactly at the rate in 1 MiB chunks, and readable. A bypass on
  the first wait lets the rest through.
- **`throttle`:**
  - the automatic rate is half the median (an outlier ignored);
  - the floor, bounded history, a fixed rate ignoring samples;
  - the boost at least 1 (NaN-safe); unlimited stays unlimited; bypass
    counters.
- **`tests/merge_throttle.rs` (storage):**
  - an 8 MiB compaction at 4 MiB/s takes at least `(bytes − burst)/rate`,
    with every byte through the bucket and flushes unthrottled;
  - a flush during a 64 KiB/s compaction ends the pacing: one foreground
    bypass, and the rest unpaced;
  - a live change to unlimited ends a wait;
  - closing during a background paced compaction is quick, nothing is
    lost, and nothing is quarantined;
  - `stats()` stays responsive and cached while a paced rewrite holds
    the lock;
  - a retention read ends the pacing;
  - a 5 MiB flush yields a sample and the automatic rate.
- **`tests/flush_priority.rs` (storage):** background merges paced to take
  over four minutes, with two-minute deadlines:
  - a writer stalled on ingest memory is released, not rejected, after the
    merge in progress finishes unpaced;
  - with a second tenant to merge and retention due, it is released before
    either;
  - a memtable over its age threshold, and a memtable left frozen by a
    failed flush, end the pacing;
  - in `async` durability, writes become durable while the merge is still
    paced.
- **Server:**
  - the config key parses, is range-checked and appears in the
    effective config;
  - `GET`/`PUT /admin/compaction/throttle`: permissions, validation (400
    for out-of-range and unknown fields), audit, live effect, `/metrics`
    series, unlimited and back to automatic;
  - the idle boost applies, drops with ingest, and returns.

## Evidence
Report `benchmarks/reports/2026-12-05-compaction-write-throttle.md`. The
laptop's load average was 25–170.
- **Behaviour:** all the tests above. While writing them, `stats()` was
  found to hold metrics scrapes for a whole rewrite (about 12 s for an
  unthrottled 8 MiB compaction in a debug build under load); this is
  fixed.
- **Foreground latency:** compaction of 123 MiB, with single-event commits
  each waiting for the WAL fsync, measured during the compaction:
  - throttled at 32 MiB/s, p50 was 3.92–3.99 ms and p99 9.46–11.93 ms;
  - unthrottled, p50 was 4.18–4.74 ms and p99 12.07–13.11 ms;
  - lower in all three rounds, but small and not established at this
    noise. The maximum was not better.
- **Why small:** compaction is CPU-bound here (24–47 s for 123 MiB), and
  the NVMe absorbs the write quickly. The throttle is for slow or shared
  devices, which were not measured.

## Alternatives rejected
- **Write the output outside the manifest lock:**
  - the segment id is inside the file (footer);
  - recovery quarantines an unreferenced segment below
    `next_segment_id`;
  - reserving ids durably would need a manifest change or quarantine
    noise after crashes.
  Pacing under the lock, with a bypass for anyone waiting on it, keeps the
  durability protocol unchanged.
- **Throttle flushes too:** flushes free memtable memory and the WAL;
  delaying them delays ingest.
- **Measure the device at startup with a probe write:** this writes tens
  of MiB on every start and measures an idle device. Flushes are real
  writes the engine does anyway.
- **An EWMA or maximum of samples:** a single page-cache-assisted fast
  fsync would raise the rate. The median of 15 does not move.
- **Abort a rewrite when a flush is due:** under steady ingest a flush is
  due by the end of most long merges, so compaction would starve. It would
  need a signal that a writer is really stalled, a rule against aborting
  twice in a row, and it would redo the reading and indexing. Making the
  rewrite itself faster shortens every wait instead.
- **Sync the WAL from the pacing callback:** it runs only while a paced
  write waits, not while a rewrite reads, encodes or verifies, nor during a
  flush.
- **Throttle reads and CPU of compaction (the rest of SYS-01-021):** reads
  share the page cache and are not the burst. CPU is bounded by the
  single maintenance thread. Both are recorded as not done (budgets for both
  came with ADR-0071, off by default).

## Consequences
- **What changes:** background rewrites take longer on fast-compacting
  workloads when their write rate exceeds the limit. Foreground work,
  automatic flushes included, waits at most one 50 ms slice for the
  pacing, and monitoring never waits for rewrites.
- **Pacing under heavy ingest:** when memtables fill faster than a merge
  runs, most merges finish unpaced, because a flush is due.
- **Still true:** a flush waits for the rewrite in progress. The report's
  compactions were CPU-bound (123 MiB in 24–47 s on a loaded laptop), so
  writers can still stall, and be rejected after 5 s, when the ingest
  memory region fills during one merge.
- **Not done:**
  - ending a merge before it is written, for a due flush (a retention pass
    ends early since ADR-0071);
  - `sync_file_range` early writeback (SYS-04-021);
  - persisting a live change;
  - per-device rates (one data device per engine today).
