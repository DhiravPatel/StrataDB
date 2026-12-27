# ADR-0073: Memory of ingest requests, and fair shares of idempotency keys

- **Status:** Accepted
- **Extends:** ADR-0030 (who reserves ingest memory, and when) and ADR-0019
  (which keys are kept when there are too many).
- **Spec references:** §7.3, §7.4, VIII.5.2 (STRATA-SYS-05-005), Appendix E
- **Format:** none. The bytes written for a request are the same.

## Context
- **Uncounted memory.** A batch was reserved in the ingest region when it was
  written, that is after its events existed. Until then nothing bounded them but
  the size of the body, which says little: an event of three bytes (`{}` and a
  line break) is a structure of a few hundred, a JSON list holds a value of
  tens of bytes for every two it was sent, and an OTLP resource is copied into
  each of its records (refused only above 1 GiB). Gzip multiplies all of it. A few
  requests of some kilobytes could take more memory than the process was given.
- **Keys of others.** All tenants shared `idempotency_max_keys`, oldest first
  out. One tenant with many small batches pushed out the keys of the others,
  whose retries were then stored twice.
- **Refusals.** A request too large for ingest memory was answered 429 with
  `"retryable": false`. OpenTelemetry exporters see only the status and sent it
  again until they gave up. A slow OTLP body got 408, which they do not repeat.

## Decision
### Reserve before allocating
- **Who counts:** the mappings of `stratadb-schema` count what they allocate
  (parsed document, attribute maps, copies, the list of events) and ask a
  `MemoryBudget` before they go beyond what it granted. They know nothing of
  regions. Without a budget nothing changes. Sizes are estimates of the heap, as
  everywhere (ADR-0030).
- **Who grants:** `Engine::ingest_budget` returns an `IngestBudget`: one
  reservation in the ingest region for body, decompressed body and mapping,
  taken 256 KiB ahead so that the shared counters are touched rarely.
- **The commit takes it over:** `write_batch_reserved` turns the reservation into
  that of the memtable and reserves only what is missing. Counting both would
  need twice the memory for every request, and requests holding the first half
  would wait for each other's second.
- **A full region:** a request that by itself needs more than the region is
  refused for good. Otherwise it gives everything back, waits like a write that
  stalls (a flush is asked for if it would help) and reads its body again when
  there is room. It does not wait for memory while it holds some, so requests
  cannot block each other. After `write_stall_timeout` it is refused for now.
  (The commit could wait for the missing part of its batch while it holds the
  rest, but the mapping holds at least what the memtable charges; a test checks
  that.)

### A cap per tenant instead of one queue
- The index knows a `level`: the largest number of keys per tenant with which the
  total fits. Tenants above it lose their own oldest keys; the others lose
  nothing. With `n` tenants each keeps at least `max_keys / n`, and what some do
  not use the others may. With more tenants than keys, the tenants that
  committed last keep one each.
- Lowering the level visits all tenants. It aims at 1/64 below the maximum, so
  that this happens once per many commits.
- **Restart:** WAL and segment footers have every key of the window, also those
  the index lost, but not which were lost. Recovery computes the level from all of
  them. A lower level than before the restart would forget a key that was
  remembered, so the running index counts for each tenant also the keys it lost
  that are still within the window (in steps of an eighth of it, a few numbers
  per tenant) and sets its level from those, as recovery does. The recovered
  index then knows at least what the one before knew (argument at `DedupIndex`;
  property test over random histories with restarts). Only a clock that is set
  back can make it know less, and never less than the shares. The exception are
  the keys of segments that retention dropped whole (ADR-0071), which are no
  longer on disk; fewer keys on disk never lower the level, so no other key
  suffers from that.
- **The level rises again** as keys expire: a sweep, at least every five minutes
  while keys are used, forgets the expired keys of all tenants. So a burst of one
  tenant narrows the others for little more than a window and an eighth, also
  those that go on losing keys all the time.
- **Which key is the oldest** goes by commit number, not by the clock, so that a
  clock that is set back does not make a tenant lose the key it just committed.
  While it reads the keys it drops those that cannot be in the index, so that
  startup holds about twice `max_keys` of them, however many are on disk.
- **Merges** carry at most `max_keys` keys of a tenant, the newest.
- `[storage] idempotency_window_s` and `idempotency_max_keys` set the bounds.
  `strata` does not know them; it opens a directory with the largest values
  allowed, so that a merge it does drops no key the server still wants.

### The status says whether to repeat
On the ingest endpoints 408, 429 and 503 mean that the same request can succeed
later, and only they do. The table in docs/api/ingestion.md lists every cause; a
test sends the requests and compares.
- Too large for ingest memory: 413 instead of 429.
- OTLP body too slow: 503 instead of 408.
- Rate quota: `Retry-After` is the time until the batch fits, not 1 s.

### Parquet import without `serde_json::Value`
Rows are mapped through `stratadb_schema::record::Record`, which borrows from the
column batch and shares the code of the HTTP mapping. The old mapping is kept as
the reference of a differential test. The digest that `--import-id` needs is
written from the same record, byte for byte as before; without an id it is no
longer computed.

## Consequences
- Measured with debug builds, a budget of 256 MiB (ingest region 25.6 MiB) and one
  request, peak resident memory of the server before → after (all three refused):
  OTLP of 204 KB, a 200 KB resource attribute over 1000 empty records:
  235 → 42 MiB. NDJSON of 4 Mi empty events, 12 KB of gzip: 1020 → 34 MiB. A JSON
  array of 4 Mi zeros, 8 KB of gzip: 117 → 34 MiB.
- Instructions per record (20 000 generated events, release build, median of 5):
  Parquet rows 64 600 → 30 700, with `--import-id` 64 400 → 57 400, of which
  19 800 are reading the file. NDJSON, JSON and OTLP mappings with a reservation
  are within 2% of the ones before.
- The index takes about 200 to 400 bytes per key of 36 characters, depending on
  how full its tables are (computed from its structures, not measured).
- An OTLP or JSON request that used to pass may now wait or be refused when the
  region is small: its events count from the start, not from the commit.
- **Not covered:** a request body (at most `max_body_bytes`) is received before
  anything is reserved for it, though only once its token is known to be good
  (ADR-0068). `max_connections` bounds them. Reserving what `Content-Length`
  announces would let a client with a token hold the region without sending
  anything, for as long as a body may take (120 s).
  The index of keys is not in the memory tree; its bound is `max_keys`.

## Alternatives rejected
- **Share the resource fields between records** (`Arc`): it saves the copies until
  the memtable, but `Event` is used with owned maps in storage, query and
  segments, and the memtable needs its own copy of the columns anyway. The
  reservation is needed in either case. Worth another look with a columnar
  mapping of OTLP.
- **Estimate from the body size:** no factor is both safe and usable: the ratio
  goes from below 1 to several hundred.
- **A fixed quota of keys per tenant:** unused shares would be lost, and the
  number of tenants is not known in advance.
- **Store evictions:** recovery could then repeat them exactly, but that changes
  the format and writes for every lost key.
