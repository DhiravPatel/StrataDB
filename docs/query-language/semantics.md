# StrataQL v0 semantics (normative)

## Scope and tenancy
A query runs against a **snapshot of the authenticated tenant only**. There is
no syntax to address another tenant; `tenant_id` is a constant column equal to
the caller's tenant, so `WHERE tenant_id = 'other'` matches nothing.

Two tables exist, both with the event schema:
- `logs`: the tenant's events.
- `system.query_log`: one row per query the tenant ran. See
  `docs/api/http.md` for its columns.

Each tenant sees only its own rows in either table. `system.query_log` is
unavailable when it is disabled in the server configuration
(`unsupported`), and in embedded use over a bare snapshot.

## Values
| Column | Type |
|--------|------|
| `event_time`, `ingest_time` | timestamp (ns, UTC) |
| `service`, `severity_text`, `trace_id`, `span_id`, `event_id`, `tenant_id` | string or missing |
| `severity` | string: `UNSPECIFIED TRACE DEBUG INFO WARN ERROR FATAL` |
| `severity_number` | int: 0, 1, 5, 9, 13, 17, 21 |
| `body` | any value or missing |
| `attributes['k']`, `resource_attributes['k']` | the stored typed value, or missing |

## Missing vs null
`IS NULL` is true only for a present null. `IS MISSING` is true only for an
absent field. `count(expr)` counts values that are neither.

## Three-valued logic
Comparisons with missing or null, or between incomparable types, are
**unknown**. `NOT unknown` is unknown; `AND`/`OR` follow Kleene logic.
`WHERE` keeps rows whose predicate is **true**. Consequently
`attributes['region'] != 'x'` does not match rows lacking `region`.

## Comparison
Numbers (int, uint, float) compare numerically with each other (int↔float via
f64). Strings compare by bytes (UTF-8, case-sensitive); booleans, timestamps
and bytes compare only within their own type. Lists and maps are incomparable.
There is **no implicit coercion**: comparing a canonical column with a literal
of the wrong type is a planning error (e.g. `event_time > '2026-01-01'` must be
written `event_time > TIMESTAMP '2026-01-01T00:00:00Z'`).

