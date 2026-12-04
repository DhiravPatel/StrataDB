# ADR-0050: `approx_count_distinct(x)`

- **Status:** Accepted
- **Spec references:**
  - IV.66 (approximate sketches: opt-in syntax, mergeable state, bounded
    memory, clear result metadata, never presented as exact);
  - IX.23.13 (`approx_count_distinct(x)`: mergeable state; `uniq`'s
    "exact small set → HLL");
  - Q-WEB-005 (approximate distinct with an HLL sketch, no hash set).
- **Format:** none. The state lives only in memory and in the in-memory
  partial cache; nothing is persisted.

## Context
- **What existed:** no distinct count of any kind. The only exact
  alternative was `SELECT x, count(*) … GROUP BY x` and counting the rows:
  one group per distinct value. Over 400,000 rows with 98,154 users it
  held 13 MB sequentially and 64 MB with 4 workers
  (report 2026-12-03-approx-count-distinct). The memory grows with the
  distinct count and has no bound.
- **What was there to reuse:** the HyperLogLog of the segment
  distributions (ADR-0049) and their value hash v1, which already matches
  the engine's `=`.

## Decision
### Syntax and semantics
- **Syntax:** `approx_count_distinct(expr)`, case-insensitive, usable
  wherever an aggregate is, including with `GROUP BY`, `ORDER BY` and
  `LIMIT`. `approx_count_distinct(*)`, no argument and nested aggregates
  are syntax errors.
- **Opt-in:** only this function is approximate. No exact aggregate is
  ever switched to it (spec IV.66 §12). There is no `count(DISTINCT x)`.
- **Values counted:** everything `=` can match. Numbers hash as `f64`, so
  `5` and `5.0` are one value, and `-0.0` is `0.0`. Null, missing, NaN,
  lists and maps are not counted.
- **Result:** an integer. Over no rows, or no countable values, it is 0
  (not null), like `count`.

### State (`stratadb_query::distinct`)
- **Exact phase:** a sorted list of up to 256 distinct 64-bit hashes. Up
  to 256 distinct values the result is exact, barring a 64-bit hash
  collision (about 2⁻⁴⁹ for 256 values).
- **HyperLogLog phase:** past 256, the list is folded into a HyperLogLog of
  precision 12:
  - 4096 one-byte registers;
  - relative standard error 1.04/√4096 ≈ 1.625%;
  - Ertl's improved raw estimator (2017), shared with the segment sketches
    in `stratadb_common::hll`.
  The result is then at least 257: it is known to exceed the exact range.
- **Hash:** value hash v1 (`stratadb_segment::sketch::value_hash`): a
  fixed `splitmix64` over type-tagged words, with no per-process seed.
  Results are reproducible across runs, machines and restarts.
- **Version:** the state is never persisted. A different precision, hash
  or threshold changes results, so it must come with a new ADR and a new
  report.

### Merging and determinism
- **The state is a function of the set of hashes seen.** Union of sorted
  lists and the register-wise maximum are associative and commutative.
  The state is a HyperLogLog exactly when the union exceeds 256 hashes,
  whatever the order of the inserts and merges.
- **So the result is identical, bit for bit,** whatever:
  - the parallelism;
  - the partial cache (miss or hit, ADR-0045);
  - the vectorized and dense paths;
  - a compaction that rewrites the segments.
  Tests check each of these, plus a property test over random splits and
  merge orders.

### Memory
- **Per state:** at most 2 KiB (exact list capacity) or 4 KiB (registers),
  whatever the input size (spec IV.66 §6).
- **Accounting:**
  - each insert reports its heap growth, added to the query's memory;
  - a merge that turns two lists into registers is charged its growth;
  - the partial cache charges each cached state its actual heap.
  A `GROUP BY` with many groups is bounded by the query limit
  (`MEMORY_LIMIT_EXCEEDED`), like any other aggregate state.

### Result metadata
- **`QueryStats::distinct_estimated`:** how many `approx_count_distinct`
  results (groups × functions) are estimates. 0 means every value returned
  is exact. Also returned in the HTTP `stats` as `distinct_estimated`.
- **EXPLAIN:** prints `Approximate: approx_count_distinct exact up to 256
  distinct values, then HyperLogLog (precision 12, standard error 1.62%,
  4096 bytes per state)`. EXPLAIN ANALYZE adds `; N results estimated`.
- **Exports:** the constants `APPROX_DISTINCT_EXACT_MAX` and
  `APPROX_DISTINCT_RSE`.

## Evidence
Report `benchmarks/reports/2026-12-03-approx-count-distinct.md`:
- **Accuracy:** 24 seeds at 300 to 200,000 distinct values. RMS relative
  error 0.9–1.3%, bias ≤ 0.5%, worst 2.8%. Measured with the stated 1.625%
  standard error.
- **Cost against `count(x)` on the same column** (400,000 rows, 20
  segments, a loaded laptop on battery):
  - sequential: medians +6% (73.0 vs 68.9 ms);
  - 4 workers: +13% (24.7 vs 21.8 ms).
  It is the hash and the register update per row; the column read
  dominates.
- **Memory against the exact `GROUP BY` alternative:** 4.4 KB against
  13.2 MB sequentially, and 88 KB against 64 MB with 4 workers.

## Alternatives rejected
- **Exact `count(DISTINCT x)`:** memory grows with the distinct count. It
  needs a hash set with spilling (Q-WEB-004), which is a separate piece of
  work. This function is no substitute for it, and it does not claim to be.
- **HyperLogLog from the first value:** small counts would be estimates.
  Small sets are common (statuses, services, hosts per group), and the
  exact phase answers them exactly for at most 2 KiB.
- **Precision 14 (HLL++ default):** 16 KiB per state for 0.8% error. With
  `GROUP BY`, state size multiplies by the groups; 1.6% suits dashboards.
  A per-call precision argument can come later if someone needs it.
- **A sparse HyperLogLog representation instead of the exact list:**
  more code, and the result would still be approximate. The exact list
  costs the same bytes at this threshold.
- **A random seed per query:** results would differ between runs and
  between cache hits and misses.
- **Theta sketches (set operations):** no syntax uses intersections yet
  (spec `uniqTheta`, not done).

## Consequences
- **New function name:** `approx_count_distinct` is a reserved function
  name in StrataQL.
- **Not done:**
  - **Batch update over dictionary codes:** since done by ADR-0051.
    Arguments are read in place and each dictionary entry is hashed once
    per batch, which makes the function 1.9–3.7× faster.
  - **Not answered from segment metadata:** the segment sketches use
    precision 10 and only exist for some fields, so they cannot give
    results identical to a scan. Merging them would make results depend
    on the path.
  - **Not implemented:** the `uniq`, `uniqHLL12` and `uniqTheta` spellings,
    quantile sketches and `topK`.
  - **No `count(DISTINCT x)`.**
