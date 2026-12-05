# ADR-0054: Top-k sort keys read in place

- **Status:** Accepted
- **Extends:** ADR-0053 (borrowed per-row evaluation), which left the
  top-k sort-key vector as open work. Uses the top-k bound of ADR-0043 /
  ADR-0048.
- **Spec references:**
  - STRATA-SYS-14-003 (top-k bound);
  - STRATA-SYS-09 (execution efficiency);
  - Appendix E (no optimization may change results).
- **Format:** none.

## Context
- **The bound test:** a row query with `ORDER BY … LIMIT k` keeps a bound,
  the k-th row so far. A row that sorts strictly after it can never be in
  the result, so its outputs are not built (`topk_rows_skipped`).
- **The cost before:** to run that test, every row evaluated its sort keys
  into an owned `Vec<Datum>`, and so copied each string key. Most rows
  lose to the bound, so for most rows that vector was built and thrown
  away.

## Decision
### Borrowed order: `args::sort_cmp(&ArgRef, &Datum)`
- **One definition of the order:** `eval::sort_cmp` is now a wrapper
  over `eval::sort_cmp_vals(Option<&Value>, Option<&Value>)`, which
  holds the rules:
  - type rank;
  - null, then missing, last;
  - exact numeric order;
  - NaN after numbers;
  - lists and maps compared by their canonical bytes.
- **Each `ArgRef` form:**
  - `Val` and `Owned` call `sort_cmp_vals`;
  - `Missing` passes `None`;
  - `Str` (a borrowed string column value) uses `eval::sort_cmp_str`. It
    orders exactly as `Value::String` would: the string rank
    (`STRING_RANK`, shared with `type_rank`) against other types, then
    `str` order.

### The bound test: `Ctx::after_bound`
- **Reading the keys:** each order key is evaluated with `eval_ref` and
  compared with the bound's key, honouring `DESC`. The row id breaks ties,
  as in `cmp_position`.
- **When copies happen:** only rows that pass the test build their output
  and key vectors, as before.
- **Errors:** every key is still evaluated, even after an earlier key has
  decided the order. A key that fails to evaluate therefore fails the
  query, as when the keys were collected first.

## Equivalence
- **Exhaustive comparator test (`args`):** 24 values, every pair, in every
  borrowed form (`Val`, `Owned`, `Str`, `Missing`), against
  `eval::sort_cmp`. The values cover:
  - every sort rank;
  - `2^53 + 1` against `2^53` (only exact comparison orders these);
  - `u64::MAX`, infinity, NaN;
  - empty and case-differing strings;
  - lists and maps.
- **Property test on real evaluations (`exec::eval_ref_tests`):** for every
  sub-expression of random expression trees, on random batches, the
  borrowed value of each row against every row's owned value must order
  as `eval::sort_cmp` does (512 cases).
- **Whole queries (`tests/sort.rs`):** results are identical with the
  bound on and off. The queries cover:
  - dictionary and plain string keys;
  - mixed numeric types in one key;
  - missing values;
  - multi-key orders;
  - parallelism 1 and 4.

  A page whose key is missing everywhere checks that rows are still
  skipped on the row id alone.
- **Mutations:** 8 are caught, including a reversed `DESC`, an ignored
  row-id tie-break and later keys overriding earlier ones. The tie-break
  mutation first survived: results stay correct and only fewer rows are
  skipped. The paged all-ties test was added to catch it.

## Evidence
Report `benchmarks/reports/2026-12-04-topk-keys-in-place.md`:
- **Setup:** 20 segments × 20,000 rows. Before and after builds ran
  alternately, 6 paired rounds, on AC power with load 5.6–8.3. The table
  gives the median of the per-pair ratios; every pair below was faster.

| top-k query | 1 worker | 4 workers |
|---|---|---|
| `ORDER BY attributes['lat'] DESC LIMIT 10` (float) | 1.63× | 1.76× |
| `ORDER BY attributes['user'] LIMIT 10` (string) | 2.04× | 2.13× |
| `ORDER BY service DESC, attributes['lat'] LIMIT 10` | 1.97× | 1.80× |

- **Controls:** the queries whose code did not change measure 0.85–1.14×
  in the same runs, which is the noise band.
- **Checksums:** result checksums are identical across both builds and
  every round.

## Alternatives rejected
- **Normalized key bytes for the bound test:** the normalized sort keys
  (ADR-0043) are built for rows that are kept, and are truncated for long
  strings, so they would still need a fallback comparison. Borrowing
  needs no encoding and no fallback.
- **A runtime switch:** the change is internal to the executor and has no
  operator-visible behaviour. The bound itself can already be turned off
  (`enable_topk_bound`), and the tests compare against that.
- **Stopping at the deciding key:** this would skip evaluating later keys.
  It could hide an evaluation error that the previous code reported, so
  every key is still evaluated; the evaluation is borrowed and cheap.

## Also: computed group keys
- **What changed:** `KeySrc::Eval`, the group-key source for expressions
  that are not plain columns, now encodes from `eval_ref`.
  - A borrowed string (the tenant, say) goes through
    `encode_string_value`, with no `Value` built.
  - Values go through `encode_value`.
- **Equivalence:** the existing 1,000-case
  `vector::group_key_into_equals_group_key_bytes` proptest checks that
  the bytes equal `group_key_bytes(eval_expr(..))` for every column kind,
  `time_bucket` and literals. Encoding a borrowed string as bytes is
  caught.
- **No speed claim:** computed keys (`time_bucket`, comparisons) yield
  small owned scalars, which `eval_expr` already moved without copying.
  Only string-valued fallbacks save an allocation, so no gain is claimed.

## Consequences
- **Results and errors:** identical.
