# Elastic cache pool: correctness, cost and the working-set signal: 2026-12-05 (ADR-0058)

## Conditions
- **Revision:** `80b59eb` plus the working tree (the follow-up to
  ADR-0058); rustc 1.95.0.
- **Machine:** the development laptop (Apple Silicon). The load average
  was **233–249** from other processes during every timing run below:
  far beyond the cores available. Timings are therefore noisy, and only
  large effects are read from them.
- **Linux checks:** a colima VM (Linux 6.8, cgroup v2, 4 vCPUs) with
  Docker `--memory=512m`.

## 1. Caches give memory back (correctness)
`cargo test -p stratadb-server --test elastic_cache`: a real engine, 120
segments × 1,500 events, with a 24 MiB column cache inside a 64 MiB
server memory tree. The cache's minimum is 6 MiB and the query pool's
limit is 19 + 18 MiB.

| step | result |
|---|---|
| scans fill the cache | 16.7 MB held (plus 0.6 MB of index filters, not evictable) |
| ingest and background regions full, a 36 MiB query reservation | succeeds; the cache frees the shortfall (8.3 MB) plus less than one entry, and stays ≥ 6 MiB |
| the same scan, cache shrunk | identical rows; the cache stays within its lowered budget |
| a reservation past the query pool's own 37 MiB | `MEMORY_LIMIT_EXCEEDED: process/query…`; nothing evicted |
| control region in use, a 37 MiB query | the cache goes to its minimum, then `MEMORY_LIMIT_EXCEEDED: process would exceed…` |
| calm pressure ticks | budget back to capacity in ⅛ steps after 3 calm ticks; the cache refills |
| pressure (working set ≥ 90% of the limit, or PSI some ≥ 10%) | the cache drops to ≤ 6 MiB and stays there while queries run |
| engine and cache dropped | the cache region returns to 0 bytes; the pool's weak references are gone |

**Without the mechanism the query fails.** With the `no loan` or
`no reclaimer` mutation applied, the 36 MiB reservation is refused; see
the mutation table.

### A first version freed twice the shortfall
Cutting each of the 64 shards to an even share of the new budget freed
16.1 MB for an 8.3 MB shortfall. Column entries are large against a
shard's share, so the cut evicted a whole entry in almost every shard.
The cut now evicts from the shard furthest over its share until the
total fits, which frees the shortfall plus less than one entry.

## 2. Cost
Command: `cargo test --release -p stratadb-server --test elastic_cache
elastic_cache_costs -- --ignored --nocapture`. Three runs at load
233–249.

| measurement | run 1 | run 2 | run 3 |
|---|---|---|---|
| reserve + release through 4 levels, plain tree | 92.1 ns | 125.2 ns | 105.9 ns |
| the same with the reclaimer and exempt cache region | 88.0 ns | 102.0 ns | 99.7 ns |
| median per-round ratio (with / plain) | 0.930 | 0.875 | 0.945 |
| demand reclaim (5.7–6.4 MiB from the column cache) | 1.90 ms | 1.58 ms | 1.80 ms |
| scan with the column cache full | 31.5 ms | 25.0 ms | 25.9 ms |
| the same scan with the cache at its minimum | 36.2 ms | 30.2 ms | 31.2 ms |

**Hot path:** the reservation's success path is unchanged; only a failed
reservation looks for a reclaimer. The ratios (0.88–0.95, all three below
1) are noise at this load: there is no measurable cost.

**A demand reclaim:** about 1.6–1.9 ms to free about 6 MiB. All 64 shard
locks are held while it evicts. It happens only when a reservation would
otherwise fail.

**The price of shrinking:** at the minimum the scan is about 15–20%
slower, because more columns are read and decoded. That is the trade the
spec asks for: hit rate drops under memory contention instead of a query
failing. `strata_cache_pool_shrinks_total` makes it visible.

## 3. The working set on a real kernel
`docker run --memory=512m … cargo test -p stratadb-common --lib
cgroup::tests::live_working -- --include-ignored --nocapture`. The test
writes and reads a 160 MiB file, then touches a 160 MiB heap allocation.

| state | `memory.current` | `inactive_file` | working set | working set / limit |
|---|---|---|---|---|
| start | 256 MiB | 99 MiB | 157 MiB | 31% |
| after the 160 MiB file | 423 MiB | 259 MiB | 164 MiB | 32% |
| after the 160 MiB heap | 511 MiB | 186 MiB | 325 MiB | 63% |

The first design judged pressure on `memory.current`. After the heap
allocation that reads 99.8% of the limit, so caches would have been held
at their minimum by clean page cache, the normal state of a database
reading segment files. Pressure is now judged on
`memory.current − inactive_file` (kubelet's working set), which moved
with the heap and not with the file. A test case and a mutation pin this
rule.

## Mutations
16 mutations were applied one at a time (backups kept outside the
repository), each against the common, server and query suites:

| mutation | suites failing |
|---|---|
| exempt flag ignored | 1 |
| no retry after reclaim | 2 |
| minimum ignored | 2 |
| relax to full in one step | 1 |
| relax on the first calm tick | 2 |
| strict watermark (`>`) | 2 |
| PSI ignored | 3 |
| no loan (query pool at its own share) | 2 |
| no reclaimer on the root | 2 |
| pressure does not shrink | 2 |
| column cache does not release on shrink | 2 |
| partial cache does not release | 3 |
| result cache does not release | 3 |
| evict from the smallest shard | 1 |
| equal split instead of proportional | 0 first, then 1 after the test's caches were made unequal |
| a cut evicts nothing | 3 |
| raw `memory.current` instead of the working set | 2 |

## Not measured
- An idle machine.
- A whole server under real memory pressure: Docker cannot set
  `memory.high`, and the pressure path is covered by the integration
  test with injected readings plus the real-kernel working-set check
  above.
- cgroup v1 and macOS have no pressure signal here: the server never
  reports pressure there, and demand reclaim still works.
