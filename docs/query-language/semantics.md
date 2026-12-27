# StrataQL v0 semantics (normative)

## Scope and tenancy
A query runs against a **snapshot of the authenticated tenant only**. There is
no syntax to address another tenant; `tenant_id` is a constant column equal to
the caller's tenant, so `WHERE tenant_id = 'other'` matches nothing.

Two tables hold events and have the columns under [Values](#values):
- `logs`: the tenant's events.
- `system.query_log`: one row per query the tenant ran. See
  `docs/api/http.md` for its attributes.

Each tenant sees only its own rows in either table. `system.query_log` is
unavailable when it is disabled in the server configuration
(`unsupported`), and in embedded use over a bare snapshot.

The other `system.*` tables, such as `system.parts` and `system.metrics`, are
made by the server for each query and have columns of their own:
[system tables](system-tables.md). A name in a query is a column of the table in
its `FROM`; the same name can mean something else, or nothing, in another table.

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

`x BETWEEN a AND b` is `x >= a AND x <= b`: both bounds are included, and
nothing matches when `a` is greater than `b`. `x NOT BETWEEN a AND b` is
`x < a OR x > b`, which is unknown for a missing `x`, so `WHERE` drops that row.
The parser replaces one by the other. A `BETWEEN` therefore skips segments and
runs exactly as the comparisons do, and `EXPLAIN` and a column without an alias
show the comparisons.

## Aliases and positions
`GROUP BY` and `ORDER BY` accept a select item by its alias or by its position
from 1; `HAVING` accepts aliases. `WHERE` accepts neither, because it runs before
the select list, and neither do the arguments of aggregate functions.

```sql
SELECT time_bucket(INTERVAL '5 minutes', event_time) AS bucket, count(*) AS n
FROM logs GROUP BY bucket HAVING n > 100 ORDER BY 1
```

- **A column wins over an alias of the same name**, in all three clauses. With
  `SELECT attributes['svc'] AS service`, `GROUP BY service` groups by the column
  `service`, and the query is refused with a message that says so. Use the
  position, the expression or another alias.
- An alias is compared by its exact letters; columns ignore the case.
- In `GROUP BY` and `HAVING`, an alias given to two different expressions is
  refused. `ORDER BY` takes the first one.
- A `GROUP BY` key can be neither an aggregate nor, with `SELECT *`, a position.

Until ADR-0074, `GROUP BY 1` grouped by the constant 1, which put all rows into
one group. `GROUP BY (1)` still does.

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

`count(DISTINCT e)` (ADR-0064) counts the different values of `e`, exactly.
- **Equality:** that of `=`. Numbers are one value when they denote the same
  number: `5` and `5.0` are one, `-0.0` is `0`. Strings, booleans, timestamps
  and bytes equal only values of their own type.
- **Large integers:** an integer and a float are compared exactly, with no
  rounding. `=` rounds an integer beyond 2⁵³ to compare it with a float, which
  makes `=` itself inconsistent there. `approx_count_distinct` rounds
  such integers too and counts neighbours as one, so it can be far too low for
  64-bit ids; `count(DISTINCT e)` never does that.
- **Not counted:** null, missing, NaN, lists and maps. Over no values it is 0.
- **Memory:** each group holds every different value once: about 10 to 20 bytes
  for an integer; for a string 20 to 40 bytes and one to two times its length.
  All of it is charged to the query's memory limit. Over the limit the query
  continues on disk where that is allowed ([Budgets](#budgets-queryoptions)), or
  fails with `resource_exhausted`; it never returns a smaller number. When the
  values of one group do not fit, use `approx_count_distinct(e)`, which needs at
  most 4 KiB per group.
- **Reporting:** `stats.distinct_values_held` is the sum of the counts.

`approx_top_k(e, k)` (ADR-0065) returns the `k` most frequent values of `e`
with their counts. `k` is a number literal from 1 to 1000.
- **Result:** a list of at most `k` objects `{"value", "count", "error"}`,
  most frequent first; equal counts are ordered by smaller `error`, then by
  value. The value keeps its type; a number that is an integer is returned as
  one (`5` for `5.0`). Over no values the list is empty.
- **Equality:** that of `count(DISTINCT e)`. The same values are not counted.
- **Accuracy:**
  - **exact while a group has at most 1024 different values** (4·k for `k`
    above 256): every `error` is 0.
  - Beyond that, Space-Saving counters: the true count of each value is between
    `count - error` and `count`. `error` is at most 1/513 (0.2%) of the values
    counted in the group, or 1/(2·k + 1) for `k` above 256. Every value that
    occurs more often than that has a counter, so it is only left out of the
    list for one with a count at least as high.
- **State:** at most 1024 values (4·k for `k` above 256) and their counters
  per group and call, charged to the query's memory limit; so are the lists of
  the rows returned.
- **Determinism:** the result does not depend on parallelism or caches. An
  estimate can change, within its bounds, when segments are flushed or
  compacted, because values are then counted in another order.
- **Reporting:** `stats.top_k_estimated` counts the results that are estimates,
  and EXPLAIN states the algorithm.
- **`ORDER BY`** on the list itself is allowed and deterministic, but of little
  use: lists compare by their encoded bytes.

Column arguments of every aggregate are read in place (ADR-0051/0052).
This is faster, and never different in result or error. No
exact aggregate is ever replaced by an approximate one.

Every non-aggregate output must appear in
`GROUP BY`. `time_bucket(INTERVAL 'w', ts)` floors to a multiple of `w` since
the Unix epoch.

`GROUP BY` puts values into one group when they are identical, type included.
The integer `5` and the float `5.0` are two groups, although `5 = 5.0` is true.
Null is a group, and missing is another.

### HAVING
`HAVING` keeps the groups for which its condition is **true**, as `WHERE` does
for rows.
- **When:** after all groups are complete, before `ORDER BY` and `LIMIT`.
  `LIMIT 5` returns five groups that satisfy the condition, if there are as many.
- **What it can use:** group keys, any aggregate (also one that is not in the
  select list), aliases and literals. Another column is an error.
- **Without `GROUP BY`** there is one group, all matching rows. The answer is one
  row or none.
- **Types:** a comparison of an aggregate or key with a literal of the wrong type
  is a planning error, as for columns: `count(*) > '5'`.
- **Cost:** every group is computed and held before the condition is checked, so
  `HAVING` does not lower the memory a query needs. A condition on a group key
  belongs into `WHERE`, where it can skip segments.
- `stats.distinct_estimated`, `stats.quantile_estimated` and the groups in
  `EXPLAIN ANALYZE` count before `HAVING`.

### SELECT DISTINCT
`SELECT DISTINCT a, b` returns each combination of values once. It is planned as
`SELECT a, b … GROUP BY a, b`: the same rule for what is one value (`5` and
`5.0` are two, and so are null and missing), the same memory limit, and the same
plan in `EXPLAIN`.
- **Order:** unspecified without `ORDER BY`, as for `GROUP BY`.
- **`ORDER BY`** can only name selected values: by expression, alias or position.
  Any other value could differ between the rows that became one.
- **`LIMIT`** counts distinct rows. All matching rows are read all the same.
- **`DISTINCT *`** compares every column, `event_id` included, so it rarely
  removes anything.
- It cannot be combined with `GROUP BY`, `HAVING` or aggregate functions.

## Ordering and limits
`ORDER BY` uses a total order: by type (bool < number < timestamp < string <
bytes < list < map < null), then value; **null and missing sort last in ASC
and first in DESC**.
- **Numbers:** they compare exactly, so an integer and a float compare as
  the numbers they denote, without rounding the integer to a float.
  `-0.0` equals `0`, and NaN sorts after every other number.
- **Repeated keys:** a key that repeats an earlier one is ignored, whatever its
  direction, and `EXPLAIN` leaves it out: the rows it would order are equal in
  it.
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
total across pages. Aggregates, `SELECT DISTINCT` and `EXPLAIN` cannot be
paginated (over HTTP a `page_size` is ignored for them). A cursor is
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

**Continuing on disk (ADR-0066).** With `QueryOptions::spill` (the server's
`[limits] spill_max_bytes_per_query`; off by default) a `GROUP BY` or `ORDER BY`
that outgrows its memory limit goes on in temporary files. Rows, their order,
every bit of a float `sum` and the errors are those of the query in memory. It
does not help:
- an aggregation without `GROUP BY`, or rows without `ORDER BY`
  (`SELECT DISTINCT` is a `GROUP BY`);
- a sorted result that is itself over the limit, unless it is streamed,
  paginated or limited;
- a single batch of columns, or a single group, over the limit.

`EXPLAIN ANALYZE` adds a `Spill:` line and counts the spilled partitions.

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
