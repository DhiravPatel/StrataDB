# Result cache: 2026-11-28 (ADR-0046)

**Command:** `cargo test --release -p stratadb-query --test result_cache result_cache_ab -- --ignored --nocapture`

**Conditions.**
- **Machine:** the development laptop (Apple Silicon), **on battery**, with
  a load average of 7–9.
- **Method:** one process, executed and cached runs interleaved over 11
  rounds. The first round (the warm-up insert) is dropped and the median is
  reported.

**Data.** 20 flushed segments of 25,000 rows each, 500k rows in all.

| query | executed | cache hit | ratio |
|---|---|---|---|
| `service, count(*), min(body) … GROUP BY service` | 16,426.5 µs | 25.5 µs | 645× |
| `body, service … ORDER BY body DESC LIMIT 100` | 25,877.3 µs | 34.2 µs | 756× |
| `count(*) … WHERE body LIKE '%9999%'` | 11,088.2 µs | 15.3 µs | 723× |

**Reading.** A hit costs 15–35 µs. That covers taking the snapshot,
building the key (the plan's text plus the snapshot identity), the lookup,
and copying the cached rows.

**Not measured:** HTTP-level hit latency. There, the request path
(authentication, admission, plan cache, JSON encoding) comes on top of the
hit.

**To do:** rerun on AC power with an idle machine.
