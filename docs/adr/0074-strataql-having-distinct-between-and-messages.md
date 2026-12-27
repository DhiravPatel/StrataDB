# ADR-0074: HAVING, DISTINCT, BETWEEN, grouping by alias, and error messages

- **Status:** Accepted
- **Date:** 2026-12-26
- **Spec references:** §2.3 (never expose unimplemented SQL), §13.2, §18.8 (parser
  limits); Appendix E (no optimization may change results)
- **Extends:** ADR-0029 (fingerprints), ADR-0042 (queries that are not paginated)
- **Format:** none. Segments and WAL are unchanged.

## Context
People who know SQL write `GROUP BY 1`, `HAVING count(*) > 100`,
`SELECT DISTINCT service` and `x BETWEEN a AND b`. StrataQL refused the last
three. It accepted the first and did something else: `1` was a constant, so all
rows came back as one group. Syntax errors gave a byte offset and often an
internal token name, and nothing about what would have been right.

## Decision
### One evaluator, one plan
Each form is turned into something the engine has already, as early as possible:

| Form | Becomes | Where |
|------|---------|-------|
| alias or position in `GROUP BY` | the expression of that select item | parser |
| `x [NOT] BETWEEN a AND b` | `x >= a AND x <= b` / `x < a OR x > b` | parser |
| `SELECT DISTINCT a, b` | `GROUP BY a, b` | planner |
| `HAVING` | a condition on finished groups, plus its aggregates among those of the plan | planner, `having.rs` |

So segment skipping, statistics, vectorized filters, metadata answers and the
partial cache need no knowledge of them. The partial cache is keyed by the
aggregates a plan computes, which include those of `HAVING`; the result cache by
the whole plan.

### HAVING
The planner replaces every group key, aggregate and alias in the condition by a
leaf that says where a group has the value (`Expr::Computed`). The rest runs
through the evaluator of `WHERE`, which is generic over where its leaves come from
(`Leaves`: a row of a batch, or a group). The condition is checked after the
results of all sources are merged and before the top-k selection, the sort and
the `LIMIT`. The query's deadline and cancellation are checked every 64 groups.

### Names
- **A column wins over an alias of the same name** in `GROUP BY`, `HAVING` and
  `ORDER BY`. `ORDER BY` worked like this already, and PostgreSQL has the rule for
  `GROUP BY`. The other choice would change the meaning of queries that run today,
  such as `SELECT count(*) AS severity FROM logs GROUP BY severity`. The error for the
  select item that is then not grouped says that the name is the column.
- An alias of two different expressions is refused in `GROUP BY` and `HAVING`.
  `ORDER BY` keeps taking the first.
- Only a bare integer is a position, as in `ORDER BY`. `(1)` stays a constant.
- `DISTINCT`, `HAVING` and `BETWEEN` are now keywords. An alias with such a name
  still works unquoted in `ORDER BY`, the only place where it worked before.

### Fingerprints
A fingerprint is a hash of the query with literals replaced by `?`. That stays, so
every query keeps its fingerprint, with one exception: a position in `GROUP BY`
is kept as a number. `GROUP BY 1` and `GROUP BY 2` are different queries, not one
query with different values. `GROUP BY 1` had no use before, so no history is
lost. Positions in `ORDER BY` still become `?`, because changing that would split
the history of queries in use.

### Limits
- The bounds of a `BETWEEN` count as one nesting level.
- The value before a `BETWEEN` is copied. If it could hold another `BETWEEN`, the
  tree would double at every level: 60 nested ones in 1 KiB would need 2⁶⁰
  nodes. It cannot hold one, so the size of a tree stays linear in the query.
- A select item is copied into `GROUP BY` at most once, however often it is named.
- `HAVING` and `DISTINCT` do not lower the memory a query needs: all groups are
  held first, within the same limits.

### Error messages
`syntax error at offset N (line L, column C): …`, with the wrong token as written,
what could stand there, and a suggestion for a near miss.
- **What could stand there** is not a list kept by hand. The parser notes each
  keyword and sign it looks for at a token, and the message is made from these.
- **A near miss** differs in at most a third of its letters (swapped neighbours
  count as one difference).
- **Nothing more than 40 characters** of the query appear in one piece. Messages go
  into logs and into `system.query_log`.
- The kind (`invalid_input`) and the text `at offset N` are as before: Studio reads
  the number to mark the place, and scripts may do so too.

## Alternatives rejected
- **`BETWEEN` as a node of its own:** every place that knows comparisons
  (pruning, statistics, compiled filters, cost) would need a second case, with the
  same results.
- **`DISTINCT` as an operator of its own:** a second hash table with its own memory
  accounting, parallel merge and tests.
- **An alias wins over a column:** see Names.
- **`HAVING` as a filter on output rows:** it could not use aggregates that are not
  selected, and would need all output rows built before the top-k selection.
- **Positions with an error structure in the JSON response:** the byte offset in the
  text is what clients read today. A field can be added when a client needs it.

## Consequences
- `GROUP BY 1` changes its meaning, from one group of all rows to grouping by the
  first select item.
- Scripts that compare whole error texts see other texts.
- Some errors point at the wrong token itself where they pointed at the next one
  (unknown functions, for example).
- `SELECT DISTINCT … LIMIT k` reads all matching rows; stopping after `k` groups is
  possible later without a change of the language.
- Errors found after parsing (types, columns outside `GROUP BY`) name the part but
  have no place, because the tree holds no positions.

## Evidence
- `query/tests/syntax.rs`: every new form against its long form, sequential,
  parallel, scalar, with the partial and the result cache, and streamed.
- `query/tests/deep_queries.rs`: the new forms at the nesting limit, on a small
  stack.
- `query/src/parser.rs`: a table of queries and complete messages; no message grows
  with the query.
- `query/src/fingerprint.rs`: pinned hashes of queries from before.
- `fuzz`: every message of the `query` target is short and its offset lies in the
  query.

No speed was measured, and none is claimed.

## Revisit conditions
- Users need `ORDER BY` or arithmetic over aggregates that are not selected: `Leaves`
  covers the evaluation, the planner does not yet.
- `SELECT DISTINCT … LIMIT` shows up as slow in `system.query_log`.
