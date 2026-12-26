# Ingestion: JSON events

Two ways in, with the same mapping of JSON to events:
- **HTTP:** `POST /api/v1/ingest` (or `/ingest/batch`) with NDJSON, one JSON
  object per line, or `application/json`, one object or an array of them
  ([http.md](http.md)).
- **`strata ingest`:** an NDJSON file (or `-` for stdin) into a data directory
  that no server is using. It also reads Parquet (ADR-0025).

OTLP logs have a mapping of their own: [otlp.md](otlp.md).

Mapping (see `crates/stratadb-schema/src/json.rs`):

| JSON field | Canonical field | Rules |
|------------|-----------------|-------|
| `event_time` \| `timestamp` | event_time | RFC 3339 string or integer **nanoseconds**; absent → ingest time; both aliases → error |
| `service` | service | string, 1–256 bytes |
| `severity` \| `level` | severity (+ severity_text) | text (case-insensitive; non-canonical spelling preserved) or OTLP number |
| `body` \| `message` | body | any JSON value |
| `trace_id` / `span_id` | trace_id / span_id | 32 / 16 hex chars; lower-cased |
| `event_id` | event_id | string, 1–256 bytes |
| `attributes` | attributes | object; types preserved (int/uint/float/bool/string/list/map/null) |
| `resource` \| `resource_attributes` | resource_attributes | object |
| `ingest_time`, `schema_version` | — | **rejected** (server-assigned) |
| `tenant_id` | attributes.tenant_id | never sets the tenant |
| any other key | attributes.<key> | conflict with `attributes.<key>` → error |

Default limits: event ≤ 1 MiB, ≤ 1024 attribute fields, depth ≤ 8, keys ≤ 256 B,
strings ≤ 256 KiB, event_time within [ingest − 365 d, ingest + 1 h].
Invalid records are reported individually with error kind and message, never
silently dropped, and do not keep the valid ones out:
- **HTTP:** by 0-based index in the response (the first 100; all are counted).
  The valid records of a request are committed as one atomic batch.
- **`strata ingest`:** by line number on stderr, with exit code 3. Valid lines
  are committed in batches of `--batch-size` (500).
