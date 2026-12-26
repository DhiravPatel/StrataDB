# ADR-0049: Cardinality estimation from per-segment value distributions

- **Status:** Accepted
- **Spec references:**
  - STRATA-SYS-12-003 (NDV sketches per part, merged; equi-depth
    histograms ≤ 256 buckets; most common values, top 64; dampened
    independence);
  - STRATA-SYS-12-004 (estimated vs actual rows per operator, Q-error
    metric);
  - IV.45 (cardinality estimator), §10.2 (statistics mergeable, refreshed
    at part creation and merge).
- **Format:** segment footer extension tag 5, optional; see
  `docs/storage-format/segment-v1.md`. The fixture is
  `tests/fixtures/column-dist-v1/dist.bin`.

## Context
- **What existed:** one estimate per query, the rows of the segments that
  survive pruning plus memtable rows (`est_rows`, ADR-0040). It measures
  the scan, not what the filter passes or how many groups an aggregation
  builds.
- **What was missing:** column statistics (ADR-0048) give bounds and
  presence, but no frequencies. Without them, `status = 500` (5% of rows)
  or a correlated pair of conjuncts could only be guessed. The measured
  q-errors of the guesses were 10 to 1431 (report 2026-12-03-cardinality-estimation).
- **No joins yet:** the spec's main consumer, join ordering, does not
  exist. This ADR builds the statistics and the estimator, reports them,
  and uses them where a choice exists today: the filter's initial conjunct
  order.

## Decision
### What is recorded (`stratadb_segment::sketch`)
- **Fields:** service, severity text, trace/span/event id, ingest time,
  and the 64 most frequent attribute and 64 most frequent resource keys.
  Values that `=` can match are counted: everything except null, NaN,
  lists and maps.
- **Per field:**
  - **NDV:** exact while a segment has at most 1024 distinct values, else a
    HyperLogLog estimate;
  - **HyperLogLog:** precision 10 (1024 six-bit registers, ≈ 3.3% standard
    error). Sparse encoding below 384 non-zero registers. Estimated with
    Ertl's improved raw estimator (2017), which needs no bias tables.
    Registers merge across segments by maximum;
  - **most common values:** up to 64 `(value hash, count)` pairs with count
    ≥ 2. Exact while the NDV is exact; afterwards a Misra–Gries summary of
    128 counters, whose counts are lower bounds off by at most
    `(values - Σ counts) / 129`. Any value above that share is kept;
  - **histogram:** equi-depth, at most 64 buckets, over the numbers or the
    timestamps (whichever occur more). Min and max are exact; inner bounds
    come from a deterministic 4096-value reservoir sample.
- **`event_time`:** a histogram.
- **Value hash v1:** `splitmix64` over type-tagged 8-byte words. Numbers
  hash as `f64`, `-0.0` as `0.0`, matching the engine's `=`.
- **Exclusions:**
  - `body`: nearly unique, long, and filtered with `LIKE`;
  - `ingest_time`: no common-value counting, since it is unique in
    practice.
- **Determinism:** the same rows produce the same bytes (golden fixture).
  The distributions are built with the other index extensions, at flush,
  compaction and index rebuild, never per insert.

### Estimation (`stratadb_query::estimate`)
- **Per source, per predicate:**
  - **`=` / `<>`:**
    - a listed common value: its count;
    - otherwise: the rows outside the list spread over the remaining
      distinct values, times the probability the value occurs in this
      source at all (the source's NDV over the table's NDV from merged
      sketches). Without that factor, the per-source averages of a
      near-unique value add up once per segment (q-error 9 → 2 in the
      tests).
  - **Ranges:** the histogram. `event_time` uses its histogram, or is
    uniform over the source's time range.
  - **`severity`:** exact, from the footer counts.
  - **`IS [NOT] NULL` / `MISSING`:** exact, from the column statistics.
  - **Ruled out:** a predicate the column statistics rule out is 0.
- **Combinators:**
  - **`AND`:** exponential backoff: `s1 · s2^½ · s3^¼ · …`, most selective
    first.
  - **`OR`:** independence. **`NOT`:** the complement.
- **Sources without distributions** (memtable windows, older segments):
  the row-weighted average of the same predicate over the sources that
  have them, else fixed defaults (`=` 0.005, ranges 1/3, `LIKE` 0.1).
  `est_coverage` reports the share of rows estimated from their own
  metadata.
