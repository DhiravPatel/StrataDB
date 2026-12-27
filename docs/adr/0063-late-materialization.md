# ADR-0063: Late materialization and string columns read in place

- **Status:** Accepted
- **Extends:** ADR-0028 (`ScanSource` gains `read_with`), ADR-0034 (typed
  strings) and ADR-0037 (`time_bucket` keys take part in dense grouping).
- **Spec references:** STRATA-SYS-04-019, STRATA-ARCH-03-009, Part IV §16;
  Appendix E (no optimization may change results).
- **Format:** none. Segments and WAL are unchanged.

## Context
A scan read and decoded every column a query names, for every row of a source,
and filtered afterwards. For a selective filter, or a small `LIMIT`, nearly all
of that work went into values nobody looks at. Each string was also decoded into
a `Value` of its own before it was compared.

## Decision
### Stages (`exec/late.rs`)
A source (a segment or a memtable window) is read in stages:
1. the columns of the filter, cheapest conjuncts first; each stage only looks at
   the rows the previous ones left;
2. for `ORDER BY … LIMIT k`, the first sort key, which rules out rows that
   cannot be among the first `k`;
3. everything else, for the rows that are left.

A source with no rows left is not read any further, and an unsorted `LIMIT`
stops at the rows it needs. `QueryOptions::enable_late_materialization` turns
this off (on by default); `QueryStats::rows_materialized` counts the rows read
in full. EXPLAIN names the stages, and EXPLAIN ANALYZE adds the count, which is
also in the response `stats` and in `system.query_log`.

### The contract of a read hint (`ScanSource::read_with`)
- `ReadHint::rows` is only a **permission to skip**. The batch keeps one entry
  per row; entries nobody asked for may read as missing. The default
  implementation ignores the hint.
- **Whatever is read is validated in full.** A chunk is checked over all its rows
  (tags, lengths, UTF-8, key order, keys stored twice), exactly as decoding
  would. Damage in a row nobody asked for still fails the query.
- Tenant ownership is checked on every read, as before.
- **The column cache holds whole columns only.** With it on, a miss decodes the
  whole column.
- Memory is reserved before every stage, including the row numbers and sort keys
  a stage keeps.

### Strings in place (`TextColumn`)
A decoded chunk of strings stays one buffer with spans. Filters, group keys,
aggregates and sort keys read it there, and `LIKE '%literal%'` searches many rows
at once. `QueryOptions::enable_text_columns` turns this off. A column that also
holds other types is decoded into values, as before.

*Update 2026-12-27:* when every row of a chunk is wanted and the whole chunk is
valid UTF-8, runs of missing and short strings are stepped over by their first
bytes (`ChunkSteps::short_strings`). A string that would end inside a character
goes to the full decoder, which reports it.

### Grouping by `time_bucket`
Buckets get codes per batch, so dense grouping applies (ADR-0037). Beyond 64
distinct buckets this goes on only while at least 4 rows share a bucket on
average; otherwise the bucket is evaluated per row.

### Whole attribute maps
A map is moved into the result instead of cloned only when at least half of the
maps read are kept: taking a few out of a large batch was slower than copying
them.

## Equivalence
- `query/tests/late.rs`: a matrix of query shapes and filters, and random queries,
  with staging on and off, over segments and the memtable, with pages, streams, the column cache, budgets and damaged
  files; `any_sort_key_and_limit_give_the_same_rows` covers sort columns of mixed
  types, every `LIMIT` and three page sizes.
- `storage/tests/scan_source.rs`: hinted reads equal plain reads in the rows
  asked for.
- `segment/src/select/tests.rs`: the skipping readers against the full decoders,
  on damaged bytes too.
- `query/tests/aggregation.rs`: coded buckets against per-row evaluation.

No benchmark report exists yet, so no speed-up is claimed here
(docs/project/TASKS.md).

## Consequences
- A query does not notice damage in a column it turns out not to need. Damage in
  any chunk it does read still fails it. `strata doctor --deep` checks all.
- `bytes_read` is usually lower. It is higher when a query filters on an
  attribute key and also returns the whole map: that chunk is read twice.
- A query close to its memory limit can be refused where it was accepted, or the
  other way round, because it reserves in a different order.
- Two mistakes in one query (say, a sum over strings and the row limit) can be
  reported as the other one.

## Alternatives rejected
- **Reading all columns together when more than half of the rows are expected to
  pass** (STRATA-SYS-04-019): the estimate is not used for this. Staging that
  narrows nothing costs little.
- **Trusting the hint for validation** (checking only the rows asked for): damage
  would go unnoticed, against Appendix E.
- **Caching partial columns:** a later query would take missing entries for
  missing values.
