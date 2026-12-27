# ADR-0065: `approx_top_k(x, k)`: Space-Saving counters with stated errors

- **Status:** Accepted
- **Extends:** ADR-0056, which left the heavy hitters open; ADR-0064, whose
  value table and memory accounting it uses.
- **Spec references:** IV.66 (opt-in syntax, bounded mergeable state, clear
  result metadata), STRATA-ARCH-06-012 (state size bounded independently of
  the number of different values).
- **Format:** none. States are in memory and in the in-memory partial cache.

## Context
`SELECT x, count(*) … GROUP BY x ORDER BY 2 DESC LIMIT k` answers "which are the
most frequent values" exactly, with one group per different value, and only for
the whole result. There was no way to ask it per group ("the top 3 paths of each
service") or with bounded memory.

## Decision
### Semantics
- **Syntax:** `approx_top_k(expr, k)`, `k` a whole number from 1 to 1000.
- **Values:** equality and the values not counted are those of
  `count(DISTINCT x)`. A number that is an integer is returned as an integer,
  so what is shown does not depend on which form came first.
- **Result:** a list of maps `{value, count, error}`, by count, then smaller
  error, then value.
  - **Why this shape:** it needs no new type in the JSON output, the CLI, the
    SDKs and Studio, which all show lists and maps already. The value keeps its
    type, which it would lose as the key of a `{value: count}` map, and the
    names say what the two numbers are, which a `[value, count, error]` triple
    does not. The error is with each count, because it differs between values.

### State (`stratadb_query::topk`)
- **Counters:** `capacity(k) = max(1024, 4k)` values with a count and an error.
  While the values fit, counts are exact.
- **Eviction:** one value more, and only the best `capacity / 2` stay. The
  *floor* becomes the highest count dropped: no value without a counter occurs
  more often. A new counter starts at the floor, with the floor as its error.
  This is Space-Saving, evicting half the counters at once instead of one per
  new value, so a stream of new values costs O(1) each and no heap or linked
  list is needed.
- **Bound:** raising the floor by `d` takes `d` from at least `capacity/2 + 1`
  counters, and the parts of the counters above the floor sum to at most the
  number `n` of values counted. So `error ≤ floor ≤ n / (capacity/2 + 1)`,
  1/513 of the group's values for `k ≤ 256`.
- **Merging:** counts and errors of one value add up; a value unknown to one
  side gets that side's floor as count and error; the floors add up; then the
  same eviction. The sums in the argument add up as well, so the bound holds
  for any number of merges and does not grow with them.

### Determinism
- Exactness depends only on the set of values: a group is exact when it has at
  most `capacity` different values, on every path.
- An estimate depends on the order of values and on how partials are cut. So a
  query with `approx_top_k` always computes one state per segment and merges
  them in segment order, then adds the memtable's rows, also with one worker
  and without a partial cache. Ties are broken by the value, never by a hash
  or its seed. Results are therefore identical for any parallelism, any state
  of the partial cache, and every execution path.
- **They do depend on the segments:** a flush or a compaction changes the order,
  and an estimate may change within its bounds. `approx_count_distinct` and
  `approx_quantile` do not have this property; no bounded summary of counts
  that keeps the values is known to be independent of their order.

### Memory
- At most `capacity` values, each with 24 bytes and its place in the value
  table. Growth is reserved before it is allocated, also in merges.
- The lists returned are far larger than a number, so they are reserved before
  they are built.

### Reporting
- `QueryStats::top_k_estimated`, in the HTTP stats and `EXPLAIN ANALYZE`: the
  results with a floor above 0. `EXPLAIN` states the algorithm and its bound.

## Alternatives rejected
- **Count-Min or Count-Sketch with a list of candidates:** the counts would be
  independent of the order, but the candidates would not be, so the result
  still is not. The error is probabilistic and needs more memory for the same
  bound.
- **Space-Saving with one eviction per value:** the same bound, but a heap or a
  linked list to find the smallest counter for every new value.
- **Reporting guaranteed counts (`count - error`):** `count` with `error` says
  both.
- **`topK(k)(x)` or other spellings:** one name; see ADR-0056.

## Consequences
- **With one worker,** a query with `approx_top_k` holds two states per group
  while it merges a segment. A float `sum` in the same query may differ from a
  sequential one in the last bits, as in any parallel scan.
- **Not done:** weights (`top k` by a sum of another column), and
  answers from the most common values in the segment sketches (ADR-0049): they
  are capped per segment and do not carry their values.
