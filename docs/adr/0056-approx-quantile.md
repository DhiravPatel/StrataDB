# ADR-0056: `approx_quantile(x, q)`: exact to 256 values, then a DDSketch

- **Status:** Accepted
- **Extends:**
  - ADR-0050 (`approx_count_distinct`), whose shape it follows: exact
    small states, a bounded sketch beyond, deterministic merges and
    flagged estimates;
  - ADR-0051/0052: column arguments are read in place.
- **Spec references:**
  - IV.66: explicit approximate quantile analytics, with opt-in syntax,
    clear result metadata, memory bounded by precision, partials that
    merge mathematically, and never presented as exact;
  - STRATA-ARCH-06-011: associative, commutative merges, checked by
    property tests;
  - STRATA-ARCH-06-012: sketch size bounded independently of input
    cardinality, documented per function.
- **Format:** none. States are in memory and in the in-memory partial
  cache only; nothing is persisted.

## Context
- **The gap:** percentiles of a numeric attribute (p50/p95/p99 latency)
  are the most common analytic over logs, and there was no way to ask for
  them.
- **Why not exact:** an exact quantile needs every value of a group, so
  its memory grows with the input. ARCH-06-012 asks for a bounded state.

## Decision
### Semantics
- **Syntax:** `approx_quantile(x, q)`. `q` is a number literal in
  `[0, 1]`; the result is a float.
- **Exact answer:** the value at 0-based position ⌊q·(n − 1)⌋ of the
  sorted values, with no interpolation. So `q = 0` is the minimum and
  `q = 1` the maximum.
- **Inputs:**
  - integers, unsigned integers and floats, as `f64`;
  - null, missing and NaN are skipped;
  - ±∞ are values;
  - anything else is a type error, with `avg`'s message shape;
  - no values give null.

### State (`stratadb_query::quantile::QuantileSketch`)
- **Exact phase:** up to 256 values (`EXACT_MAX`) are kept as they are,
  and the answer is exact.
- **Sketch phase:** a DDSketch with relative accuracy α = 1%. Let
  γ = (1 + α)/(1 − α).
  - A positive value `x` counts in bin ⌈log_γ x⌉; negatives count the same
    way by magnitude, in their own store. Zeros and ±∞ have counters.
  - A bin answers with `2γ^i/(γ + 1)`, which is within α of every
    magnitude in the bin.
  - So every answer is within α of the exact one (normal floats; zeros and
    infinities exactly).
- **Bound:** at most 2,048 bins per sign (`MAX_BINS`). A sign whose values
  span more than γ^2048 ≈ 5.6·10¹⁷ folds its smallest magnitudes into the
  lowest kept bin ("collapsing lowest"). Only quantiles that land in
  folded bins lose the bound. This is flagged per state and counted in
  `stats.quantile_folded`.
- **Memory per state:** at most 2 KiB exact, or 32 KiB of bins plus a
  header. A long-tailed 1 ms – 10 s latency uses about 460 bins (3.7 KiB).
  Growth is reported on every insert and charged to the query. Merged
  states (parallel partials, cached partials) are charged through
  `heap_bytes`.

### Determinism
The final state is a function of the multiset of inputs, whatever their
order and however partials are split:
- bins are counts, and merging adds them;
- a fold maps bin `i` to `max(i, hi − 2047)`, where `hi` is the largest
  bin seen. Folding at an earlier, smaller `hi` and again later equals
  folding once at the final `hi`;
- the state is bins exactly when more than 256 values were seen, on every
  path.

So parallel scans, cached per-segment partials and compaction give
results identical, bit for bit, to a sequential scan.

### Reporting
- **Stats:** `stats.quantile_estimated` and `quantile_folded`, also in
  the HTTP stats.
- **EXPLAIN:** an `Approximate:` line naming the algorithm, α and the bin
  bound. EXPLAIN ANALYZE adds the counts.
- **Cache keys:** `q` is part of the aggregate's `Debug`, and so of the
  partial-cache key. p50 and p99 never share cached partials.

