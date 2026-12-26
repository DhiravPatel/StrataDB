# Segment formats v1, v2, v3 (provisional — ADR-0001/0003, RFC-0001, RFC-0002)

> **v3** (current) = v2 + shredded attribute columns: keys present in ≥ 10 % of a
> segment's rows (≤ 64 per scope) are stored as separate `OptValue` chunks and
> removed from the map column; the footer lists them after the column directory
> (see RFC-0002). Readers return complete maps by merging. Readers accept v1–v3;
> writers write only v3, and `strata upgrade` rewrites older segments.

> **v2** (first written 2026-11-21) is identical to v1 except: header version = 2,
> and each column-directory entry is followed by `u8 compression` (0 none,
> 1 LZ4 block) and `uvarint raw_len`. The chunk CRC covers the *stored*
> bytes; decompression must yield exactly `raw_len` bytes (≤ 1 GiB). Chunks
> are stored uncompressed when LZ4 saves < 1/8.

```text
[0..16)   header: magic "STRSEG\r\n" | version u16 = 1, 2 or 3 | flags u16 = 0 | reserved u32 = 0
[16..F)   column chunks, contiguous, each CRC-32C'd (CRC stored in the footer)
[F..T)    footer (encoding below)
[T..T+16) trailer: footer_len u32 | footer_crc u32 | magic "STRSEG\r\n"
```

## Footer
```text
u64 segment_id | bytes tenant_id | uvarint row_count
ivarint min_event_time, max_event_time | uvarint min_seq, max_seq
uvarint min_schema_version, max_schema_version | ivarint created_ms
uvarint ncols, then per column:
  u16 column_id | u8 encoding | uvarint offset | uvarint len | u32 crc | uvarint missing
  [v2, v3: u8 compression | uvarint raw_len]
[v3 only: uvarint n, then per shredded key:
  u8 scope (0 attributes, 1 resource) | bytes key | uvarint offset | uvarint len | u32 crc |
  uvarint missing | u8 compression | uvarint raw_len]
keyset attribute_keys | keyset resource_keys     (u8 0 + uvarint n + n strings | u8 1 = overflow)
uvarint n + n × (u8 severity, uvarint count)
uvarint n + n × (u16 tag, u8 required, bytes data)   extensions
```
Readers reject unknown column ids, encodings, and **required** extensions;
optional extensions are ignored.

### Extension tag registry
| Tag | Required | Name | Contents |
|-----|----------|------|----------|
| 1 | no | idempotency keys | `uvarint n` × (`bytes key`, `32 B request SHA-256`, `uvarint commit_seq`, `uvarint accepted`, `ivarint committed_ms`) for batches whose rows are in this segment |
| 2 | no | Bloom filters | see `crates/stratadb-segment/src/bloom.rs` (version byte, per-field filters over string values, hash v1 = FNV-1a-64 + SplitMix64 double hashing, k = 7, ≈ 9.6 bits/value) |
| 3 | no | trigram filters | see `crates/stratadb-segment/src/ngram.rs`: `u8 version (=1) \| uvarint n` × (`u8 kind` 1 body / 2 attribute / 3 resource, `[bytes key]`, Bloom `u8 k \| uvarint nbits \| bytes bits`) over every 3-character window of string values, characters folded with `c.to_lowercase().next()`; same hash as tag 2. Added 2026-11-25; optional, so older readers ignore it and segment format versions are unchanged |
| 4 | no | column statistics | see `crates/stratadb-segment/src/stats.rs`: `u8 version (=1) \| uvarint rows \| uvarint n` × (`u8 kind` 1 service … 7 ingest_time, 8 attribute + `bytes key`, 9 resource + `bytes key`; `uvarint present \| uvarint nulls \| u8 flags \| u8 flags2`; then by flag: `u64 f64-bits min/max` (numbers rounded to f64), `ivarint min/max` (timestamps), `bytes min/max` (strings, then bytes; 64-byte prefixes)). Flags: 1 false, 2 true, 4 NaN, 8 list, 16 map, 32 numbers, 64 timestamps, 128 strings; flags2: 1 bytes, 2 string max whole, 4 bytes max whole. At most 256 attribute and 256 resource keys (most frequent). Golden fixture `tests/fixtures/column-stats-v1/stats.bin` (ADR-0048). Added 2026-11-28; optional, so older readers ignore it and segment format versions are unchanged |
| 5 | no | column distributions | see `crates/stratadb-segment/src/sketch.rs`: `u8 version (=1) \| uvarint rows \| u8 hll precision (=10) \| u8 has_event_time_hist [hist]` then `uvarint n` × (field id as tag 4; `uvarint values \| uvarint ndv \| u8 flags` (1 exact, 2 histogram); HyperLogLog `u8 enc` 0 sparse: `uvarint n` × `u16 (index << 6 \| rank)` ascending, 1 dense: 768 bytes of 6-bit registers, little-endian bit order; `uvarint nmcv` × (`u64 value hash`, `uvarint count`) count desc then hash asc, counts ≥ 2; `[hist]`). Hist: `u8 kind` (1 numbers as `u64 f64-bits`, 2 timestamps as `ivarint`) `\| uvarint count \| uvarint nbounds (2..=65)` ascending bounds. Value hash v1: splitmix64 over type-tagged 8-byte little-endian words, numbers as f64 (−0.0 → 0.0). At most 64 attribute and 64 resource keys (most frequent); body excluded. Estimates only, never pruning. Golden fixture `tests/fixtures/column-dist-v1/dist.bin` (ADR-0049). Added 2026-12-03; optional, so older readers ignore it and segment format versions are unchanged |

## Columns (id → encoding)
| id | column | encoding |
|----|--------|----------|
| 1 | event_time | 1 DeltaVarint |
| 2 | ingest_time | 1 DeltaVarint |
| 3 | seq | 1 DeltaVarint |
| 4 | idx | 1 DeltaVarint |
| 5 | severity | 2 RawU8 |
| 6 | service | 4 DictStr |
| 7 | severity_text | 4 DictStr |
| 8 | trace_id | 3 OptStr |
| 9 | span_id | 3 OptStr |
| 10 | event_id | 3 OptStr |
| 11 | body | 5 OptValue |
| 12 | attributes | 6 Map |
| 13 | resource_attributes | 6 Map |
| 14 | schema_version | 1 DeltaVarint |

DeltaVarint: per row `ivarint(v_i − v_{i−1})` (wrapping, v_{−1} = 0).
OptStr: per row `uvarint(len+1)` + bytes, or `0` = missing. DictStr: `uvarint n`,
n strings, then per row `uvarint code` (0 = missing, k = dict[k−1]).
OptValue: per row `u8` presence + value. Map: per row event-encoding map.

## Invariants
Single tenant per segment; rows strictly ordered by `(event_time, seq, idx)`;
footer statistics equal data. Written via tmp + fsync + rename + dir fsync
("prepared"); visible only once a durable manifest references it ("committed").

**What is checked against the rows:** `verify` (`strata segments verify`)
decodes every chunk, which checks its CRC and encoding. From the rows it
recomputes the row count, the time and sequence bounds and the row order. It
does not recompute the schema version bounds, the severity counts, the `missing`
counts or the key sets. `strata indexes verify` compares filters and column
statistics (tags 2–4) with the rows.
