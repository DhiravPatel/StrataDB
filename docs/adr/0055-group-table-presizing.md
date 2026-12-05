# ADR-0055: Group tables sized from the estimated group count

- **Status:** Accepted
- **Extends:**
  - ADR-0049, which estimates the group count (`est_groups`) but did not
    use it to plan;
  - ADR-0037, group-table growth reserved before allocation.
- **Spec references:**
  - STRATA-PERF-20-03 (hot path: avoidable allocations and copies);
  - STRATA-PERF-20-06 (account memory before allocation);
  - IX "estimate … hash table memory";
  - Appendix E (no optimization may change results).
- **Format:** none.

## Context
- **Growth by doubling:** an aggregation's group table starts empty.
  Growing to `G` groups costs:
  - about log₂ G rehashes of the hash index;
  - the same number of reallocations and copies of each per-group array
    (key spans, hashes, states).
- **The unused estimate:** ADR-0049 already estimates `G` before the scan,
  from segment sketches and value distributions.
- **The ceiling:** building a table of distinct string keys in isolation,
  reserved against grown, costs:

  | groups | grown | reserved | speed-up |
  |---|---|---|---|
  | 10,000 | 55.6 ns/group | 26.6 ns/group | 2.05× |
  | 100,000 | 86.8 ns/group | 44.9 ns/group | 1.77× |
  | 1,000,000 | 174.9 ns/group | 92.8 ns/group | 1.77× |

## Decision
### `GroupTable::reserve(groups)`
- **The hash index:** sized for `len + groups`, which is the bucket count
  growth would reach.
- **The per-group arrays:** reserved to the **next power of two** of their
  length: `len + groups` for spans and hashes, and `(len + groups) ×
  n_aggs` for states. That is exactly the capacity that doubling from
  empty reaches for the same count.
- **Why that size, an invariant:** an estimate at or below the truth never
  costs more memory than no estimate. The arrays either fill their slack,
  or double to the size growing would have reached anyway. Only a high
  estimate wastes memory, and the caller caps that.
- **`reserve_bytes(groups)`:** an upper bound of what `reserve`
  allocates, used to charge it before allocating.
- **The key arena:** not reserved, since key lengths are unknown. It grows
  by doubling as before.

### `Ctx::presize_groups(expected)`
- **When it applies:**
  - `QueryOptions::enable_group_presize` is on (the default);
  - the query is a grouped aggregate;
  - the expected count is at least 1,024 (`PRESIZE_MIN_GROUPS`).
- **Bounds:**
  - at most 4 Mi groups (`PRESIZE_MAX_GROUPS`);
  - at most ⅛ of the query's memory limit (`PRESIZE_MEMORY_SHARE`). If the
    estimate needs more, fewer groups are reserved.
- **Charged before allocation:** through `Accountant::try_set_usage`, a new
  variant of `set_usage` for optional allocations:
  - it never waits on the memory pool and reserves exactly what is missing;
  - if the reservation does not fit, the presize is skipped. It never
    fails the query.
- **The stat:** `QueryStats::groups_presized` (also in the server's
  stats), and an EXPLAIN ANALYZE line, `Presized: N group(s) reserved
  from the estimate`.

### Which tables
- **Sequential scans:** the query's own table, which receives every group,
  is sized for `est_groups`.
- **Parallel scans:** each segment's partial is sized for its share,
  `distinct_after_filter(G, matched, matched · rows_seg / rows)`
  (`GroupHint::for_rows`). The merge destination is **not** presized.
  - **Why not:** a full-size destination allocated before the scan sits
    beside every parked partial. Measured, that raised the peak by 16–56%.
    Growing, it reaches full size only as the partials are merged and
    freed.

## Equivalence and bounds (tests)
- **`groups` unit tests:**
  - `a_reserved_table_does_not_grow`: after `reserve(n)` and `n`
    inserts, nothing rehashes or reallocates, and the bytes allocated are
    within `reserve_bytes`;
  - `a_low_estimate_never_costs_more_than_none`: for 1–3 aggregates,
    estimates of 1,024–20,000, and actual counts from 1× to 1.99× the
    estimate, the presized table holds no more bytes than the grown one.
- **`tests/group_presize.rs`:**
  - results are identical on and off, for high, medium, low and global
    aggregates, at parallelism 1 and 3, compared bit for bit;
  - at parallelism 1 the table does not grow, and the off switch restores
    growth;
  - the peak with workers is no higher with presizing;
  - the accounted peak is **exactly equal** when the estimate rounds to the
    truth's power of two, which proves the reservation is charged;
  - under 3, 4 and 8 MiB limits the reservation is cut to ⅛ of the limit,
    and the query still answers the same;
  - without estimates, nothing is presized.
- **`tests/aggregation.rs`:** EXPLAIN ANALYZE reports a presized table with
  0 resizes and the `Presized:` line, and with the switch off, growth by
  doubling.
- **Mutations:** 11 are caught:
  - no sequential presize, no partial presize, partials sized for the
    whole query;
  - memory cap ignored, no minimum, stat not counted;
  - arrays not rounded to a power of two, states not reserved, the states
    target computed wrong;
  - reservation not charged. This one first survived; it is caught by the
    exact-peak assertion.

## Evidence
Report `benchmarks/reports/2026-12-04-group-presize.md`:
- **Setup:** 20 segments × 20,000 rows. In process, presizing on and off
  alternating, 15 rounds, two runs.
- **Conditions:** the machine carried a load average of 19–34 from other
  processes. Wall times spread 0.4–3.7× per pair, so the CPU-time ratios
  are the reading.
- **Results:**
  - **CPU, 1 worker:** 0.93–1.10× (per-pair medians), against 0.98–1.00×
    for the control, which has 8 groups and is never presized;
  - **CPU, 4 workers:** 1.05–1.20× on 98,000 and 315,000 groups,
    1.08× on 40,000 groups, against 0.99–1.02× for the control;
  - **peak memory:** identical to growing in every case;
  - **resizes:** 0 at 1 worker, against 16–18 when grown.
- **Reading:** the table build itself is about 1.8× faster. In a whole
  query it is a few percent of the CPU, beside reading, key encoding and
  aggregate updates. The measured query gain is small and not separated
  from noise on this machine; no larger claim is made.

## Alternatives rejected
- **Arrays reserved to the hash index's capacity (7/8 of the buckets):**
  measured in development. An estimate about 12% low then doubles the
  arrays to 1.75× a power of two, above what growing reaches. With 20
  parked partials, the peak rose by up to 50%.
- **Presizing the merge destination:** raises the peak, as described
  above. Sizing it at merge time has the same problem.
- **Inflating the estimate by a safety factor:** a high estimate is the
  only case that wastes memory. Under-estimates already cost nothing
  extra, by the invariant.
- **Failing the query when the reservation does not fit:** presizing is
  optional work. A query that fits growing must not fail for it.

## Consequences
- **Results and errors:** identical; the switch turns presizing off.
- **Memory:** never above growing for estimates at or below the truth. A
  high estimate can waste up to ⅛ of the query limit per table.
- **Not done:**
  - reserving the key arena;
  - memory admission from `est_groups` (refusing a query whose estimated
    groups cannot fit);
  - presizing the merge destination without raising the peak (for example
    by merging partials pairwise).