## Equivalence and accuracy (tests)
- **`quantile` unit tests:**
  - **Small inputs:** exact up to 256 values, with NaN skipped and
    infinities kept; the switch at 257.
  - **Bin values:** every bin's value is within α across the normal range,
    including bin edges, `f64::MAX` and `MIN_POSITIVE`.
  - **Folding:** keeps the top quantiles and is flagged; memory stays
    bounded under 200,000 inserts over every bin of both signs, and the
    reported growth adds up to the heap held.
  - **Merge boundary:** two exact partials of 128 values stay exact; a 257th
    value switches to bins in any order; a folded partial passes its flag
    on.
- **Property tests (256 cases each):**
  - every quantile is bit-exact up to 256 values and within α beyond. The
    inputs are uniform, 16-decade values of both signs, ±0, ±∞, NaN and
    ties;
  - any split into partials, merged in either order, equals one pass,
    bins and answers alike;
  - folded sketches merge deterministically.
- **`tests/approx_quantile.rs`:**
  - **Against exact answers:** 200 groups of 65 values are bit-exact; 40
    groups of 325 values and the whole table are within α, for
    q ∈ {0, 0.5, 0.9, 0.95, 0.99, 1}. The values are a long-tailed
    integer / unsigned / float mix.
  - **Inputs:** null, missing and NaN are skipped; no values give null;
    strings, dictionary strings and booleans are errors.
  - **Column name:** `approx_quantile(attributes['lat'], 0.95)`.
  - **Execution paths:** identical bit for bit at parallelism 1, 3 and 4,
    with the argument path, vectorized filter, dense groups and presizing
    off, with a cache miss and a cache hit, and after compaction. A p99
    query does not reuse p50's cached partials.
  - **Memory:** the sketches are charged when sequential, when parallel and
    in the partial cache; a limit the count fits in refuses three
    quantiles on top.
  - **Parse errors:** for a missing, out-of-range, string or column `q`,
    for `*`, and for nesting. Integer `q` and upper-case names are
    accepted.
- **Mutations:** 12 are caught. Three first survived and are caught by
  the added tests:
  - the exact-merge boundary;
  - merged and cached states not charged;
  - a folded partial's flag lost in a merge.

## Evidence
Report `benchmarks/reports/2026-12-04-approx-quantile.md` (400,000 rows;
laptop on battery, load 6–7; `avg` and quantiles of the same column
alternating, 9 rounds):
- **Cost:** one quantile costs 1.21–1.76× an `avg` of the same column;
  two quantiles cost 1.66–2.42×.
- **Memory:** about 5 KB per state for a 1 ms – 10 s latency tail (about
  460 bins), never more than 32 KiB.
- **Accuracy:** the worst relative error against the exact answer is
  0.01000 over all 400,000 values. It is reached at a bin edge (exactly
  1.0 answers 0.99); the median errs by 0.0075 and p99 by 0.0029. Across
  the p99 of 200 groups of 2,000 values the worst error is 0.00992.

## Alternatives rejected
- **t-digest:** its merge depends on the order of centroids and the
  compression schedule. Parallel or cached partials would give results
  that differ from a sequential scan, which ADR-0050 rules out for
  approximate aggregates. Its error is in rank, not value; for latency
  percentiles a value bound is the useful one.
- **KLL:** randomized compaction. Deterministic results would need a seed
  tied to the data path, and parallel splits would still change the
  answer.
- **Exact quantiles with spilling:** unbounded state, and spilling does
  not exist yet (phase 12). This aggregate is approximate and says so.
- **Interpolated quantiles:** interpolation between neighbours is not
  defined for a value-bounded sketch, and would make the exact phase
  return values not in the data. The lower-position definition makes the
  exact phase return a real value.
- **Sharing one state among several quantiles of one column:** this would
  save memory for p50+p99 queries, but needs aggregate-state sharing in
  the planner. It is recorded as a follow-up.
- **`approx_percentile(x, 0–100)` and other spellings:** one name keeps
  the surface small. Aliases can be added without changing semantics.

## Consequences
- **New function:** results that are estimates are flagged, and existing
  aggregates are unchanged.
- **Not done:**
  - shared state for several quantiles of one argument;
  - `topK` / heavy hitters (Count-Min / Space-Saving);
  - quantiles over timestamps (relative error on epoch nanoseconds is
    meaningless; durations should be stored as numbers);
  - batch-vectorized sketch updates.
