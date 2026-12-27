# StrataDB

A self-hostable, log-native analytical database for structured logs, written in Rust.

> **Status: pre-alpha (0.0.1), unreleased.** A single-node server: durable
> storage, a query engine, an authenticated HTTP API, a web UI and three client
> SDKs are implemented and tested. It has **not** had an external security
> review, production load testing, or a benchmark on dedicated hardware. There is
> no replication, so losing the machine means restoring the last backup. Do not
> use it for data you cannot afford to lose. See
> [docs/project/IMPLEMENTATION_STATUS.md](docs/project/IMPLEMENTATION_STATUS.md) and
> [docs/project/KNOWN_LIMITATIONS.md](docs/project/KNOWN_LIMITATIONS.md).

## What works today
- **Durable ingestion** through a checksummed WAL (`async` / `sync` / `group_commit`,
  the default) with explicit commit receipts and **bounded idempotent retries**
  (durable dedup keys).
- **Crash recovery**, tested by killing a real process at 16 points (WAL, flush,
  segment write, manifest, reclamation, compaction), with one and with several
  concurrent writers, and by simulated power loss (lost, torn and reordered
  unsynced writes).
- **Storage**: per-tenant columnar segments (format v3: LZ4 chunks, frequent
  attributes in their own columns, every byte checksummed), compaction with a write
  throttle, per-tenant retention with legal hold, verified full backups and
  restore, a free-space reserve, optional **encryption at rest** (AES-256-GCM).
- **StrataQL**: `SELECT [DISTINCT] … WHERE … GROUP BY … HAVING … ORDER BY … LIMIT`,
  aggregates including `count(DISTINCT x)`, `approx_count_distinct`,
  `approx_quantile` and `approx_top_k`, `time_bucket`, `LIKE/ILIKE`, `IN`,
  `BETWEEN`, `IS [NOT] NULL|MISSING`, stable pagination, `EXPLAIN [ANALYZE]`,
  and a `system.query_log` table. There are no joins, subqueries or arithmetic.
- **Query engine**: segments skipped by time, severity, key, column statistics,
  Bloom filters (ids) and trigram filters (`LIKE`); vectorized filters; parallel
  scans on a shared pool with workload classes; limits on time, memory and rows,
  cancellation; a plan cache, and opt-in column, partial-aggregate and result
  caches. Nothing spills to disk: a query over its memory limit fails.
- **Server**: HTTP API v1 and OTLP/HTTP logs (protobuf and JSON), TLS (rustls),
  API tokens with permissions, tenant isolation end to end, hash-chained audit log,
  per-tenant quotas, Prometheus metrics, TOML config, OpenAPI document.
- **StrataStudio**: a web UI for browsing, querying and monitoring, in the layout
  of pgAdmin 4 ([docs/studio/README.md](docs/studio/README.md)). Its browser
  tests run in Chromium only.
- **Tools**: export (NDJSON, CSV, Parquet) and import (NDJSON, Parquet),
  `strata doctor`, an SQL shell.
- **Clients**: Rust, Python and Go SDKs, conformance-tested against a real server.
  None is published to a package registry.
- **Quality gates**: about 850 tests including property tests and mutation fuzzing
  of all 14 fuzz targets, and a benchmark harness with committed reports.

## Quick start (local CLI)
```bash
cargo build --release -p stratadb-cli
B=target/release/strata
$B init --data-dir ./data
echo '{"service":"payment","severity":"ERROR","body":"timed out","attributes":{"http.status_code":504}}' > ev.ndjson
$B ingest --data-dir ./data --tenant acme --file ev.ndjson
$B query  --data-dir ./data --tenant acme \
  "SELECT service, count(*) AS n FROM logs WHERE severity = 'ERROR' GROUP BY service"
$B segments verify --data-dir ./data
```

## HTTP server
```bash
cargo build --release -p stratadb-server
S=target/release/strata-server
$S token create --data-dir ./data --tenant acme --permissions ingest,query   # prints token once
$S serve --data-dir ./data            # 127.0.0.1:7070
curl -H "Authorization: Bearer $TOKEN" --data-binary @ev.ndjson http://127.0.0.1:7070/api/v1/ingest/batch
curl -H "Authorization: Bearer $TOKEN" -d '{"query":"SELECT count(*) FROM logs"}' http://127.0.0.1:7070/api/v1/query
```
API reference: [docs/api/http.md](docs/api/http.md) · OTLP: [docs/api/otlp.md](docs/api/otlp.md) ·
configuration: [docs/operations/configuration.md](docs/operations/configuration.md) ·
deployment: [docs/operations/deployment.md](docs/operations/deployment.md) · SDKs: [sdk/README.md](sdk/README.md).

## Documentation
Full index: [docs/README.md](docs/README.md).

- Architecture: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) · decisions: [docs/adr/](docs/adr)
- Formats & durability: [docs/storage-format/](docs/storage-format)
- Query language: [docs/query-language/](docs/query-language)
- Development: [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) · roadmap: [docs/project/ROADMAP.md](docs/project/ROADMAP.md)
- Security: [docs/SECURITY.md](docs/SECURITY.md), [docs/security/THREAT_MODEL.md](docs/security/THREAT_MODEL.md)

## License
Not yet selected — see [docs/adr/0016-license.md](docs/adr/0016-license.md).
No license is granted until the project owner confirms one.
