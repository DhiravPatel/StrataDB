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

## Refused requests
A request is committed as a whole or not at all, so one that is refused left
nothing behind. (Two answers leave it open: `503 indeterminate`, and none at
all. Then only an `Idempotency-Key` tells.) The status alone says whether to
send the same request again: **408, 429 and 503 yes, anything else no.** What
says yes also has a `Retry-After` header and, in the JSON error object,
`"retryable": true`; what says no has neither. The Python, Go and Rust SDKs go
by `retryable`; OpenTelemetry exporters go by the status (429, 502, 503 and 504)
and wait as long as `Retry-After` says.

| Cause | `/api/v1/ingest` | `/v1/logs` | Same request again | What to do |
|-------|------------------|------------|--------------------|------------|
| no valid token | 401 | 401 | no | |
| token without the `ingest` permission | 403 | 403 | no | |
| too many failed logins | 429 | 429 | yes | |
| body over `max_body_bytes` (8 MiB) | 413 | 413 | no | send smaller requests |
| body not received in time (120 s) | 408 | 503 | yes | exporters do not repeat a 408 |
| body that cannot be decoded: `Content-Encoding` other than gzip, broken gzip, more than `max_decompressed_bytes` (32 MiB), not UTF-8 | 400 | 400 | no | |
| `Content-Type` other than JSON or protobuf | read as NDJSON | 415 | no | |
| not JSON, or not protobuf | 400 | 400 | no | a line that is not JSON is only a rejected record |
| shared OTLP fields copied to more than 1 GiB | — | 400 | no | fewer records per request |
| no valid record | 422 | 200, `partialSuccess` | no | the errors are in the response |
| no record at all | 400 | 200 | no | |
| more events than the burst of the tenant's rate | 400 | 400 | no | split the batch |
| invalid `Idempotency-Key` | 400 | 400 | no | |
| `Idempotency-Key` used before for another body | 409 | 409 | no | |
| `Idempotency-Key` of a request still being committed | 503 | 503 | yes | |
| more ingest memory than there is needed for this request alone | 413 | 413 | no | send smaller batches |
| ingest memory is full now, or too many memtables wait for their flush | 429 | 429 | yes | it was waited for, for 5 s |
| too many ingest requests at once (`max_concurrent_ingest`) | 429 | 429 | yes | |
| event rate quota of the tenant | 429 | 429 | yes | `Retry-After` is the time until the batch fits |
| storage quota of the tenant | 429 | 429 | yes | works once retention or a higher quota makes room |
| free disk space below the reserve | 429 | 429 | yes | works once there is space |
| write-ahead log failed: `indeterminate`, then `unavailable` until a restart | 503 | 503 | yes | the first one may be stored; repeat it with an `Idempotency-Key` |
| other storage error | 500 | 500 | no | |

`Retry-After` is 1 second unless the table says more; back off further with
every attempt.

## Memory
A request holds its body, the decompressed body and the events mapped from it.
Their memory is reserved in the ingest region
(`[memory] ingest_memory_ratio`, [configuration](../operations/configuration.md))
before it is used, and passes to the memtable with the commit (ADR-0073). It
depends on the records more than on the bytes sent: an empty event takes a few
hundred bytes, and the fields that OTLP records share are copied into each of
them. A request that by itself needs more than the region has gets `413`. When
the region is only full at the moment, the request holds nothing and waits for a
flush or for the end of other requests, then gets `429`.

## Retries without duplicates
`Idempotency-Key: <1–128 visible ASCII>` makes a retry safe: a repeated request
with the same body is answered with the receipt of the first one
(`"duplicate": true`) and stores nothing. What is guaranteed (ADR-0019,
ADR-0073):
- **Scope:** keys of different tenants have nothing to do with each other.
- **Time:** a key is remembered for `[storage] idempotency_window_s` (24 h) after
  its commit, through flushes, merges, crashes and restarts. Exception: when
  retention removes all rows of a segment, a restart forgets its keys.
- **Number:** the server remembers `[storage] idempotency_max_keys` (100 000) of
  all tenants together. When there are more, the tenants with the most keys lose
  their oldest ones, and only as many as needed: with `n` tenants, each keeps at
  least its newest `idempotency_max_keys / n` (less 1/64) for the whole time,
  whatever the others send. What a tenant used is free for the others again
  when its keys have expired, and a tenant alone may use all.
- **Beyond that,** a retry is stored again: at least once, not exactly once.
  `stratadb_idempotency_evictions_total` counts keys lost before their time. If
  it grows, raise the number or put more events in a batch.
