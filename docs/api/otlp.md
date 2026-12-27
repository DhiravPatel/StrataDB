# OTLP logs ingestion

Endpoint: `POST /v1/logs` (standard OTLP/HTTP path), bearer token with the
`ingest` permission; the tenant comes from the token.

- **Encoding:** OTLP/HTTP **protobuf** (`application/x-protobuf`, the OTLP
  default) and **JSON** (`application/json`); other types → `415`. The protobuf
  decoder is hand-written (no codegen), skips unknown fields, bounds nesting, and
  is verified against `protoc --encode` output (`tests/fixtures/otlp/`).
  Responses and error bodies use the request's encoding.
- **Compression:** `Content-Encoding: gzip` supported (≤ 32 MiB decompressed,
  else `400`, not retryable). Applies to `/api/v1/ingest*` too.
- **Shared fields:** resource attributes and the scope's name, version and
  attributes are copied into every record. The copies count as ingest memory
  before they are made ([ingestion.md](ingestion.md#memory)): a request that
  needs more than the region has is refused with `413`, and one whose copies
  would take more than 1 GiB with `400`. Neither is retryable: send fewer records
  per request.
- **Response:** `{}` on full success; `{"partialSuccess": {"rejectedLogRecords":
  "<n>", "errorMessage": "<first error>"}}` when some records are invalid.
  Commit receipt in headers: `x-stratadb-commit-seq`, `x-stratadb-durability`,
  `x-stratadb-duplicate`, `x-stratadb-accepted`. Errors use
  `{"code": <gRPC code>, "message": ...}` with HTTP
  400/409/413/415/429/503/500. 429 and 503 are worth repeating, which exporters
  do by themselves, and carry `Retry-After`; the others are not. All causes:
  [ingestion.md](ingestion.md#refused-requests).
  Authentication errors (401, 403, and 429 after too many failed logins) use the
  JSON error object of
  [http.md](http.md#errors).
- **Idempotency:** `Idempotency-Key` header works as on `/api/v1/ingest`.

## Field mapping
See the table in `crates/stratadb-schema/src/otlp.rs` (normative). Summary:
resource attributes → `resource_attributes`; `service.name` → `service`;
`timeUnixNano` → `event_time` (fallback `observedTimeUnixNano`, then ingest time);
`severityNumber` → severity bucket (exact number kept in
`attributes['otel.severity_number']` when it is not a bucket base);
`severityText` → `severity_text`; `body`/attributes keep their types
(int64 strings → int, bytes base64 → bytes); hex `traceId`/`spanId` →
lowercase (empty/all-zero → missing; invalid → record rejected);
`eventName`, `flags`, `droppedAttributesCount`, scope name/version/attributes
→ `attributes['otel.*']`. Collisions with `otel.*` keys and duplicate
attribute keys reject the record (never silently overwritten).

## OpenTelemetry Collector example
```yaml
exporters:
  otlphttp/stratadb:
    logs_endpoint: https://stratadb.example:7070/v1/logs
    # encoding: proto (default) and json are both supported
    compression: gzip
    headers:
      Authorization: "Bearer ${env:STRATADB_TOKEN}"
service:
  pipelines:
    logs:
      receivers: [otlp]
      exporters: [otlphttp/stratadb]
```
Status: tested against protoc-generated binaries, the OTLP JSON example shape,
and the **official OpenTelemetry Go SDK OTLP/HTTP log exporter** (protobuf +
gzip + batch processor; `tools/otlp-interop`, test `otlp_interop`). The
Collector binary itself has not been run (same exporter library family; needs
Docker or an otelcol build). gRPC transport is not supported.
