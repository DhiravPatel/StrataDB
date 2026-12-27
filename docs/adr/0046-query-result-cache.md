# ADR-0046: Whole-query result cache

- **Status:** Accepted
- **Spec references:** STRATA-ARCH-09-001 (query result cache: default
  off, per-query opt-in with a TTL)
- **Evidence:** `benchmarks/reports/2026-11-28-result-cache.md`

## Context
- **The case:** many viewers of one dashboard, or a client polling, send
  the *same* query over the *same* data.
- **What the partial cache leaves:** ADR-0045 reuses per-segment work, but
  each run still plans, rescans the memtable and merges.
- **What the spec asks for:** a whole-result cache keyed by query text,
  parameter values, snapshot identity (part UUIDs + memtable LSN),
  result-affecting settings and row policies. It is off by default and
  opted into per query with a TTL.

## Decision
### Snapshot identity (`Snapshot::identity`)
- **Contents:**
  - the sorted segment identities (`SegmentHandle.uid`, ADR-0045);
  - per memtable view, the visible row count and the largest sequence
    number.
- **Equality:** two snapshots of a tenant with equal identities see the
  same rows, because segments are immutable and memtables only grow
  (every write raises both numbers).
- **What changes it:** flush, compaction and retention change the segment
  set; other tenants' writes do not change it.

### Key (`result_cache`)
- **Query part:** the tenant (the only row policy) plus `max_rows_scanned`
  plus the plan's `Debug` text.
  - The plan holds every literal (the "parameter values"), the table,
    projection, filter, grouping, order and limit.
  - It is insensitive to whitespace and keyword case.
  - `now()` does not exist in StrataQL, so a plan's result is a function of
    the data alone.
- **Identity:** the snapshot identity of the table actually read
  (`system.query_log` is its own engine).
- **Verification:** the slot is a 64-bit hash of both, and the full key and
  identity are compared on every hit.

### TTL and opt-in
- **Opt-in:** a query uses the cache only with both
  `QueryOptions::result_cache` (the server's `[limits] result_cache_bytes
  > 0`) and `result_cache_ttl` (the request's `use_query_cache: true`, with
  `query_cache_ttl_ms`, default 60 s, at most 1 h).
- **TTL:** it is the asking query's, so each client states how old a reused
  answer may be.
- **Freshness:** the identity already guarantees the data is current, so
  the TTL bounds reuse only.

### Scope and limits
- **Cached:** successful results that are within `max_result_rows`, not
  EXPLAIN and not paginated.
- **On a hit:** the asking query's own `max_result_rows` still applies.
  Stats report `result_from_cache`, `result_cache_age` and the original
  `rows_scanned` as `rows_from_cache` (with the rows it took from cached
  partials itself). The numbers of estimated results
  (`distinct_estimated`, `quantile_estimated`, `quantile_folded`,
  `top_k_estimated`) and `distinct_values_held` are those of the original
  execution.
- **Bounds and accounting:** as ADR-0045, a byte-bounded SLRU, entries over
  1/16 of the capacity skipped, and charging to the cache memory region
  (capped at it in the server).

### Observability
- `result_from_cache` and `result_cache_age_ms` in the response;
- `result_cache` in `/api/v1/admin/caches`;
- `strata_result_cache_*` metrics.

## Consequences
- **Hits** cost a key build plus copying the cached rows (see the report).
- **Conservative misses:** any write to the tenant, and every flush,
  misses, even when the query's answer would not change.
- **With the partial cache:** the two compose. A result-cache miss still
  reuses per-segment partials.
- **Not done:**
  - caching paginated pages;
  - a server-side TTL policy per tenant;
  - sharing results across tenants (never: tenants are part of the key).
