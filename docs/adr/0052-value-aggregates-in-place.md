# ADR-0052: Value aggregates read in place; one definition of aggregate semantics

- **Status:** Accepted
- **Extends:** ADR-0051 (aggregate arguments read in place).
- **Spec references:**
  - IX.23 (aggregate functions: batch update API, mergeable state);
  - IV.66 §5 (batch updates);
  - Appendix E (no shortcut may change results).
- **Format:** none.

## Context
- **What ADR-0051 left:** `count(x)` and `approx_count_distinct(x)` read
  their column arguments in place, which made them 1.6–3.7× faster. `sum`,
  `avg`, `min` and `max` still evaluated each row into an owned `Datum`.
- **Not only strings:** a numeric attribute is cheap to copy, but its
  evaluation (`Batch::datum`) builds a `(Scope, String)` lookup key per
  row. That allocates even when the value itself does not. This is why
  `approx_count_distinct` over integers gained 2.5×.
- **Two copies of the semantics:** `AggState::update` held the semantics
  for evaluated values. Borrowed values needed the same rules for
  presence, numeric types, type errors and incomparable min/max, and
  two copies could drift.

## Decision
### One definition: `AggState::update_ref(ArgRef)`
- **`ArgRef`** (`stratadb_query::args`) is one row's argument:
  - `Missing`;
  - `Val(&Value)`, borrowed from shredded attributes, body or maps;
  - `Str(&str)`, borrowed from a string column, so no `Value` is built;
  - `Owned(Value)`, evaluated.
- **`update_ref` holds every aggregate's rules:**
  - presence: missing and null are skipped;
  - `count`: increment;
  - `sum`: exact `i128` for ints and uints, `f64` for floats;
  - `avg`;
  - `min` / `max`;
  - `approx_count_distinct`.
- **The reference path:** `update(star, Datum)` wraps the evaluated value
  in `ArgRef::Owned`. Both paths now share every line of the semantics;
  they differ only in how the value is obtained.
- **`min` / `max`:**
  - **Comparison:** they compare through `eval::compare_ref`.
  - **Strings:** a borrowed string against a string current value is
    compared as `str`. A borrowed string against anything else is
    incomparable, which is `compare_ref`'s rule (strings compare only with
    strings).
  - **Copies:** a value is copied only when it replaces the current one,
    instead of once per row.
  - **Errors:** the same message, with the same type names
    (`ArgRef::type_name` equals `Value::type_name`).
- **Merging partials:** `merge` passes partial min/max values as
  `ArgRef::Val`: no copy unless they replace.

### Use
- **Which aggregates:** all of them now take an `ArgSrc` when their
  argument is a column. `count` and `approx_count_distinct` keep their
  specialized `present` / `hash`; the others call `update_ref(src.get(i))`.
- **The switch:** `QueryOptions::enable_arg_refs` covers all of them. Off,
  everything evaluates as before.
- **The stat:** `args_in_place` counts value aggregates too.

### Equivalence
- **Property test (`args`):** `ArgSrc::get` gives presence, type name and
  value equal to `eval_expr`, for every source, including empty strings
  and NaN.
- **Integration test:** `sum`, `avg`, `min` and `max` over 17 arguments ×
  2 query shapes, × parallelism 1 / 3, × map projection on / off, in place
  against the reference path:
  - successful results must be equal;
  - failures must be the same error, with the same message at
    parallelism 1. With several workers, which worker's error surfaces
    first can vary, so only the kind is compared.
  - At least 100 successes and 40 errors are exercised.
- **Against the generator:** sums, string minima and maxima, and averages
  are also checked against values computed from the generator.
- **Unit test of `min_max`:** borrowed strings, empty strings, and a
  string against an integer give the same error as the reference.
- **Mutations:** 10 mutations are caught. The two that first survived (a
  borrowed string against a non-string value, and empty strings) are
  caught by the added tests.

## Evidence
Report `benchmarks/reports/2026-12-04-value-aggregates-in-place.md`
(400,000 rows; laptop on battery, load ≈ 8; in place and reference
alternating, 9 rounds):

| query | 1 worker | 4 workers |
|---|---|---|
| `sum(attributes['id'])`, `avg(attributes['lat'])` | 2.77× | 2.49× |
| `min` / `max` of a float attribute | 3.03× | 3.26× |
| `min` / `max` of a string attribute | 2.41× | 2.57× |
| `min` / `max` of `service` (dictionary) | 3.33× | 3.90× |
| `min` / `max` of `trace_id` | 2.41× | 2.51× |
| `max(body)` | 1.66× | 1.74× |
| grouped `avg` + `max` | 2.25× | 2.10× |

- **Control:** `GROUP BY` with only `count(*)` measures 1.03× / 1.11×, with
  overlapping ranges.
- **Not affected:** `min/max(event_time)` is answered from segment
  metadata (0.01 ms) either way.

## Update 2026-12-27: loops per argument source
`exec/fold.rs` picks the loop of an aggregate once per chunk, by where the
argument comes from, instead of matching on it for every row.
- **`count(x)`** tests the dictionary code, the span or the value directly.
- **`sum`, `avg`, `min`, `max`** of a number update the state without going
  through `update_ref` when that takes only arithmetic
  (`AggState::fold_number`). Every other case (a type's first value, NaN, other
  types) still goes to `update_ref`, which stays the only definition.
- **`min` and `max` of strings** compare with the current value first and copy
  only a better one.
- **`min`, `max` and `approx_count_distinct`** of a dictionary column remember
  the last 256 (group, code) pairs and skip repeats: folding the same value in
  again changes nothing.
- **`approx_quantile`** counts a value whose bin exists without the checks for
  growth and folding.

The property test `shortcuts_equal_the_definition` compares states bit for bit;
`query/tests/chunk_loops.rs` compares random queries with the reference path.

Measured as in ADR-0037's update of this date, instructions per row on segments:
`avg` + `max` + `count` by service 597 to 273, `min(service)` +
`max(trace_id)` by severity 506 to 158, `approx_count_distinct(service)` 243 to
76, `approx_quantile` 517 to 372.

## Alternatives rejected
- **A typed numeric column per attribute (f64/i64 arrays):** shredded
  attributes are `Datum` vectors with mixed types per key, and sum keeps
  ints exact. Borrowing gives the gain without a new column type. Typed
  numeric shredding is a storage decision for another ADR.
- **Keeping two `update` implementations:** that duplicates the rules the
  tests must keep equal. A single `update_ref` makes the reference path
  differ only in where the value comes from.
- **Fixing `Batch::datum`'s per-row key allocation for every expression:**
  it would also speed filters, outputs and sort keys, but changes the
  batch's attribute maps (keyed by `(Scope, String)`). That is a separate
  change with its own A/B.

## Consequences
- **Results and errors:** identical with the switch on or off.
- **Memory:** unchanged. A min/max string state is still charged a fixed
  16-byte allowance, as before this change.
- **Not done:**
  - per-row attribute key allocation in `Batch::datum`: since removed,
    with predicates evaluated on borrowed values (ADR-0053);
  - updates over the selection vector;
  - typed numeric shredded columns.
