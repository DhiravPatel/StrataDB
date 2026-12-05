# `approx_quantile`: cost, memory and accuracy: 2026-12-04 (ADR-0056)

**Command:**
`cargo test --release -p stratadb-query --test approx_quantile approx_quantile_ab -- --ignored --nocapture`

**Conditions:**
- **Revision:** working tree on top of `0d09f8d` with ADR-0052–0056
  (uncommitted); rustc 1.95.0, release profile.
- **Machine:** the development laptop (Apple Silicon), **on battery**;
  load average 6.0–7.0 from other processes.
- **Data:** 20 segments × 20,000 rows.
  - **`lat`:** a long-tailed latency, `10^(4u²)` ms for uniform `u`, so
    1 ms to 10 s with a median near 10 ms. It is stored as an integer on
    even rows, a float on odd rows, and an unsigned integer on every
    seventh.
  - **`g`:** 40 groups; **`small`:** 200 groups.
- **Rounds:** `avg(lat)`, one quantile, and two quantiles of the same
  column alternate, 9 rounds. Ratios are medians of the per-round ratios
  against `avg`.

## Cost against `avg` of the same column
| shape | workers | `avg` ms | p99 ms | p50 + p99 ms | p99 / avg | two / avg |
|---|---|---|---|---|---|---|
| global | 1 | 22.84 | 33.96 | 50.59 | 1.50× | 2.21× |
| 40 groups | 1 | 36.15 | 44.75 | 55.50 | 1.29× | 1.66× |
| 200 groups | 1 | 37.03 | 46.00 | 62.41 | 1.21× | 1.69× |
| global | 4 | 8.22 | 10.91 | 15.22 | 1.38× | 1.97× |
| 40 groups | 4 | 12.70 | 18.78 | 26.47 | 1.54× | 2.12× |
| 200 groups | 4 | 12.65 | 21.99 | 31.55 | 1.76× | 2.42× |

## Peak accounted memory (bytes)
| shape | workers | `avg` | p99 | p50 + p99 |
|---|---|---|---|---|
| global | 1 | 319 | 5,039 | 9,775 |
| 40 groups | 1 | 5,824 | 199,616 | 397,120 |
| 200 groups | 1 | 24,960 | 1,033,344 | 2,057,216 |
| 40 groups | 4 | 116,480 | 4,209,552 | 8,376,864 |
| 200 groups | 4 | 499,200 | 5,398,784 | 10,608,128 |

- **Per state:** about 5 KB for this distribution: about 460 bins of
  8 bytes, plus a header.
- **With 4 workers:** per-segment partials are held until the merge.
  Each holds an exact list of up to 256 values, or bins, per group, hence
  the higher peak.
- **Bounds:** a state never exceeds 2 KiB exact or 32 KiB of bins.

## Accuracy over all 400,000 values
| q | exact | approx | relative error |
|---|---|---|---|
| 0 | 1.000000 | 0.990000 | 0.01000 |
| 0.01 | 1.000000 | 0.990000 | 0.01000 |
| 0.1 | 1.000000 | 0.990000 | 0.01000 |
| 0.25 | 1.537570 | 1.537203 | 0.00024 |
| 0.5 | 10.000000 | 10.074697 | 0.00747 |
| 0.75 | 176.000000 | 175.936360 | 0.00036 |
| 0.9 | 1752.000000 | 1754.955909 | 0.00169 |
| 0.95 | 4078.000000 | 4065.235745 | 0.00313 |
| 0.99 | 8328.000000 | 8351.955780 | 0.00288 |
| 0.999 | 9814.137842 | 9801.163178 | 0.00132 |
| 1 | 9999.815795 | 9999.166474 | 0.00006 |

- **Worst relative error:** 0.01000 over the whole table, and 0.00992 over
  the p99 of each of the 200 groups (2,000 values each). The bound is
  α = 0.01, and the test asserts it.
- **The 0.01000 rows:** `1.0` is exactly γ⁰, the upper edge of bin 0, whose
  answer is `2/(γ + 1)` = 0.99. That is the bound, reached exactly at a bin
  edge, and is how DDSketch is defined. Small integers sitting on bin edges
  show it most.

## Reading
- **Cost:** a quantile costs 1.2–1.8× an `avg` of the same column. This
  is the per-row `ln` and the bin update, on top of reading the column.
  Each further quantile of the same column adds about as much again, since
  states are not shared (ADR-0056 follow-up).
- **Memory:** a few KB per group for realistic latency distributions,
  bounded at 32 KiB, and charged to the query.
- **Accuracy:** within the 1% value bound at every quantile measured,
  including the extreme tails.

## Not measured
- An idle machine on AC power.
- Hardware counters.
- Distributions that fold (spanning more than 5.6·10¹⁷ in one sign).
  They are covered by unit tests only.