`LIKE` is case-sensitive, `ILIKE` folds case (Unicode simple lowercase); `%`
matches any run, `_` one character, `\` escapes. Non-string values are unknown.
`x IN (…)` is true if equal to any element, unknown if no element is equal but
some comparison was unknown, false otherwise.

## Aggregation
`count(*)` counts rows; `count(e)` non-null present values; `sum`/`avg` accept
only numbers (other types → error), `sum` of ints is exact (i128) and returns
int when it fits; `min`/`max` over incomparable values → error. Over zero rows,
`count` = 0 and the others are null.

`approx_count_distinct(e)` (ADR-0050) counts distinct values that `=` can
tell apart: `5` and `5.0` are one value; null, missing, NaN, lists and maps
are not counted; over zero rows it is 0. It is **exact up to 256 distinct
values**. Beyond that it is a HyperLogLog estimate (precision 12, relative
standard error ≈ 1.6%, never below 257). State: at most 2 KiB exact or 4 KiB
of registers per group, charged to the query's memory limit. Results do not
depend on parallelism, caches or compaction. `stats.distinct_estimated`
counts the results that are estimates, and EXPLAIN states the algorithm.
`approx_quantile(e, q)` (ADR-0056) returns the `q` quantile of the numeric
values of `e`, as a float. `q` is a number literal from 0 to 1.
- **Definition:** the exact answer is the value at 0-based position
  ⌊q·(n − 1)⌋ of the `n` values in ascending order, with no interpolation.
  So `q = 0` is the minimum, `q = 1` the maximum, and the median of an even
  count is the lower middle value.
- **Inputs:**
  - integers, unsigned integers and floats mix, compared as `f64`;
  - null, missing and NaN are skipped;
  - ±∞ are values;
  - strings, booleans and other types are an error;
  - over no values the result is null.
- **Accuracy:**
  - **exact up to 256 values** per group;
  - beyond that a DDSketch, within **1% relative error** of the exact
    answer (zeros and infinities are exact).
  - The bound holds unless one sign's values span more than about
    5.6·10¹⁷ (2,048 bins). The smallest magnitudes then fold into one bin,
    and `stats.quantile_folded` counts the results affected.
- **State:** at most 2 KiB exact, or 32 KiB of bins (typically a few KiB)
  per group and call, charged to the query's memory limit.
- **Determinism:** results do not depend on parallelism, caches or
  compaction.
- **Reporting:** `stats.quantile_estimated` counts the results that are
  estimates, and EXPLAIN states the algorithm.
- **Several quantiles:** each call keeps its own state, so p50 and p99 of
  one column keep two.

Column arguments of every aggregate are read in place (ADR-0051/0052).
This is faster, and never different in result or error. No
exact aggregate is ever replaced by it; there is no `count(DISTINCT e)`.

Every non-aggregate output must appear in
`GROUP BY`. `time_bucket(INTERVAL 'w', ts)` floors to a multiple of `w` since
the Unix epoch.

## Ordering and limits
`ORDER BY` uses a total order: by type (bool < number < timestamp < string <
bytes < list < map < null), then value; **null and missing sort last in ASC
and first in DESC**.
- **Numbers:** they compare exactly, so an integer and a float compare as
  the numbers they denote, without rounding the integer to a float.
  `-0.0` equals `0`, and NaN sorts after every other number.
- **Stability:** sorting is stable. Without `ORDER BY`, row order is
unspecified (currently source order) and `LIMIT` may stop scanning early.

## Pagination
`LIKE`/`ILIKE` never depend on indexes for correctness: trigram filters
(ADR-0005) only skip segments that cannot contain a literal run of the pattern.

Row queries can be paginated (`execute_page`; HTTP `page_size` / `cursor`;
ADR-0023). Pages follow the total order `ORDER BY keys…, then commit order
(seq, idx)`; without `ORDER BY`, commit order. Pages never overlap; every row
visible to the first page is returned exactly once (unless retention removes it
meanwhile); rows committed after the first page are excluded; `LIMIT` caps the
total across pages. Aggregates and `EXPLAIN` cannot be paginated (over HTTP a
`page_size` is ignored for them). A cursor is
valid only with the same tenant and query text (surrounding whitespace ignored).

## Parallel execution
Segments of sorted and aggregate queries are scanned in parallel
(`QueryOptions::parallelism`, default min(CPUs, 8); 1 = sequential). Results
are identical to a sequential scan — same rows, same order including ties,
same group order — except that float `sum`/`avg` may differ in the last bits
because additions happen in a different order (still deterministic for a given
set of segments). Budgets apply to the whole query.

## Budgets (QueryOptions)
Timeout (default 30 s) → `timeout`; cancellation → `cancelled`; rows scanned
(100 M), result rows (100 k; add `LIMIT`), memory (256 MiB embedded; the
server uses `[memory] max_query_memory_bytes`) → `resource_exhausted`, not
retryable, because the same query would meet the same limit again. No
partial results are returned in v0.

Memory counts the result rows and aggregation groups held, plus the column
batch being scanned. The batch is reserved before it is read, from the
source's metadata. A query is also limited by its tenant's
`query_memory_bytes` quota and by the server's query pool (ADR-0030). Those
are shared, so a refusal there is retryable, unless the query by itself is over
the limit.

## EXPLAIN
`EXPLAIN` plans without scanning: columns read, time range, required keys,
severity set, segments pruned per reason. `EXPLAIN ANALYZE` executes and adds
rows scanned/matched, segment bytes read, peak memory estimate, and elapsed
time. Pruning never changes results (property-tested against an unpruned run
and an independent reference evaluator).

When a source is read in stages (ADR-0063), `EXPLAIN` adds the line
`read in stages: ...`: filter columns first, then the rest for the rows that are
left. `EXPLAIN ANALYZE` adds `Late materialization: N of M row(s) read in full`.
Results are the same either way.
