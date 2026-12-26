# ADR-0048: Per-segment column statistics for pruning and top-k skipping

- **Status:** Accepted
- **Spec references:**
  - STRATA-ARCH-08-007 (pruning uses the min/max of every column, stored in
    partition metadata);
  - STRATA-SYS-14-003 (scans skip granules whose zone maps cannot beat the
    top-k bound);
  - groundwork for STRATA-SYS-12-003 (statistics for estimation).
- **Format:** segment footer extension tag 4, optional; see
  `docs/storage-format/segment-v1.md`. The fixture is
  `tests/fixtures/column-stats-v1/stats.bin`.

## Context
- **What footers held:** segment footers kept `event_time` bounds,
  severity counts and attribute key sets. Bloom and trigram filters answer
  equality and `LIKE` on some fields.
- **What could not be pruned:** a range predicate (`latency >= 450`), an
  equality on `service`, and every comparison on a numeric or timestamp
  attribute. All of them read every segment.
- **What the top-k bound could not do:** it skipped rows but never whole
  segments, except for `ORDER BY event_time` (ADR-0040).

## Decision
### What is recorded (`stratadb_segment::stats`)
- **Fields:** one `FieldStats` per field, covering service, severity text,
  trace/span/event id, body, ingest time, and up to 256 attribute and 256
  resource keys (the most frequent, ties by name).
- **Contents of each:**
  - **counts:** rows with a value, and how many of them are null;
  - **types present:** bool (`false`/`true`), number, NaN, timestamp,
    string, bytes, list, map;
  - **numbers:** min/max of the values rounded to `f64`;
  - **timestamps:** exact min/max;
  - **strings and bytes:** the min/max cut to 64 bytes, and whether the
    max fits whole.
- **Determinism:** the same rows produce the same bytes. The statistics are
  built with the Bloom and trigram filters, at flush, compaction and index
  rebuild.

### Why the bounds are sound
A predicate is judged impossible only when no row can satisfy it under the
engine's comparisons.
- **Numbers:** predicates compare integers with floats through `as f64`
  (exact between integers). `v == lit` and `v < lit` imply the same relation
  on rounded values with `<=`, so bounds and tests stay in that space. A
  strict test at equality would be unsound: `2^53` and `2^53 + 1` round to
  the same `f64`.
- **Strings and bytes:** truncating to a fixed byte length is monotone in
  byte order. Strict comparisons also use equality of prefixes when the
  literal fits the prefix whole: a min whose prefix is the literal is at
  least the literal.
- **Other types:** a value of another type never satisfies a comparison
  with a literal of this one, so a type that is absent prunes. Lists, maps
  and null literals never prune.

### Top-k best keys
- `StatsSet::best_key(field, descending)` returns a value no row sorts
  before under the exact ORDER BY order (`eval::sort_cmp`).
- **Safe side:** the bounds are widened toward the safe side. The numeric
  min is moved one ulp down (rounding may have raised an integer by half an
  ulp), and string mins are cut at a character boundary. A truncated
  maximum, or lists and maps, report the bound as unknown.
- **Missing values:** they sort last ascending and first descending, so a
  column with missing values has the "missing" best key descending.

### Use
- **Pruning:**
  - The planner records every `column OP literal` (`=`, `<`, `<=`, `>`,
    `>=`) and `IN` list on a statistics field (`Pruning::add_compare` /
    `add_in`).
  - `SegmentHandle::prune` rejects segments the statistics rule out, as
    `Pruned::Stats`, counted in `segments_pruned_stats` and shown as
    `stats(field)` in `indexes_used`.
- **Top-k skipping:**
  - For `ORDER BY column ... LIMIT k`, `Ctx::bound_excludes` asks the
    source for its best first key (`ScanSource::best_key`; `event_time`
    comes from the footer). It skips the source when that key sorts
    strictly after the shared bound's first key (`sources_skipped_by_bound`).
  - This is sound: every row of the source then sorts after the bound,
    whatever the later keys and row ids.
  - It applies to sequential and parallel scans. Parallel workers share the
    bound, so later segments are skipped.
- **Switches:** `EngineOptions::column_stats` (default on) controls
  writing. `enable_pruning` and `enable_topk_bound` control use.

### Compatibility
- **Older segments:** the tag is optional, so older readers ignore it and
  segment format versions are unchanged (as with tag 3). A segment without
  the extension is never pruned by statistics.
- **Index check and rebuild:**
  - `strata indexes verify` reports segments without statistics as *stale*,
    and `strata indexes rebuild` adds them.
  - The check also reports statistics that rule out a stored value as a
    false negative.
- **Undecodable statistics** are ignored with a warning, as are statistics
  whose row count disagrees with the footer.

## Consequences
- **Size:** statistics take about 100 bytes per field plus up to 2 × 64
  bytes of string bounds, decoded lazily and charged to the cache region.
- **Queries that benefit:** range and equality queries on clustered columns
  (per-service ingest, time-like attributes) read only the matching
  segments. Ordered `LIMIT` queries on any column read the few segments
  that can contribute.
- **Not done:** NDV sketches, histograms and most-common values for
  estimation (12-003); per-granule statistics inside a segment (segments
  are the granule); statistics for memtable chunks beyond `event_time`.
