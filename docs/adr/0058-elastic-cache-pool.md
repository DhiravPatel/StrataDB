# ADR-0058: Elastic cache pool: caches give memory back before anything fails

- **Status:** Accepted
- **Spec references:**
  - STRATA-SYS-05-008: caches are the first victims under pressure; the
    cache pool shrinks to its `min` size before any query is failed for
    memory;
  - STRATA-SYS-02-029: respond to `memory.high` pressure by shrinking
    caches before the kernel throttles;
  - VIII.5.2: the cache pool is *elastic* within the process budget;
  - STRATA-SYS-05-007: the order on a failed reservation (spill, wait,
    fail).
- **Extends:** ADR-0030 (memory regions), ADR-0042/0045/0046 (the column,
  partial and result caches), ADR-0057 (cgroup limits).
- **Format:** none.

## Context
- **Regions:** the process budget is split into control, ingest, cache,
  background and query regions (ADR-0030).
- **The cache region was never enforced.** Its index filters cannot be
  evicted, so the caches charged it without a limit. The column, partial
  and result caches each have their own capacity, up to the region's
  share, and they skip inserts when the process budget is full.
- **Caches never gave memory back.** Once the caches held their share,
  that memory stayed theirs. Two failures followed:
  - a query or a memtable could be refused at the process budget while
    the caches held memory they could have dropped;
  - near the container's `memory.high`, nothing shrank. The kernel
    throttled the process and reclaimed page cache instead.
- **What only refused:** memory pressure (PSI) only refused new queries
  (admission); it never freed anything.

## Decision
### Elastic budgets for the caches
- **`ShardedLru::set_byte_budget(bytes)`:** lowers the byte budget at run
  time, up to the capacity given at construction.
  - A cut evicts one entry at a time from the shard furthest over its
    share, least recently used probationary entries first, then
    protected ones.
  - It stops as soon as the total fits. So it frees the excess plus at
    most one entry, not a whole entry per shard; column entries are large
    against a shard's share.
  - Later inserts keep each shard within its share.
- **`stratadb_common::cachepool::Reclaimable`:** `held_bytes`,
  `capacity_bytes`, `budget_bytes`, and `set_budget`, which releases what
  it evicted to the cache's memory tracker. It is implemented by the
  column cache (storage), the partial cache and the result cache (query).

### The pool
- **`CachePool`:** holds weak references to the caches (at most 32) and
  a minimum, `cache_min = cache_min_ratio × cache region` (default 0.25).
- **`reclaim(need)`:** lowers each cache's budget in proportion to what
  it holds, so the caches together hold `max(min, held − need)`. Each
  cache gives up the same share.
- **`shrink_to_min()`:** for pressure; budgets stay at the minimum while
  the pressure lasts.
- **`relax()`:** budgets regain ⅛ of their capacity per call. A cache
  refills only with memory the process budget has free.

### Reclaim on a failed reservation
- **The hook:** `MemoryTracker` gains an optional `Reclaimer` per node,
  and a per-subtree `reclaim_exempt` flag.
- **When it runs:** a reservation fails at a node that has a reclaimer
  (the process root, with the pool) and the reserving tracker is not in
  an exempt subtree. The reclaimer is then asked for the shortfall, and
  the reservation is tried once more.
- **The cache region is exempt:** a cache never evicts another cache to
  grow.
- **A region's own limit is not the caches' to fix.** A query pool that
  is full of other queries fails as before, without evicting anything.
- **The query pool's limit becomes elastic:**
  `query + (cache − cache_min)`. Queries can use what the caches give
  back. With every region full and the caches at their minimum, the sum
  is the budget again.
- **The order (SYS-05-007/008):**
  1. caches shrink, inside `try_reserve`;
  2. the query waits, if `memory_wait_timeout_ms` is set;
  3. it fails with `MEMORY_LIMIT_EXCEEDED`.
  No spill-capable operators exist yet.
- **Who benefits:** ingest and background reservations failing at the
  root reclaim too. A query that borrowed the caches' share cannot starve
  memtables while the caches hold memory.

### Pressure (SYS-02-029)
- **The tick:** every second the server reads the cgroup's
  `memory.current` and memory PSI. PSI comes from the cgroup's
  `memory.pressure`, else `/proc/pressure/memory`.
- **Under pressure** means either:
  - `memory.current ≥ memory_pressure_watermark` (default 0.90) ×
    `min(memory.max, memory.high)` (ADR-0057);
  - PSI `some avg10 ≥ 10%`.
- **Response:** the caches shrink to the minimum, with one warning when
  pressure starts.
