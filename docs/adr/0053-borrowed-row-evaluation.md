# ADR-0053: Borrowed per-row evaluation

- **Status:** Accepted
- **Extends:** ADR-0051 and ADR-0052, which applied the same idea to
  aggregate arguments read in place. This ADR applies it to the scalar
  evaluator.
- **Spec references:**
  - STRATA-SYS-09 (execution efficiency);
  - Appendix E (no optimization may change results).
- **Format:** none.

## Context
Some work does not use the vectorized filter (ADR-0038):
- row outputs, sort keys and computed group keys;
- computed aggregate arguments;
- predicates the vectorized filter cannot compile.

These go through the scalar evaluator, `eval_expr` / `eval_truth`, once
per row. Each call paid for copies it did not need:
- **Attribute lookup:** `Batch::datum` looked up a shredded attribute
  column by a `(Scope, String)` key. A borrowed name cannot query such a
  map, so it cloned the key string for every row.
- **Owned operands:** every operand became an owned `Value` before being
  used:
  - a comparison cloned both sides, including the literal;
  - `IN (…)` cloned every list element for every row;
  - `IS NULL` and `IS MISSING` cloned the value to test it;
  - `LIKE` cloned the string;
  - string columns (`service`, `trace_id`, …) allocated a `String` per
    row.

## Decision
### Attribute columns by scope (`exec::ByScope`)
- **What changes:** the batch's shredded and raw-encoded attribute
  columns are held as one `HashMap<String, V>` per scope. They are
  converted from storage's `(Scope, String)` map once per batch, by moving
  the entries.
- **Lookup:** `get(scope, &str)` borrows the name.
- **Callers:** the scalar evaluator, the group-key and argument sources,
  and the vectorized filter's attribute access.

### One borrowed reader: `Batch::datum_ref` and `eval_ref`
- **`datum_ref(column, row)`** returns an `ArgRef` (ADR-0052):
  - `Str(&str)` for string columns, severity names and the tenant;
  - `Val(&Value)` for body and attribute values;
  - `Owned` for the cheap scalars, raw-decoded values and whole maps.

  It is now the only definition of what a column reference evaluates to.
- **`eval_ref(expr, row)`** borrows literals too. `eval_expr` is
  `eval_ref(..).into_value()`, so callers that need an owned value pay one
  copy, as before, and no more.
- **`eval_truth` works on borrowed operands:**
  - comparisons and `IN` use `args::compare`, which is `compare_ref` with
    a `Str` comparing only with strings, as `Value::String` does;
  - `IS NULL` / `IS MISSING` test without copying;
  - `LIKE` matches the borrowed string.

### Equivalence
- **The reference:** the owned evaluator this replaces is kept verbatim in
  `exec::eval_ref_tests` as test code.
- **The property test:** random expression trees cover every operator and
  `time_bucket` over every column kind:
  - dictionary and plain strings;
  - severity, tenant, body;
  - shredded attributes and maps;
  - missing keys.

  Values cover every type, with null, NaN, empty strings and
  case-sensitive patterns. On random batches, **every sub-expression**
  must give the same value and the same truth as the reference: 512 cases.
- **Strengthening the test:** with only the root compared, and literals
  that all sorted below the tenant name, 3 of 8 mutations survived.
  Comparing every sub-expression, with literals between and around the
  column values, catches all 10 mutations tried.
- **End to end:** the before and after builds give identical result
  checksums on the timing queries.

## Evidence
Report `benchmarks/reports/2026-12-04-borrowed-row-evaluation.md` (laptop
on battery, load 4.5–8; the paired query runs also ran alongside a release
compile, so only their ratios are meaningful):
- **Per-row predicate evaluation** (in-process, borrowed against the
  owned reference, alternating, 9 rounds):

| predicate | speed-up |
|---|---|
| `attr = 'u1'` | 2.31× (74 → 32 ns/row) |
| `service = 'svc-1'` | 2.50× |
| `attr IN (5 strings)` | 3.28× (197 → 60 ns) |
| `IS NULL` | 1.73× |
| `attr > 700.0` | 1.31× |
| `body LIKE` | 1.16× |

- **Whole queries** (20 segments × 20,000 rows; before and after builds
  alternated in two runs of 6 paired rounds; median of the per-pair
  ratios, at 1 and 4 workers):

| query kind | speed-up |
|---|---|
| computed aggregate argument | 1.13–1.38× |
| computed group key | 1.10–1.17× |
| top-k sort key | 1.03–1.20× |
| row outputs | 0.98–1.13× |
| fully vectorized filter, which does not use this evaluator | 0.91–0.99× |

- **The vectorized filter query:** unexplained, and not resolved by the
  noisy second run. The only changed code on that query's path is a
  per-chunk attribute lookup and a per-batch map conversion, both
  microseconds per segment. An earlier run of a build with only `ByScope`
  measured 1.00–1.06× on the same query. It is recorded to be rechecked
  on an idle machine.

## Alternatives rejected
- **A `Borrow` impl for a `(Scope, &str)` key view:** this needs a
  trait-object key or an extra crate. Two maps keyed by `String` are
  plain std.
- **Changing storage's batch type:** the `(Scope, String)` map is part of
  the `ScanSource` contract shared with the bench and CLI. The per-batch
  conversion moves a handful of entries.
- **Returning `Cow<Value>` from the evaluator:** string columns would
  still need a `Value::String` built. `ArgRef::Str` avoids that, and the
  type already exists (ADR-0052).
- **A switch (`enable_*`):** the change is internal to the evaluator. The
  verbatim reference in tests checks it more strictly than a runtime
  switch could; there is nothing for operators to turn off.

## Consequences
- **Results and errors:** identical.
- **Row outputs:** they still allocate their own output values, which is
  required. Sort keys still built a `Vec<Datum>` per row (top-k) until ADR-0054.
- **Not done:**
  - **group keys from computed expressions:** `KeySrc::Eval` still
    encodes from an owned value;
  - **the top-k sort-key vector:** since read in place for the bound
    test (ADR-0054);
  - **the 0.91–0.99× on the vectorized filter query:** to be rechecked on
    an idle machine.
