# Persistent formats

| Format | Version | Document | Code |
|--------|---------|----------|------|
| WAL segment | 3, or 2 with `wal_format_version = 2` (reads 1–3) | [wal-v3.md](wal-v3.md), [wal-v2.md](wal-v2.md), [wal-v1.md](wal-v1.md) | `crates/stratadb-wal/src/format.rs` |
| Event encoding (row; WAL types 1–2, segments) | 1 | [event-encoding-v1.md](event-encoding-v1.md) | `crates/stratadb-schema/src/codec.rs` |
| Columnar event batch (WAL types 3–4) | 1 | [event-batch-columnar-v1.md](event-batch-columnar-v1.md) | `crates/stratadb-schema/src/columnar.rs` |
| Segment | 3 (reads 1–3; provisional) | [segment-v1.md](segment-v1.md), [RFC-0001](../rfcs/0001-segment-v2-compression.md), [RFC-0002](../rfcs/0002-attribute-shredding.md) | `crates/stratadb-segment` |
| Manifest | 1 | [manifest-v1.md](manifest-v1.md) | `crates/stratadb-storage/src/manifest.rs` |
| Audit log | 2 once rotated, else 1 (reads 1–2) | [audit-log-v2.md](audit-log-v2.md) | `apps/stratadb-server/src/audit/` |

Encryption at rest: [encryption-v1.md](encryption-v1.md) (KEYRING, sealed container, encrypted WAL segments).

Durability semantics: [durability.md](durability.md). Data directory layout:

```text
<data_dir>/
  LOCK                      exclusive flock held by the running engine; after a clean shutdown a
                            short text that lets the next start skip fsyncs (durability.md)
  MANIFEST                  authoritative segment list + WAL boundary
  wal/wal-<base_seq:020>.log
  segments/<tenant>/seg-<id:020>.sseg
  quarantine/               unreferenced segments and discarded WAL tails (never auto-deleted)
  audit/                    audit.log, finished audit files, torn ends (server and token commands)
  spill/spill-<16 hex>.tmp  temporary files of running queries (ADR-0066)
```
**`spill/` is not a persistent format.** Its files belong to one running query,
may look different in any release, and are deleted with the query, or when the
database is next opened. Never back them up or restore them.

Files are created `0600`, directories `0700`. Symlinks in data directories are ignored.
All integers are little-endian. All checksums are CRC-32C (Castagnoli).
