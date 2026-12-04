# ADR-0051: Aggregate arguments read in place

- **Status:** Accepted
- **Spec references:**
  - IX.23.13 (approximate aggregates: "batch update API (update over
    selection)");
  - IV.66 §5 (batch/vector updates);
  - STRATA-SYS-09-008 (aggregation on codes, ADR-0037), here applied to
    arguments instead of keys.
- **Format:** none. It changes how a batch is read, not what is stored.

## Context
- **The reference path:** for every selected row and every aggregate, the
  executor evaluated the argument into an owned `Datum`
  (`eval_expr(arg, batch, i)`). For a string column, that is a `String`
  allocation and copy per row:
  - `count(x)` used the copy only to test presence;
  - `approx_count_distinct(x)` (ADR-0050) used it only to hash.
- **The profile hypothesis:** after ADR-0050, `count(attributes['user'])`
  took 69 ms over 400,000 rows. `GROUP BY attributes['user']`, which
  encodes its keys by reference (`KeySrc`), took 49 ms over the same rows
  and built 98,154 groups. The difference pointed at materialization, not
  at the aggregate work. The A/B below confirms it: reading in place
  halves those queries.

## Decision
### `ArgSrc` (`stratadb_query::args`)
- **Resolved once per batch** for each `count(x)` and
  `approx_count_distinct(x)` with an argument, like a group key source.
- **What it answers, by reference:**
  - `present(i)`: a present, non-null value (what `count` counts);
  - `hash(i)`: the value hash v1, or `None` for missing, null, NaN, lists
    and maps (what the sketch inserts).
- **Sources:**

| Argument | Source | Per row |
|---|---|---|
| `service`, `severity_text`, `trace_id`, `span_id`, `event_id`, dictionary-encoded | `Dict` | code test; hash cached per dictionary entry |
| the same, plain | `Strs` | `&str` borrowed |
| `severity` | `Severity` | name of the code (static) |
| `body`, shredded `attributes['k']` / `resource_attributes['k']` | `Values` | `&Value` borrowed |
| attribute from the whole map (no projection) | `Map` | `BTreeMap::get` borrowed |
| raw-encoded attribute, expressions, scalars, whole maps | `Eval` | the reference path |

- **Dictionary hash cache:**
  - `dict.len() + 1` slots of `Option<u64>`, filled on first use of each
    code;
  - built only when values are hashed (`count` needs none);
  - charged to the query's memory while the batch runs, then released.
- **Other aggregates** (`sum`, `avg`, `min`, `max`) keep the reference
  path: they need the value itself, and numbers do not allocate.

### Equivalence
- **The contract:** every answer equals the one computed from
  `eval_expr(arg, batch, i)`.
- **How it is tested:**
  - a property test compares every source with evaluation row by row,
    over random dictionaries, codes and values of every type, including
    cache reuse;
  - an integration test compares whole query results, in place against
    the reference path, for 15 arguments × 3 query shapes × parallelism
    1 / 3 × map projection on / off, plus attributes used as group keys;
  - an independent check computes the expected counts from the generator.
- **Mutations:** 12 mutations of the sources and 3 of the wiring are
  caught.

### Switches and observability
- **`QueryOptions::enable_arg_refs`** (default on). Off selects the
  reference path. Results never change, so it exists for A/B tests and
  rollback.
- **`QueryStats::args_in_place`:** the argument sources read in place, one
  per batch and aggregate. Also in the HTTP `stats` as `args_in_place`.

## Evidence
Report `benchmarks/reports/2026-12-04-aggregate-arguments-in-place.md`:
- **Data:** 400,000 rows in 20 segments, on AC power.
- **Method:** in place and reference alternate per round, 9 rounds,
  medians. The min–max ranges do not overlap.
- **Results, 1 worker:**

| query | speed-up |
|---|---|
| `count(attributes['user'])` | 2.08× |
| `approx_count_distinct(attributes['user'])` | 1.95× |
| `approx_count_distinct(attributes['id'])` | 2.48× |
| `count(service)` (dictionary) | 3.51× |
| `approx_count_distinct(service)` | 3.67× |
| `count(trace_id)` / `approx_count_distinct(trace_id)` | 1.92× / 2.02× |
| `count(body)` | 1.72× |
| grouped `approx_count_distinct` | 1.90× |

- **Results, 4 workers:** 1.61–3.67×.
- **Control:** `GROUP BY attributes['user']` does not use arguments and
  measures 1.02× / 0.99×.
- **Against the exact alternative:** `approx_count_distinct(user)` now
  takes 36 ms against 62 ms for the exact `GROUP BY user` (it took 73 ms
  before).

## Alternatives rejected
- **Borrowing `Datum`s from `eval_expr` (`Cow`):** that changes the
  evaluator's signature for every expression and caller. Most aggregate
  inputs needing speed are plain columns, which a source covers.
- **Hashing the whole dictionary up front:** with a selective filter, a
  large dictionary would be hashed for a few rows. Lazy filling costs one
  branch per row.
- **A per-code count for `count(x)` on dictionaries, as `count(*)` does
  on dense keys:** a further gain only for dictionary columns. The code
  test is already a single compare.
- **Extending `KeySrc`:** it pre-encodes every dictionary entry as a key,
  which arguments do not need.

## Consequences
- **Memory:** a dictionary column's hash cache is transient query memory:
  16 bytes per dictionary entry per hashed argument.
- **Not done:**
  - **`sum`/`avg`/`min`/`max`:** still evaluated per row. Their numeric
    columns do not allocate, but a typed numeric argument source could
    remove the `Value` construction too;
  - **Updates over the selection vector:** updates still run per row,
    inside the row loop.
