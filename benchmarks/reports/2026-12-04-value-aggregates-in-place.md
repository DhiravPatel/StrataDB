# Value aggregates read in place: 2026-12-04 (ADR-0052)

**Command:** `cargo test --release -p stratadb-query --test arg_refs arg_refs_ab -- --ignored --nocapture`

**Conditions.**
- **Revision:** working tree on top of `e92a75c` with ADR-0050/0051
  (uncommitted); rustc 1.95.0, release profile.
- **Machine:** the development laptop (Apple Silicon), **on battery**;
  load average ≈ 7.8 (higher than the ADR-0051 run, which was on AC
  power). Absolute times are therefore higher; compare ratios within
  this run.
- **Method:** each query alternates in place (`enable_arg_refs = true`)
  and reference (`false`), swapping which goes first each round. 9
  rounds; median, min and max. Identical rows are asserted.

**Data:** as in the ADR-0051 report (20 segments × 20,000 rows), plus
`attributes['lat']`, a float with 10,000 distinct values.

## Results (ms)
Medians, with [min–max] in brackets.

### 1 worker
| query | in place | reference | speed-up |
|---|---|---|---|
| `sum(attributes['id']), avg(attributes['lat'])` | 28.4 [27.2–29.8] | 78.7 [75.4–84.5] | 2.77× |
| `min(attributes['lat']), max(attributes['lat'])` | 24.4 [23.3–27.2] | 73.9 [72.1–80.0] | 3.03× |
| `min(attributes['user']), max(attributes['user'])` | 44.1 [40.3–55.3] | 106.6 [102.5–141.2] | 2.41× |
| `min(service), max(service)` | 21.7 [19.6–26.4] | 72.2 [69.4–85.0] | 3.33× |
| `min(trace_id), max(trace_id)` | 35.1 [32.9–49.6] | 84.8 [79.0–122.9] | 2.41× |
| `max(body)` | 40.1 [36.8–49.2] | 66.3 [62.1–124.6] | 1.66× |
| `min(event_time), max(event_time)` (metadata) | 0.01 | 0.01 | 1.00× |
| `service, avg(attributes['lat']), max(attributes['user'])` | 49.5 [46.4–54.4] | 111.2 [105.1–125.2] | 2.25× |
| control: `attributes['user'], count(*)` GROUP BY | 77.1 [66.4–101.1] | 79.5 [64.2–160.1] | 1.03× |

### 4 workers
| query | in place | reference | speed-up |
|---|---|---|---|
| `sum(attributes['id']), avg(attributes['lat'])` | 11.5 [9.5–13.1] | 28.6 [24.5–31.9] | 2.49× |
| `min(attributes['lat']), max(attributes['lat'])` | 9.6 [8.3–12.7] | 31.2 [26.9–34.2] | 3.26× |
| `min(attributes['user']), max(attributes['user'])` | 18.9 [17.3–21.3] | 48.6 [42.9–52.7] | 2.57× |
| `min(service), max(service)` | 7.1 [6.8–8.4] | 27.5 [25.5–37.7] | 3.90× |
| `min(trace_id), max(trace_id)` | 13.5 [11.4–19.7] | 33.8 [31.3–38.8] | 2.51× |
| `max(body)` | 15.9 [13.5–20.6] | 27.7 [22.7–29.2] | 1.74× |
| `service, avg(attributes['lat']), max(attributes['user'])` | 17.7 [16.1–21.6] | 37.2 [35.8–40.6] | 2.10× |
| control | 54.8 [51.0–76.5] | 60.5 [48.0–69.4] | 1.11× |

The ADR-0051 queries in this run measured 1.69–3.93× (1 worker) and
1.81–4.59× (4 workers). That is consistent with their own report.

## Reading
- **Speed-up:** value aggregates over columns are 1.7–3.9× faster. The
  control's ranges overlap between variants (noise on a loaded machine).
- **Numeric attributes gain 2.5–3.3× with no string involved:** the
  reference path's cost was evaluating the attribute (a lookup key built
  per row), not copying the number.
- **String min/max:**
  - the reference path copied every row's string;
  - in place copies only when the minimum or maximum changes, a handful
    of times per segment.
- **`max(body)`** gains least: its values are read whole either way.

## Not measured
- Hardware counters.
- An idle machine on AC power.
