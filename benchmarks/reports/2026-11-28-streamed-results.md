# Streamed query results: 2026-11-28 (ADR-0047)

**Command:** `cargo test --release -p stratadb-server --test stream stream_ab -- --ignored --nocapture`

**Conditions.**
- **Machine:** the development laptop (Apple Silicon), **on battery**, with
  a load average of 18–37 from external processes.
- **Server:** a real HTTP server on loopback, called by a raw TCP client
  that reads as fast as it can.
- **Method:** whole and streamed runs interleaved over 7 rounds. The first
  round of each is dropped and the median is reported.

**Query.** `SELECT body, service FROM logs` over 300,000 rows (one flushed
segment), returning about 16.7 MB of JSON.

| response | time to first byte | complete | bytes |
|---|---|---|---|
| whole (`stream` off) | 183.23 ms | 192.92 ms | 16,690,081 |
| streamed (`"stream": true`) | **34.86 ms (5.3× sooner)** | 184.76 ms | 16,690,663 |

**Reading.**
- **First byte:** the client gets the first rows after the first block
  instead of after the whole query plus encoding.
- **Total time:** about the same. Streaming moves work earlier and
  overlaps it with the transfer; it does not remove any.
- **Byte counts:** they differ by the chunked-encoding framing and the
  `rows_streamed` stat.

**Memory.** It is bounded by the 16-block queue (about 16 × 4096 rows of
JSON) plus the socket buffers, instead of the whole result held as rows
and then as JSON. This was not measured separately.

**Backpressure and cancellation.** These are covered by tests, not by
timing. `a_client_that_goes_away_cancels_the_query` fails when the
cancellation paths are removed.

**To do:** rerun on AC power with an idle machine.
