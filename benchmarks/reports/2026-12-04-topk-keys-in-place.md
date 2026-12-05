# Top-k sort keys read in place: 2026-12-04 (ADR-0054)

**Command:**
- `attr_lookup` release test binary, built before and after the change:
  `attr_lookup_timing --ignored --nocapture`, run alternately.
- **The "before" build:** the same working tree with only the bound test
  restored to the old code, which collects a `Vec<Datum>` of keys and
  calls `cmp_position`.

**Conditions:**
- **Revision:** working tree on top of `0d09f8d` with ADR-0052–0053
  (uncommitted); rustc 1.95.0, release profile.
- **Machine:** the development laptop (Apple Silicon), on AC power.
  - Load average: 6.6 / 8.3 / 8.0 at the start and 5.6 / 7.5 / 7.7 at the
    end, from other processes.
  - Nothing else from this session ran during the measurement.
- **Data:** 20 segments × 20,000 rows. Each query ran 9 times per build
  per round, and the per-run median was kept.
- **Rounds:** 6 paired rounds, before then after.

## Results
The table gives the median of each build's per-round medians in ms, and
the per-pair ratios (before / after).

| query | workers | before | after | per-pair ratios | median |
|---|---|---|---|---|---|
| `… ORDER BY attributes['lat'] DESC LIMIT 10` | 1 | 78.47 | 48.49 | 1.21–2.47 | **1.63×** |
| `… ORDER BY attributes['user'] LIMIT 10` | 1 | 53.16 | 27.09 | 1.14–2.60 | **2.04×** |
| `… ORDER BY service DESC, attributes['lat'] LIMIT 10` | 1 | 121.87 | 60.39 | 1.46–2.45 | **1.97×** |
| `ORDER BY attributes['lat'] DESC LIMIT 10` | 4 | 36.14 | 21.19 | 1.32–1.83 | **1.76×** |
| `ORDER BY attributes['user'] LIMIT 10` | 4 | 26.41 | 12.59 | 1.66–2.31 | **2.13×** |
| `ORDER BY service DESC, attributes['lat'] LIMIT 10` | 4 | 56.23 | 31.31 | 1.69–2.30 | **1.80×** |

### Controls (code not changed by this ADR)
| query | 1 worker | 4 workers |
|---|---|---|
| row outputs `LIMIT 50000` | 0.85× (0.73–1.53) | 1.11× (0.81–1.31) |
| `time_bucket` group key | 1.14× (0.86–1.33) | 1.02× (0.88–1.18) |
| computed aggregate argument | 1.05× (0.88–1.38) | 1.05× (0.87–1.34) |
| vectorized filter | 1.09× (0.98–1.15) | 1.06× (0.91–1.25) |

- **Checksums:** identical across both builds, every query and every
  round.

## Reading
- **Top-k gain:** every top-k pair was faster, by at least 1.14×. The
  medians are 1.6–2.1×. String keys gain most, since each losing row used
  to copy its key into a `String`.
- **Controls:**
  - The controls run identical code in both builds. Their 0.85–1.14×
    medians, and pair spreads of 0.73–1.53, are this machine's noise in
    this run.
  - The top-k gains lie outside that band.
- **Vectorized filter:** it measured 1.09× / 1.06× here. Both builds
  include ADR-0053, so this says nothing about the 0.91–0.99× recorded in
  ADR-0053, which compared builds before and after ADR-0053.

## Not measured
- An idle machine.
- Hardware counters.
- Top-k with large `k`: fewer rows lose to the bound, so the gain should
  shrink toward the per-row cost of building kept rows.
