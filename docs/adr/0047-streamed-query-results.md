# ADR-0047: Streamed query results with backpressure

- **Status:** Accepted
- **Spec references:** STRATA-SYS-06-002 (streaming with bounded buffers,
  backpressure, `max_result_queue_blocks` default 16)
- **Evidence:** `benchmarks/reports/2026-11-28-streamed-results.md`

## Context
- **Whole responses:** query results were held whole. The executor
  returned every row, and the server then encoded the response and sent
  it.
- **Costs:** a large export therefore paid its full execution time before
  the first byte, held rows plus JSON in memory, and kept running when
  the client had left.
- **What the spec asks for:** the first block sent as soon as it is ready,
  and execution paused when the output queue (16 blocks) and the socket
  are full.

## Decision
### Executor (`QueryOptions::stream`, `StreamSink`)
- **Unsorted row queries:** they hand blocks of exactly
  `STREAM_BLOCK_ROWS` (4096) rows to the sink at morsel boundaries, as the
  scan finds them. The output then holds only the rows not yet handed
  over; `stats.rows_streamed` counts the rest.
- **Limits:** the LIMIT and `max_result_rows` hold across blocks. Rows past
  the LIMIT are never kept, and exceeding the bound is an error before the
  block that would cross it.
- **Sink errors:** a sink error (the client went away) stops the query.
- **Sorted and aggregate queries** must see every row before the first
  one is known, so the executor does not stream them; the server streams
  their output in blocks.
- **Tested:** streamed blocks plus the rest equal the unstreamed result in
  order, for full scans, filters and limits.

### Server (`"stream": true`)
- **Queue:** the worker encodes each block (`json_out::write_row_objects`)
  on the blocking pool and queues it on a bounded channel of 16 blocks. A
  full queue blocks the worker (`blocking_send`), which pauses the scan.
- **Forwarding:** a forwarder task moves blocks into the response body
  (`json_out::StreamBody`, a channel of 2 chunks that hyper pulls only
  when the socket can take data). A full socket therefore backs up through
  both queues into the query.
- **Status codes are kept:** the handler waits for the first block *or*
  the end.
  - Results that never reach one block, and errors before any row, get
    the normal whole response with its status code (tested).
  - Only a result that is actually streaming gets a 200 before it
    finishes.
- **Body:** the envelope keys before `rows` (`columns`, `explain`,
  `fingerprint`, `next_cursor`, `paginated`, `query_id`), then the rows,
  then `partial` and `stats`. Keys are still sorted, except `partial` comes
  after `rows`.
- **Errors after rows were sent:** they end the body with `"partial":
  true`, the standard error object under `"error"`, and `"stats": null`.
  The lifecycle goes STREAMING → CANCELLING → CANCELLED (the spec table
  has no STREAMING → FAILED edge).
- **Client gone:** a failed send, or the body closing while waiting for a
  block (`tx.closed()`), sets the query's cancel flag and closes the block
  queue, so a blocked worker's send fails. Removing both mechanisms makes
  the disconnect test fail.
- **Bookkeeping:** a `QueryDone` value owns metrics, the query log record,
  the lifecycle and the `stats` object. Whole and streamed responses share
  it; a streamed response finishes it in the forwarder task.

### Opt-in
`"stream"` defaults to false, because a client must check `partial` to
detect a late failure. Pagination is unchanged (not streamed).

## Consequences
- **Large exports:** they start immediately, and memory per query is
  bounded by the queue rather than the result size.
- **Clients:** streamed responses use chunked encoding and carry the
  timing values only in `stats`, not in headers.
- **Not done:**
  - streaming for paginated queries;
  - streaming of the executor's merged sorted output;
  - per-tenant streaming defaults;
  - the native columnar protocol (06-001).
