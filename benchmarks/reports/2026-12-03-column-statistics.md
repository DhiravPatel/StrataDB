# Column statistics: 2026-12-03 (ADR-0048)

**Command:** `cargo test --release -p stratadb-query --test column_stats column_stats_ab -- --ignored --nocapture`

**Conditions.**
- **Machine:** the development laptop (Apple Silicon), **on battery**, with
  a load average of 7–18.
- **Method:** two engines holding the same data, one written with column
  statistics and one without. Runs interleaved over 9 rounds; median
  reported, in wall time.

**Data.** 24 flushed segments of 20,000 rows each. Services and
`attributes['latency']` drift with ingest order, as they do in ingest-ordered
logs:
- segment `s` holds the service `svc-(s/3)`;
- segment `s` holds latencies `s*1000 .. s*1000+999`.

| query | no statistics | statistics | effect |
|---|---|---|---|
| `count(*), max(latency) WHERE service = 'svc-03'` | 5.50 ms | 4.26 ms (1.3×) | 21 of 24 segments pruned |
| `count(*) WHERE latency >= 21500` | 3.95 ms | 1.08 ms (**3.7×**) | 21 of 24 segments pruned |
| `body ORDER BY latency DESC LIMIT 10` | 54.05 ms | 6.20 ms (**8.7×**) | 1 segment read (best first), 23 never read |

**Reading.**
- **Pruning:** it removes most of the work for predicates on clustered
  columns. The equality on service gains less in wall time because the
  unpruned run scans its 24 segments in parallel, and the dictionary-coded
  service filter is cheap there. The CPU saving is larger than the wall
  time shows.
- **Ordered `LIMIT`:** generalizing the best-first ordered scan (ADR-0040)
  from `event_time` to any key with statistics lets the first segment read
  settle the top 10.
  - **First implementation:** the bound check alone skipped nothing. In
    storage order the weakest segments were scanned first, measured at
    1.2× (39.31 → 33.42 ms).
  - **After the change:** sources are visited best-first, measured at 8.7×.

**Correctness.**
- **Results:** identical with statistics, pruning and the ordered scan
  each on or off. This is covered by property tests over comparisons and
  over sort keys, directions and limits, with ties, at one and four
  workers.
- **Soundness:** checked against the engine's comparison rules, with
  property tests plus exhaustive boundary cases; seven deliberately broken
  versions were caught.

**To do:** rerun on AC power with an idle machine.
