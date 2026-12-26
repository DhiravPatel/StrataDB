# ADR-0033: Columnar memtable with published row counts

- **Status:** Accepted
- **Spec references:** STRATA-ARCH-02-012/013/014, STRATA-ARCH-04-001/002,
  STRATA-SYS-07-002 (replay into columns); ADR-0028 (ScanSource), ADR-0030
  (ingest memory), ADR-0031 (columnar WAL)

## Context
The memtable was a `Mutex`-protected map from tenant to `Vec<MemRow>`, with
one `Arc<Event>` per row. Three consequences:
- **Snapshots** cloned every row handle of the tenant. That is O(memtable
  rows) per query, and it dominated cheap queries once tens of thousands of
  rows were unflushed.
- **Pruning:** memtable rows had no statistics, so every query scanned all
  of them.
- **Replay:** WAL replay rebuilt rows even from columnar records.

## Decision
### Layout and visibility
- **Chunks:** each tenant (the partition) has an append-only list of column
  chunks. A chunk's capacity starts at 64 rows and doubles up to 65,536;
  then new chunks of 65,536 rows follow.
- **Cells:**
  - fixed-width columns (sequence, index, times, severity, schema version)
    are atomics;
  - variable-width columns are write-once cells (`OnceLock`).

  Nothing is allocated per row besides the values' own heap data.
- **Writers:** appends of one tenant are serialized by that tenant's writer
  lock (sharded per tenant, ARCH-04-001 (b)). A batch's cells are written,
  then the zone maps are widened (atomic min/max), then the tenant's
  published row count is stored with `Release`.
- **Readers** load the count with `Acquire` and read only rows below it, so
  a batch is visible entirely or not at all. There is no lock per row or
  per chunk.
  - A reader takes the tenant map's and chunk list's reader locks once per
    query to copy the chunk pointers.
  - The count is per tenant rather than per chunk. One count makes a batch
    that spans two chunks atomic, and each chunk's visible length follows
    from its start row.
- **Freezing:** the engine swaps in a new empty memtable under the write
  gate, which is O(1). The frozen one is immutable (no writer can reach it)
  and is read by flush and by queries concurrently.

### Queries
- **Chunk windows:** `MemChunk` is a window of at most 4,096 rows of one
  chunk, a `ScanSource` like a tiny unsorted segment.
- **Pruning:** it uses the chunk's zone map, which covers every row written
  to the chunk, so pruning is sound even for rows not yet visible. It prunes
  by event-time range and severity set. Attribute keys are not tracked in
  memtable chunks.
- **Stats and EXPLAIN:** `QueryStats.memory_chunks_pruned` and `EXPLAIN`
  report it.

### Replay and flush
- **Replay:** `columnar::decode_columns` produces `EventColumns`, the shared
  column batch type (`stratadb_schema::column`), which is appended to chunks
  directly with no row intermediate. Row records (WAL v1/v2) are converted
  once.
- **Flush:** one tenant at a time. The segment writer and the index builders
  borrow the rows from the frozen chunks (`stratadb_segment::EventRef`);
  nothing is cloned.

### Memory accounting
Bytes per row are `Event::approx_size + 24`. The column-side formula
`EventColumns::row_approx_size` is property-tested equal to it, so ingest
memory reservations (ADR-0030) are released exactly on flush.

## Consequences
- **Measured** (report `2026-11-27-columnar-memtable`), on 200k unflushed
  rows:
  - time- and severity-filtered queries are 3.1–3.2× faster, scanning about
    a third of the memtable rows;
  - the other queries are 1.2–1.3× faster, from cheaper snapshots and direct
    column reads;
  - bulk ingest is about +4–9% CPU per event, with the same throughput;
  - segment queries and the power-loss simulation are unchanged.
- **Behaviour changes:**
  - `Snapshot::memory_rows()` is replaced by `memory_row_count()` and
    `memory_views()`.
  - `Memtable::insert_batch` now returns an error for an empty or
    mixed-tenant batch. The engine already rejects both before the WAL, and
    fails stop if it ever happened after the append.
