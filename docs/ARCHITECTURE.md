# Architecture (as implemented)

```text
 browser ──► strata-studio ───┐
 SDKs, curl, OTLP exporters ──┤ HTTP API v1, OTLP/HTTP
                              ▼
 strata-server: TLS → token → tenant, quotas, admission;    strata (CLI): offline,
 audit log, metrics, system.query_log                       takes the data directory lock
        │ ingest            │ query                              │
        ▼                   ▼                                    ▼
 stratadb-storage (Engine)               stratadb-query
 write_batch:                            parse → plan (types, columns, pruning)
   validate tenant → memory, disk        → execute over a tenant Snapshot
   reserve, backpressure → encode        (segments + memtable chunks, read
   → WAL append + durability wait        through ScanSource), in parallel on
   (group commit) → columnar memtable    a shared scan pool
   → receipt
 flush:
   freeze (write gate) → one segment per tenant → verify
   → MANIFEST commit → swap → WAL reclaim
 background thread: flush, compaction, retention, async WAL sync
        │                   │                     │
   stratadb-wal       stratadb-segment      MANIFEST (JSON + CRC)
   wal/*.log          segments/<tenant>/*.sseg
```

All file data goes through one I/O engine (`stratadb_common::io`, ADR-0027).
With encryption at rest, WAL frames, segments and the manifest are sealed by
`stratadb-crypto` (ADR-0024).

## Crates
"Depends on" lists workspace crates, without dev-dependencies.

| Crate | Responsibility | Depends on |
|-------|----------------|------------|
| crates/stratadb-common | errors, CRC-32C, codec, I/O engine, durable fs, memory accounting, workload scheduling, cgroup limits, state machines, failpoints, time | — |
| crates/stratadb-crypto | envelope encryption, sealed containers, keyring | common |
| crates/stratadb-schema | event model, values, column types, validation, JSON and OTLP mapping, row and columnar batch codecs | common |
| crates/stratadb-wal | WAL v3 (reads v1–v3), group commit, recovery, reclamation | common, crypto |
| crates/stratadb-segment | segment v3 writer, reader, verify (reads v1–v3); Bloom and trigram filters, column statistics and distributions | common, crypto, schema |
| crates/stratadb-storage | engine, columnar memtable, manifest, flush, compaction, retention, backup, recovery, snapshots, `ScanSource`, column cache | common, crypto, schema, segment, wal |
| crates/stratadb-query | StrataQL parser, planner, executor, scan pool, partial and result caches | common, schema, storage |
| crates/stratadb-testkit | seeded synthetic datasets | common, schema |
| crates/stratadb-fuzz | fuzz targets as a library, run by the test suite and by `fuzz/` (cargo-fuzz) | the crates it fuzzes |
| apps/stratadb-server | `strata-server`: HTTP API, TLS, tokens, admission, audit log, metrics, query log | common, crypto, schema, storage, query |
| apps/stratadb-studio | `strata-studio`: web UI and its proxy; an HTTP client of the server (ADR-0041) | — |
| apps/stratadb-cli | `strata`: local administration, export and import, doctor | most crates, server (config and audit checks) |
| apps/stratadb-bench | `strata-bench`: benchmark harness | common, schema, storage, query, testkit |
| sdk/rust | `stratadb-client`; the Python and Go SDKs are in `sdk/` too | — |

The layers and the allowed edges are in
[architecture/layers.toml](architecture/layers.toml) and checked by
`scripts/check_layers.py` in `scripts/check.sh` and CI (ADR-0028). Storage has
no network code; the executor reads only through `ScanSource`, never file
formats; the tenant is checked in the storage service, not only in the API.

Key invariants and their enforcement are described in the ADRs (0002, 0003,
0007, 0009, 0017, 0028) and the format docs. The full system in spec §4 remains
the target. Its distributed parts (replication, sharding, failover, object
storage) do not exist yet.
