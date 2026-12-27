# ADR-0064: `count(DISTINCT x)`: exact, holding the values

- **Status:** Accepted
- **Extends:**
  - ADR-0050, which rejected an exact count until it could be bounded: here the
    query's memory limit bounds it;
  - ADR-0051/0052 (arguments read in place), ADR-0045 (partial cache).
- **Spec references:** Q-WEB-004 (exact distinct with a hash set), IV.66 (an
  approximate aggregate is never presented as exact).
- **Format:** none. States are in memory and in the in-memory partial cache.

## Context
- **The gap:** `approx_count_distinct(x)` is exact up to 256 values. An exact
  count needed `SELECT x, count(*) … GROUP BY x` and counting the rows, which
  returns one row per value and gives no count per group.
- **Large integers:** the approximate function hashes numbers as `f64`. 64-bit
  ids that differ in the low bits hash alike, so it can be too low by a factor
  of a hundred for snowflake-like ids. Its documentation now says so.

## Decision
### Semantics
- **Syntax:** `count(DISTINCT expr)`, with one expression. `DISTINCT` in any
  other function is an error.
- **Equality:** the exact order of `ORDER BY` (`eval::exact_num_cmp`): numbers
  are one value when they denote the same number. This is `=`, except that `=`
  rounds an integer to `f64` to compare it with a float. Beyond 2⁵³ that
  relation is not transitive (2⁵³ and 2⁵³ + 1 both "equal" the float 2⁵³), so
  it does not define a number of different values.
- **Not counted:** null, missing, NaN, lists and maps, as in
  `approx_count_distinct`. Over no values the result is 0.

### State (`stratadb_query::values::DistinctSet`)
- **Integers** (any number that is an integer in the `i64` range) are in a hash
  table of 8-byte values: 9 bytes a slot.
- **Everything else** is in a table of values: their bytes, each after a type
  tag, one after the other in one buffer, with an index entry of 8 bytes, the
  end offset, and a 9-byte hash slot.
- **Exactness:** a hash finds candidates; the value's own bytes decide.
- **Hash:** aHash with one random seed per process. Values cannot be crafted to
  collide (the fixed value hash v1 of the sketches could be), and partial
  states of other workers and other queries hash alike. The seed has no effect
  on results.
- **Dictionary columns:** each entry is hashed at most once per batch, and a
  small direct-mapped table remembers the (group, code) pairs already in their
  set. A repeated value costs one array lookup: no hash and no comparison.

### Memory
- **Reserved before it is allocated:** an insert that has to grow an array or a
  table first asks for the new array's whole size, on top of what is held (both
  exist while the elements move). A refusal is the query's usual
  `MEMORY_LIMIT_EXCEEDED`. The number of values never affects the result in
  any other way: there is no cap after which counting stops.
- **Merged states:** merging partials reserves in the same way, and the heap
  of a partial merged into another one is given back. (This applies to every
  aggregate; the sketches of ADR-0050/0056 were charged once per segment.)
- **Waves:** a state per segment holds every different value of that segment.
  So segments are read 4 per worker at a time and merged before the next ones
  (one at a time with one worker). Cutting a scan into waves changes no result,
  because partials are merged in segment order either way.
- **Partial cache:** a cached set is charged its heap. An entry over 1/16 of
  the cache is not kept, and now is not copied first either.

### Reporting
- `QueryStats::distinct_values_held`, in the HTTP stats and `EXPLAIN ANALYZE`:
  the values held by the final states.
- `EXPLAIN` says that the count is exact and holds every different value.

## Alternatives rejected
- **A set of 64-bit hashes:** 8 bytes a value whatever its length, but two
  values with one hash would be counted once. For 10⁸ values the chance is
  about 3·10⁻⁴; for crafted values it is certain. The result is promised to
  be exact.
- **Rewriting to a second `GROUP BY`:** two hash tables with the group key in
  every entry, and no way to combine it with other aggregates.
- **Falling back to the estimate over the limit:** an exact function that is
  sometimes approximate cannot be trusted.
- **A sorted list for small sets:** saves about 100 bytes in a group with few
  values, at the price of a second representation to merge.

## Consequences
- **Many groups with few values:** a set with one short string takes nearly 200
  bytes of heap, 20 times the value itself. An empty set takes none.
- **Over the memory limit** a query with `GROUP BY` continues on disk when the
  server allows it (ADR-0066); without `GROUP BY` there is one set, which must
  fit.
- **Not done:** splitting one set over the disk; `sum(DISTINCT x)` and others;
  `count(DISTINCT a, b)`; an answer from segment metadata.