- **Not yet:**
  - Bloom or key filters per chunk;
  - vectorized zone-map updates;
  - the per-series latest-value index (ARCH-02-015).
  - A small tenant still pays for a 64-row chunk.

## Update 2026-12-26: write-once parts instead of cells
The cells cost one atomic store per value on insert, and every query copied
the values out of them again. Visibility, freezing, chunk sizes and the bytes
charged per row are as above; what changes is how a chunk holds its rows.

- **Parts:** a chunk is an append-only list of parts (`OnceLock`). A batch is
  cut into pieces at chunk ends and at 4,096 rows.
  - From 256 rows on, a piece is a part of its own with one vector per
    column, moved from the batch. `service` and `severity_text` are also
    dictionary-encoded when they have at most 64 distinct values.
  - A smaller piece of at least 64 rows is a part of its own too, but keeps
    its rows as `Event`s. A column part is scanned as a source of its own,
    and a query pays a fixed cost per source: with much smaller ones a cheap
    filter is slower than with cells.
  - Pieces smaller still share blocks of row slots. A slot is written once
    (`OnceLock`) and holds the `Event`, its sequence number and its index in
    the batch. A small batch goes on where the last one ended, whichever
    batch opened the block. With a part per batch, single-row batches cost a
    query several pointers per row.
  - A larger piece ends the open block, and the slots left over stay empty.
    So blocks start at 4 slots and double up to 64 while small batches
    follow each other. That also bounds the number of parts: a chunk has
    room for one per 10 rows or so, not one per row. It allocates that list and
    the parts it gets, so a small tenant no longer pays for 64 rows of cells.
- **Zones:** a part has the same statistics as a chunk. They are exact for a
  part whose rows are all visible, so a window's time range is not read row
  by row.
- **Writers** check and convert all pieces of a batch, which is where an
  insert can fail, before they store the first row. Then they widen the zone
  maps, store the rows and publish the row count with `Release`, as before.
- **Windows:** a part with column vectors is a window of its own; the blocks
  between two such parts are scanned together, up to 4,096 rows. Rows
  below the published count that are not there would be a window whose read
  fails, never rows left out. A window remembers its first part, which is
  found by a binary search, as a query goes over the parts several times.
- **Fixed costs per source:** the encoded severity names used as group keys
  are built once per process, not per source. A bounded `ORDER BY` finds its
  k-th key after min(k, 4,096) rows of memtable windows, not after each
  window.
- **Reads:**
  - A window that is a whole part shares its vectors with the query (`Arc`).
    The snapshot keeps the memtable alive for as long as the query runs.
  - Any other window copies the requested columns. Of an attribute map
    referenced only by key it copies those keys' values, not the map.
  - What is copied (also the ids, which are never shared) is copied only for
    the rows a query in stages still needs (`ReadHint::rows`).
- **Read estimate:** `estimated_read_bytes` is what a read copies. Shared
  columns count as zero: they are already charged to the ingest memory.
- **Pruning:** a window that is a whole part is also pruned by the part's own
  time range and severity set.
- **Encoding:** `encode_batch_sized` returns the sum of `Event::approx_size`
  with the WAL payload, so a commit no longer walks the batch again for its
  memory charge. The encoded bytes are the same (property-tested against the
  previous encoder).
- **Cost** (instructions per row over 24,000 unflushed rows, cells against
  parts; counted on the development laptop, medians of a few runs. No report or
  raw data is committed, and no latency was measured): with single-row batches a severity count takes 46 instead of 73,
  `count(*)` 5 instead of 36, a time range count 34 instead of 44 and an
  insert 60,700 instead of 68,000. No measured query is slower than with
  cells at 1, 2, 10, 40, 64, 256 or 1,000 rows a batch. With a part per
  batch whatever its size, that severity count took 205. In return, cheap
  queries take up to 10 instructions per row more at 40 rows a batch and up
  to 3 more from 64 on, and an insert at 40 rows a batch about 10% more.
