# Borrowed per-row evaluation: 2026-12-04 (ADR-0053)

**Commands:**
- **Evaluator, in process:** `cargo test --release -p stratadb-query --lib eval_ref_ab -- --ignored --nocapture`
- **Queries, two builds:** `attr_lookup` test binary, built before and
  after the change, `attr_lookup_timing --ignored --nocapture`, run
  alternately.

**Conditions.**
- **Revision:** working tree on top of `e92a75c` with ADR-0050–0052
  (uncommitted); rustc 1.95.0, release profile.
- **Machine:** the development laptop (Apple Silicon), **on battery**;
  load average 4.5–8.
- **Variance:** one earlier interleaved run (4 rounds) was too noisy to
  use. The same binary varied 2–3× between rounds as background load
  shifted. It is not used below.
- **Overlap:** the paired run below started just before the in-process
  benchmark was compiled (a release build) and ran while that compile
  ran, so every round carried that extra load.
  - **Ratios:** pairing keeps the comparison fair, since adjacent runs see
    the same load.
  - **Absolute times:** they are not comparable with other reports.
  - **Outliers:** the outlying ratios (0.75–0.91×) are single pairs where
    the load changed between the two runs.

## Evaluator (in process; 100,000 rows; 9 alternating rounds)
| predicate | borrowed ns/row [min–max] | owned ns/row [min–max] | speed-up |
|---|---|---|---|
| `attributes['user'] = 'u1'` | 32.0 [29.7–34.9] | 74.1 [68.0–86.6] | 2.31× |
| `attributes['lat'] > 700.0` | 32.0 [31.2–33.9] | 42.1 [41.0–45.9] | 1.31× |
| `service = 'svc-1'` | 32.0 [30.5–37.3] | 79.9 [75.9–83.7] | 2.50× |
| `attributes['user'] IN (5 strings)` | 60.1 [55.9–63.0] | 197.4 [190.6–215.4] | 3.28× |
| `body LIKE '%9 done'` | 164.4 [152.1–165.8] | 190.4 [180.7–203.4] | 1.16× |
| `attributes['user'] IS NULL` | 25.4 [24.9–27.5] | 43.9 [41.6–50.2] | 1.73× |

- **Same results:** both evaluators count the same matching rows; the
  test asserts it.
- **Reference build:** the owned reference already includes the `ByScope`
  lookup. So this table isolates borrowing; the attribute-key clone is in
  the query numbers below.

## Queries (20 segments × 20,000 rows; 6 paired rounds)
Each round runs the before build, then the after build. The table gives
the median of each build's per-run medians, and the median of the
per-pair ratios.

| query | workers | before | after | per-pair ratios | median |
|---|---|---|---|---|---|
| `SELECT attributes['user'], attributes['lat'], resource_attributes['host'] … LIMIT 50000` | 1 | 19.35 | 17.34 | 1.10–1.29 | 1.13× |
| `… ORDER BY attributes['lat'] DESC LIMIT 10` | 1 | 60.38 | 55.05 | 0.76, 1.09–1.19 | 1.10× |
| `time_bucket(…, attributes['at'])` GROUP BY | 1 | 52.12 | 46.55 | 0.83, 1.07–1.21 | 1.11× |
| `count(attributes['lat'] > 700)` | 1 | 45.07 | 38.00 | 0.96–1.19 | 1.13× |
| `WHERE attributes['code'] = 500 OR attributes['user'] LIKE 'u1%'` (vectorized) | 1 | 34.37 | 34.61 | 0.79–1.00 | 0.96× |
| row outputs | 4 | 18.75 | 16.14 | 0.91–1.25 | 1.11× |
| top-k | 4 | 30.20 | 26.31 | 0.85–1.34 | 1.12× |
| time_bucket group | 4 | 17.16 | 15.64 | 0.87–1.33 | 1.10× |
| computed argument | 4 | 15.31 | 12.81 | 0.89–1.38 | 1.19× |
| vectorized filter | 4 | 13.03 | 13.48 | 0.75–1.05 | 0.95× |

- **Checksums:** result checksums are identical across both builds and
  every round.

## Queries, second paired run (AC power, no concurrent compile, load ≈ 6)
6 paired rounds again, after the gate finished. Other processes on the
machine still kept the load near 6, and per-pair ratios spread more
(0.62–1.70).

| query | 1 worker: per-pair median | 4 workers: per-pair median |
|---|---|---|
| row outputs | 0.98× (0.88–1.21) | 1.10× (0.69–1.32) |
| top-k sort key | 1.03× (0.84–1.21) | 1.20× (0.88–1.30) |
| computed group key (`time_bucket`) | 1.12× (0.68–1.31) | 1.17× (0.88–1.70) |
| computed aggregate argument | 1.17× (0.97–1.44) | 1.38× (1.08–1.55) |
| vectorized filter | 0.99× (0.62–1.08) | 0.91× (0.88–1.36) |

Checksums are identical again.

## Reading
- **Evaluator level, the robust evidence:** in process, alternating, the
  ranges never overlap. Borrowing removes most of the per-row cost of
  comparisons on strings, and two thirds of `IN`. It removes less where
  the work is the match itself (`LIKE`) or the value is a number.
- **Whole queries:** the gains are modest and the machine is noisy.
  Across the two paired runs:
  - **consistently faster:** computed aggregate arguments (1.13–1.38×)
    and computed group keys (1.10–1.17×);
  - **within noise in one of the runs:** top-k sort keys and row outputs
    (0.98–1.20×).

  Their per-row time also includes reading columns, building output rows,
  sorting and hashing, which this change does not touch.
- **The vectorized filter query:** 0.95–0.96× in the first run, 0.91× and
  0.99× in the second, with wide spreads. It does not use the scalar
  evaluator. The code changed on its path (a per-chunk attribute lookup,
  a per-batch conversion of 2 map entries) costs microseconds. Not shown
  to be a regression or ruled out. To be rechecked on an idle machine.

## Not measured
- Hardware counters.
- An idle machine on AC power.