- **Recovery:** after 3 calm ticks the budgets regrow by ⅛ of capacity per
  second.
- **Why a poll:** a 1 s poll, not PSI `poll()` triggers, which need
  `libc` (SYS-02-030 stays open). It reacts within a second, well before
  `memory.high` throttling builds up, since the watermark leaves 10%.

### Reporting
- **Metrics:**
  - `strata_cache_pool_bytes{kind=held|budget|capacity|min}`;
  - `strata_cache_pool_shrinks_total{reason=demand|pressure}`;
  - `strata_cache_pool_freed_bytes_total{reason}`;
  - `strata_memory_pressure`;
  - `strata_cgroup_memory_current_bytes`.
- **`GET /api/v1/admin/memory`:** `plan.cache_min`,
  `plan.query_elastic`, `cache_pool` (stats and a per-cache list) and
  `pressure`.
- **Settings:** `[memory] cache_min_ratio` (0–1) and
  `memory_pressure_watermark` (0.5–0.99).

## Tests
- **`cache`:**
  - a cut frees exactly what leaves, at most one entry beyond the excess;
  - hot (protected) keys survive;
  - inserts stay within a lowered budget; budget 0 disables;
  - raising is capped at the capacity, and the cache refills;
  - with large entries, a cut frees about the excess.
- **`cachepool`:**
  - reclaim is proportional across caches (same share within 5%);
  - it never goes below the minimum, and the counters match;
  - pressure shrinks and holds the minimum, then relaxes in ⅛ steps;
  - dropped caches leave, and the pool is bounded;
  - with a tracker tree: a query failing at the root reclaims and
    succeeds; a cache's own reservation never reclaims; past the minimum
    the query fails; a failure at the query pool's own limit evicts
    nothing.
- **Server unit tests:**
  - the plan's `cache_min` and `query_elastic`;
  - setting validation;
  - `under_pressure` at the watermark boundary and from PSI, never
    without data.
- **Config:** both keys parse and are range-checked.
- **`tests/elastic_cache.rs`:** a real engine and its 24 MiB column
  cache, inside a 64 MiB server memory tree.
  - **Demand:** with ingest and background regions full, a 36 MiB query
    shrinks the cache by the shortfall (within 1 MiB) and not below the
    minimum.
  - **Results:** query results are unchanged.
  - **The pool's own limit:** a reservation past it evicts nothing.
  - **Control region in use:** the caches go to the minimum, and only
    then does the query fail.
  - **Recovery:** calm ticks restore the budget and the cache refills.
  - **Teardown:** every byte is released, and the pool's weak references
    drop.
  - **Pressure:** the watermark shrinks the cache to its minimum and
    holds it there while queries run. PSI alone counts. Regrowth waits 3
    calm ticks.
- **Partial and result caches:** a cut releases exactly what was held,
  answers are unchanged, and a restored budget refills.
- **HTTP:** `/admin/memory` reports `cache_pool` and `pressure`, and
  `/metrics` has the new series.
- **Mutations:** listed in the report.

## Evidence
Report `benchmarks/reports/2026-12-05-elastic-cache-pool.md`.

## Alternatives rejected
- **Enforce a hard cache-region limit:** caches would still keep memory
  queries need, and index filters (not evictable) could fill the region.
- **Shrink every shard to an even share:** with large column entries
  this freed about twice the shortfall in the first version of the test
  (16.1 MB for 8.3 MB). The current cut evicts from the fullest shard
  until the total fits.
- **Reclaim inside the executor on `MEMORY_LIMIT_EXCEEDED`:** every
  reservation path would need the logic: queries, ingest, compaction,
  the wait loop. `try_reserve` is the one place they share.
- **Evict on any failure, including a region's own limit:** a query pool
  full of other queries would empty caches for nothing.
- **PSI triggers with `poll()`:** needs `libc` or `unsafe`. A 1 s poll of
  the same files gives the reaction the spec asks for.
- **Regrow immediately:** pressure that comes and goes would make the
  caches flap. Three calm seconds and ⅛ steps damp it.

## Consequences
- **Behaviour changes:**
  - the query pool's limit grows by the cache region above its minimum;
  - caches shrink when other memory is needed, so hit rates drop under
    memory contention, by design. The shrinks are counted.
- **Not done:**
  - evicting index filters;
  - spill (SYS-05-007 step 1);
  - PSI `poll()` triggers (SYS-02-030);
  - feeding cache shrinks into admission decisions;
  - a pressure signal without cgroup v2 or PSI (macOS, cgroup v1).
