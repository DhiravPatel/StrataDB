# `approx_count_distinct`: 2026-12-03 (ADR-0050)

**Commands:**
- `cargo test --release -p stratadb-query --test approx_distinct approx_distinct_ab -- --ignored --nocapture`
- `cargo test -p stratadb-query --lib distinct::tests::error -- --nocapture`

**Conditions.**
- **Revision:** working tree on top of `e92a75c`; rustc 1.95.0, release
  profile.
- **Machine:** the development laptop (Apple Silicon), **on battery**,
  under background load.
- **Repetitions:** each query runs 7 times, interleaved with the others;
  the table gives the median, min and max. The run is a single process,
  so treat differences under about 10% as noise.

**Data.**
- 20 segments × 20,000 rows, flushed, no memtable rows.
- `user`: `u{h % 100000}` from a 64-bit mix of the row number, which
  gives 98,154 distinct values.
- `id`: the row number, 400,000 distinct values.
- `status`: 3 values; `service`: 8 values.

## Accuracy (multi-seed, `distinct::tests::error_matches_the_stated_standard_error`)
24 seeds per cardinality; relative error of the result against the exact
count:

| distinct values | RMS error | bias | worst |
|---|---|---|---|
| 300 | 1.13% | +0.06% | 2.33% |
| 2,000 | 0.92% | +0.14% | 2.00% |
| 20,000 | 1.27% | +0.32% | 2.49% |
| 200,000 | 1.24% | −0.51% | 2.81% |

- **Stated standard error:** 1.625% (1.04/√4096). The test bounds RMS
  ≤ 1.5× that, bias ≤ 1×, and worst ≤ 4×.
- **On the benchmark data:**
  - `user` estimated 100,405 for 98,154 (+2.3%, 1.4 standard errors);
  - `id` estimated 395,130 for 400,000 (−1.2%);
  - `status` exact: 3.

## Cost
Times are medians in milliseconds, with [min–max] in brackets; peak memory
is the query's accounted state.

| query | 1 worker | peak mem | 4 workers | peak mem |
|---|---|---|---|---|
| `count(attributes['user'])` | 68.9 [61.6–77.2] | 319 B | 21.8 [18.6–26.3] | 6.4 KB |
| `approx_count_distinct(attributes['user'])` | 73.0 [66.2–82.8] | 4.4 KB | 24.7 [21.6–28.8] | 88 KB |
| `approx_count_distinct(attributes['id'])` | 45.5 [40.8–49.9] | 4.4 KB | 16.5 [14.4–19.5] | 88 KB |
| `approx_count_distinct(attributes['status'])` | 46.1 [41.6–50.3] | 351 B | 15.6 [13.8–17.6] | 7.0 KB |
| exact alternative: `GROUP BY attributes['user']` (98,154 rows) | 49.2 [45.9–59.5] | 13.2 MB | 42.2 [38.9–49.0] | 64.1 MB |
| `service, count(attributes['user'])` (8 groups) | 70.1 [65.6–76.9] | 872 B | 20.9 [18.3–21.9] | 17 KB |
| `service, approx_count_distinct(attributes['user'])` (8 groups) | 74.4 [68.2–79.0] | 34 KB | 24.0 [21.9–26.0] | 673 KB |

- **Against `count` of the same column:**
  - +6% sequentially; +13% with 4 workers, inside the min–max overlap;
  - +6% / +15% grouped by service.
  The extra work is the value hash and one register update per row. Most
  of the time goes to reading the string column, the same for both.
- **Against the exact alternative:**
  - **Memory:** 3000× less sequentially, 700× less in parallel. The exact
    alternative grows with the distinct count; the sketch is capped at
    4 KiB per state (per partial while scanning in parallel).
  - **Sequential speed:** the exact `GROUP BY` is faster here (49 vs
    73 ms). It runs on dictionary codes (ADR-0037), while this function
    hashes each row's value (see "Not measured / not done").
  - **4 workers:** the sketch is faster (24.7 vs 42.2 ms), because merging
    98,154-group tables dominates.
- **Integer columns** (`id`, `status`) are faster than the string column.
  That reflects their cheaper column reads, not the sketch.

## Not measured / not done
- **Dictionary-code batch updates:** hashing each dictionary entry once
  instead of each row (expected to close the gap to the code-based
  `GROUP BY`).
- **No idle-machine or AC-power rerun yet.**
- **No exact `count(DISTINCT x)`** to compare against: the engine has none.
