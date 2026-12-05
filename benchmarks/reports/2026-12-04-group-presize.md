# Group tables sized from the estimate: 2026-12-04 (ADR-0055)

**Commands:**
- **Queries:** `cargo test --release -p stratadb-query --test group_presize group_presize_timing -- --ignored --nocapture`
- **Table build alone:** `cargo test --release -p stratadb-query --lib presize_ceiling -- --ignored --nocapture`

**Conditions:**
- **Revision:** working tree on top of `0d09f8d` with ADR-0052–0055
  (uncommitted); rustc 1.95.0, release profile.
- **Machine:** the development laptop (Apple Silicon), on AC power.
  - **Load:** heavily loaded by other processes (Python and Node, 60–70%
    CPU each). The load average was 19–34 throughout, so wall times are
    unreliable.
  - **What is reported:** the query's CPU time (`stats.cpu`, summed over
    worker threads), as per-pair ratios. On and off ran back to back in
    each pair.
- **Data:** 20 segments × 20,000 rows; 100,000 users; 8 services; 5,000
  buckets.
- **Rounds:** 15 per query and setting; two runs.

## Table build alone (15 alternating rounds)
| distinct groups | reserved ns/group | grown ns/group | per-pair median [range] |
|---|---|---|---|
| 10,000 | 26.6 | 55.6 | 2.05× [1.46–3.23] |
| 100,000 | 44.9 | 86.8 | 1.77× [1.01–3.56] |
| 1,000,000 | 92.8 | 174.9 | 1.77× [0.72–3.80] |

## Queries: CPU time, per-pair ratio off / on (median [range])
| query | est / actual groups | 1 worker, run 1 | 1 worker, run 2 | 4 workers, run 1 | 4 workers, run 2 |
|---|---|---|---|---|---|
| `GROUP BY attributes['user']` (`count`, `avg`) | 98,039 / 98,154 | 1.02 [0.78–1.17] | 0.98 [0.77–1.18] | 1.05 [0.82–1.39] | 1.20 [0.96–1.42] |
| `GROUP BY attributes['user'], service` | 277,842 / 315,203 | 1.04 [0.94–1.20] | 1.10 [0.96–1.42] | 1.06 [0.87–1.19] | 1.05 [0.91–1.28] |
| `GROUP BY attributes['bucket'], service` | 14,103 / 39,997 | 0.93 [0.67–1.47] | 0.97 [0.66–1.43] | 1.08 [0.87–1.27] | 1.08 [0.78–1.44] |
| control: `GROUP BY service` (8 groups, never presized) | 8 / 8 | 1.00 [0.93–1.06] | 0.98 [0.88–1.16] | 0.99 [0.91–1.05] | 1.02 [0.95–1.28] |

## Memory and growth (deterministic; identical in both runs)
| query | workers | peak on | peak off | resizes on / off | groups presized |
|---|---|---|---|---|---|
| user | 1 | 21,097,792 | 21,097,792 | 0 / 16 | 98,040 |
| user, service | 1 | 57,472,048 | 57,472,048 | 0 / 18¹ | 277,842 |
| bucket, service | 1 | 6,865,872 | 6,865,872 | 2 / 15¹ | 14,104 |
| user | 4 | 101,355,680 | 101,355,680 | merge destination grows | 370,260 (partials) |
| user, service | 4 | 71,825,552 | 71,825,552 | merge destination grows | 395,580 (partials) |

¹ Derived rather than printed. The harness printed resizes for the
presized run only. A table grown from empty resizes once per doubling, up
to its final bucket count: 2¹⁷ for 98,154 groups gives 16, which matches
the printed off run of `user`; 2¹⁹ gives 18, and 2¹⁶ gives 15.

## Earlier designs, measured and rejected
These are from the same harness and the same load.
- **Arrays reserved to the hash index's capacity:**
  - at 1 worker the table was 16.0 MB against 18.0 MB grown, because a
    slightly high estimate left slack;
  - with a 6% low estimate the arrays doubled to 1.75× a power of two, and
    the 4-worker peak rose by up to 50%.
- **Merge destination presized before the scan:**
  - CPU 1.13–1.24× at 4 workers;
  - but the 4-worker peak rose by 16–56% (`user, service`: 112.2 MB
    against 71.8 MB), because the full-size destination sat beside every
    parked partial.

  Rejected: the CPU gain does not justify a higher peak.

## Reading
- **The mechanism works:** a presized table never rehashes, and builds
  about 1.8× faster per new group.
- **In whole queries:** the table build is a small part of the CPU, beside
  reading columns, key encoding and aggregate updates. The CPU ratios are
  0.93–1.20×, overlapping the control's 0.98–1.02×. A small gain at high
  cardinality is plausible (for example 1.04 and 1.10 for 315,000
  groups at 1 worker), but this machine cannot separate it from noise.
- **Memory:** identical to growing in every query measured, as the
  power-of-two invariant guarantees for estimates at or below the truth.

## Not measured
- An idle machine.
- Hardware counters.
- Estimates far above the truth. Their cost is bounded by design (⅛ of the
  query limit per table) but was not benchmarked.