- **Groups:**
  - **Per key:**
    - a column: its merged-sketch NDV, plus one group when values are
      missing;
    - `time_bucket(event_time)`: the bucket count of the scanned range;
    - `severity`: the codes present;
    - anything else: no estimate.
  - **Combining keys:** the same backoff, capped by the rows.
  - **Filtering:** thinned with `d · (1 - (1 - m/n)^(n/d))`, the distinct
    values expected among `m` of `n` rows.
- **Where it runs:** in the executor after pruning, for the sources to
  scan. Metadata is fetched lazily, so a query without predicates or keys
  decodes nothing. Cost: 2–13 µs on 8 segments and about 0.5–0.8 µs per
  segment warm (0.84 ms at 1000 segments; 7 ms on the first, decoding,
  query). The distributions are decoded once per segment and charged to
  the cache region.

### Use and reporting
- **Reported:**
  - `QueryStats` gains `est_rows_matched`, `est_groups`, `est_coverage`
    and `estimate_time`; `estimate_q_errors()` compares them with
    `rows_matched` and the group count.
  - EXPLAIN prints `Estimate:`; EXPLAIN ANALYZE adds `Estimate vs actual`
    with q-errors.
  - HTTP stats, `system.query_log` attributes (`est_rows_matched`,
    `est_groups`, `q_error_matched`, `q_error_groups`), and the histogram
    `strata_query_operator_q_error{operator="filter"|"aggregate"}`.
- **Excluded from q-errors:** queries whose actual count is incomplete by
  design: a `LIMIT` early stop, top-k skipping, or cache hits.
- **Filter priors:** the vectorized filter's top-level conjunction starts
  from the estimated kept fractions instead of assuming one half each. The
  adaptive measurement (ADR-0038) takes over after its first re-ranking.
  Three-valued `AND` is commutative, so the order never changes results.
- **Never pruning:** a distribution may be wrong; pruning must not be. Only
  the column statistics (ADR-0048) prune.

### Switches
| Switch | Default | Effect |
|---|---|---|
| `EngineOptions::column_sketches`, `[storage] column_sketches` | on | build the extension |
| `QueryOptions::enable_estimates` | on | estimate and report |
| `QueryOptions::enable_filter_priors` | on | seed the conjunct order |

## Evidence
Report `benchmarks/reports/2026-12-03-cardinality-estimation.md`:
- **Q-errors with distributions:**
  - 1.00 for skewed equalities, IN lists, ranges and `OR`;
  - 1.37 for a fully correlated `AND`;
  - 2.0 for a near-unique value.
- **Q-errors without distributions:** 10–1431 on the same queries.
- **Costs:**
  - flush wall time +4% to +32% across six interleaved runs (median
    ≈ +15%) on a loaded laptop running on battery;
  - ≈ 11 KB decoded per 20,000-row segment;
  - estimation of 2–13 µs per query on 8 segments, and 0.84 ms warm on
    1000 segments.
- **Found on the way:** an aggregate over 1000 small segments failed with
  `MEMORY_LIMIT_EXCEEDED`, because each parked partial held a 1 MiB
  reservation batch. It is fixed with `Accountant::trim`.

## Alternatives rejected
- **Exact NDV:** unbounded memory, and not mergeable.
- **HyperLogLog with bias-correction tables (HLL++):**
  - empirical tables are a format and maintenance burden;
  - Ertl's estimator is as accurate without them.
- **Precision 12 or higher:** four times the bytes for half the error,
  which estimates do not need.
- **Storing common values themselves:** strings would need truncation and
  space. Hashes are 8 bytes, and estimates only need a lookup.
- **Space-Saving instead of Misra–Gries:** similar cost, but
  over-estimates; lower bounds are safer for selectivities.
- **Sampling rows for NDV:** NDV from samples is badly biased; a sketch
  sees every value at about 5 ns.
- **Statistics refreshed by a background job (ANALYZE):** per-segment
  build at creation is what §10.2 asks for. It needs no scheduling, and
  segments are immutable.
- **Pruning from histograms:** histograms come from a sample, so pruning
  from them is unsound.

## Consequences
- **Format:** segments written with the option on carry extension 5;
  older readers ignore it. `strata indexes verify` reports older segments as
  not current, and `strata indexes rebuild` adds it.
- **Flush cost:** ingest-heavy deployments that do not use estimates can
  set `[storage] column_sketches = false`.
- **Not done:**
  - **correlated-column hints:** there is no syntax to declare them;
  - **per-operator estimates beyond filter and aggregation:** there are no
    joins;
  - **plan choices beyond the conjunct order:** hash-table presizing has
    since been added (ADR-0055); no
    memory admission from `est_groups` yet;
  - **`approx_count_distinct`:** since added by ADR-0050, with its own
    precision-12 state; it does not read these segment sketches.
