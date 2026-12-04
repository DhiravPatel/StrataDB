# Cardinality estimation: 2026-12-03 (ADR-0049)

**Commands:**
- `cargo test --release -p stratadb-query --test estimates estimates_ab -- --ignored --nocapture`
- `cargo test --release -p stratadb-segment --lib sketch::cost -- --ignored --nocapture`

**Conditions.**
- **Machine:** the development laptop (Apple Silicon), **on battery**, with
  a load average of 4–10.
- **Variance:** wall-time numbers vary a lot between runs, so all runs are
  reported.

**Data.**
- **Fixture:** 8 segments × 2500 rows with known distributions
  (`tests/estimates.rs`):
  - `service`: geometric, 50 / 25 / 12.5 … %;
  - `status`: 80 / 15 / 5 %;
  - `latency`: uniform 0–9999;
  - `region`: fully determined by `service`;
  - `user`: near-unique, plus `guest` at 20%;
  - severities.
- **Flush A/B:** the same generator, 8 flushes × 20,000 rows, each
  interleaved with and without sketches, 5 rounds, median.

## Estimate quality (q-error = max(est/actual, actual/est))
| filter | with distributions | without (defaults) |
|---|---|---|
| `service = 'svc-0'` (50%) | 1.000 | 99.9 |
| `service = 'svc-6'` (≈0.8%) | 1.000 | 1.76 |
| `attributes['status'] = 500` (5%) | 1.000 | 10.1 |
| `attributes['latency'] < 2500` | 1.000 | 1.33 |
| `attributes['user'] = 'u123'` (near-unique) | 2.000 | 100 |
| `service = 'svc-0' AND attributes['region'] = 'r0'` (correlated) | 1.372 | 1427 |
| `attributes['status'] = 500 OR severity = 'ERROR'` | 1.002 | 1.76 |

- **Coverage:** the test suite pins 22 filters and 8 GROUP BY shapes to
  stated bounds. Group q-errors are ≤ 1.2 for single keys and ≤ 2 for the
  correlated pair.
- **Without the share correction** (the source NDV over the table NDV,
  from merged sketches): the near-unique equality has a q-error of 9,
  because each segment's average counts the value once.

## Costs
- **Flush wall time,** with sketches vs without, six runs after the build
  optimizations:
  - runs: +4.0%, +6.7%, +15.1%, +15.7%, +21.4%, +31.7%;
  - **median about +15%**.
  - Before the optimizations (a sorted key list instead of a map, a
    smaller Misra–Gries table, multiply-shift sampling, no common-value
    counting for `ingest_time`): one run of +13.4%, in a different load
    state.
- **Build per row (microbenchmark, minimum of 15):**
  - the sketches cost about 1.5–1.9× the column statistics;
  - absolute values swung from 260 to 440 ns/row with machine load;
  - common-value counting is about 70 ns/row of it.
- **Size:** about 11 KB of decoded sketches per 20,000-row segment; the
  5000-row fixture encodes to 5.6 KB.
- **Estimation per query:**
  - 2–13 µs on the 8-segment fixture;
  - 100 segments: 49 µs warm, 0.95 ms cold (the first query decodes);
  - 1000 segments: 0.84 ms warm, 7.1 ms cold. That is about 0.5–0.8 µs per
    segment warm, mostly merging HyperLogLog registers for the table NDV.

## Found on the way (fixed)
- **The bug:** an aggregate over 1000 small segments failed with
  `MEMORY_LIMIT_EXCEEDED` (256 MiB), with or without this feature. Each
  parked per-segment partial held a 1 MiB reservation batch until the
  merge.
- **The fix:** parked partials now trim their reservation to their usage
  (`Accountant::trim`).
- **The test:** `tests/memory.rs::parked_partials_do_not_hold_a_batch_each`
  runs 300 segments under 64 MiB, and fails without the fix.

## Reading
- **Quality:** the distributions remove the catastrophic estimates
  (q-error 100–1400) on skewed and correlated predicates.
- **Cost:** they cost a median ≈ 15% of flush wall time on this machine.
  Flush runs on the maintenance thread, not on the ingest
  acknowledgement path, but ingest-heavy deployments that do not need
  estimates can turn them off: `[storage] column_sketches = false`.
- **Payoff:** today the estimates are reported and seed the filter's
  conjunct order. The payoff in query speed comes when a consumer acts on
  them (hash-table presizing, memory admission, joins).

**To do:** rerun on AC power with an idle machine.
