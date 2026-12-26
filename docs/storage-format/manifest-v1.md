# Manifest format v1

```text
STRATADB-MANIFEST v1 crc32c=<8 lowercase hex> len=<decimal>\n
<len bytes of UTF-8 JSON>
```
JSON object (unknown fields rejected):
- `format_version` (1), `version` (monotonic), `next_segment_id`,
  `flushed_through_seq`;
- `segments[]` with `id, tenant, segment_format_version,
  min/max_schema_version, min/max_event_time, min/max_seq, row_count, file_bytes,
  footer_crc, created_ms, state ("committed"), lineage[]`;
- `obsolete_segments[]` with `id, tenant`: segments that compaction, retention
  or an upgrade replaced and whose files may still exist. They are never read by
  queries, and recovery deletes the files (ADR-0020);
- `retention`: an object from tenant to its policy `{"max_age_ms": n, "hold":
  bool}` (`hold` defaults to false).

The last two were added after v1 was first written. They default to empty, so
older manifests load; a binary from before them rejects a manifest that has
them, like any unknown field.

Invariants checked on load and before commit: unique segment ids; every id,
obsolete ones included, < `next_segment_id`; no obsolete id that is also in
`segments`; for every segment `min_seq ≤ max_seq ≤ flushed_through_seq`;
`max_age_ms` > 0.
On open, each segment's footer CRC, id, tenant, row count and seq bounds must
match its entry, otherwise the engine refuses to start.

Unreferenced segment files at open: id ≥ `next_segment_id` ⇒ deleted (output
of a crashed flush; rows are still in the WAL); id < `next_segment_id` ⇒ moved
to `quarantine/` (never deleted automatically).
A missing MANIFEST with existing WAL/segment files ⇒ refuse to start.

With encryption at rest the bytes above are the content of a sealed container
([encryption-v1.md](encryption-v1.md)).
