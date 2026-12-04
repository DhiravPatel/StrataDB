# Aggregate arguments read in place: 2026-12-04 (ADR-0051)

**Command:** `cargo test --release -p stratadb-query --test arg_refs arg_refs_ab -- --ignored --nocapture`

**Conditions.**
- **Revision:** working tree on top of `e92a75c`, with ADR-0050
  (uncommitted); rustc 1.95.0, release profile.
- **Machine:** the development laptop (Apple Silicon), **on AC power**,
  charging; load average ≈ 5.
- **Method:** each query alternates in place
  (`enable_arg_refs = true`) and reference (`false`), with the first
  variant swapped each round. 9 rounds; median, min and max. Both variants
  must return identical rows: the test asserts it.

**Data.**
- 20 flushed segments × 20,000 rows.
- `service`: 8 values (dictionary-encoded).
- `trace_id`: unique 32-character hex.
- `body`: about 97,000 distinct strings.
- `attributes['user']`: ≈ 98,000 distinct values (shredded).
- `attributes['id']`: unique integers.

## Results (ms)
Medians, with [min–max] in brackets.

### 1 worker
| query | in place | reference | speed-up |
|---|---|---|---|
| `count(attributes['user'])` | 29.3 [28.3–31.1] | 60.8 [60.1–64.7] | 2.08× |
| `approx_count_distinct(attributes['user'])` | 35.8 [34.6–36.4] | 69.6 [69.2–71.1] | 1.95× |
| `approx_count_distinct(attributes['id'])` | 18.5 [17.8–19.1] | 46.1 [45.4–47.2] | 2.48× |
| `count(service)` | 9.9 [9.1–10.6] | 34.6 [33.7–35.7] | 3.51× |
| `approx_count_distinct(service)` | 11.3 [10.1–12.3] | 41.5 [40.5–47.2] | 3.67× |
| `count(trace_id)` | 24.2 [22.7–25.1] | 46.6 [45.1–48.8] | 1.92× |
| `approx_count_distinct(trace_id)` | 27.5 [26.3–28.5] | 55.5 [54.5–58.3] | 2.02× |
| `count(body)` | 35.0 [34.0–38.0] | 60.0 [57.6–63.2] | 1.72× |
| `service, approx_count_distinct(attributes['user'])` | 36.1 [34.9–37.1] | 68.7 [68.2–71.1] | 1.90× |
| control: `attributes['user'], count(*) GROUP BY attributes['user']` | 62.3 [60.8–69.8] | 63.6 [58.9–65.4] | 1.02× |

### 4 workers
| query | in place | reference | speed-up |
|---|---|---|---|
| `count(attributes['user'])` | 12.4 [11.3–13.3] | 23.7 [22.2–25.0] | 1.92× |
| `approx_count_distinct(attributes['user'])` | 15.0 [13.8–17.2] | 28.4 [25.4–30.1] | 1.90× |
| `approx_count_distinct(attributes['id'])` | 7.4 [6.4–7.9] | 18.5 [17.2–22.2] | 2.50× |
| `count(service)` | 3.6 [3.2–3.8] | 12.4 [10.4–13.4] | 3.47× |
| `approx_count_distinct(service)` | 4.0 [3.4–4.2] | 14.6 [13.3–15.3] | 3.67× |
| `count(trace_id)` | 8.0 [7.5–8.7] | 16.4 [15.1–17.4] | 2.05× |
| `approx_count_distinct(trace_id)` | 10.8 [10.0–12.1] | 19.7 [18.1–21.4] | 1.82× |
| `count(body)` | 14.0 [12.3–15.1] | 22.6 [18.8–24.4] | 1.61× |
| `service, approx_count_distinct(attributes['user'])` | 16.1 [14.0–17.7] | 27.9 [25.2–30.5] | 1.74× |
| control | 52.3 [45.3–55.5] | 51.5 [47.1–59.9] | 0.99× |

## Reading
- **Speed-up:** every query with a column argument is 1.6–3.7× faster,
  with non-overlapping ranges. The control query, whose only aggregate
  is `count(*)`, is unchanged. So the difference is the argument path,
  not machine drift.
- **Largest gains, dictionary columns** (`service`): a code compare per
  row, and one hash per dictionary entry.
- **Smallest gain, `body`:** its strings are longer and its values column
  is read whole either way.
- **Against the exact alternative:** with arguments in place,
  `approx_count_distinct(user)` (36 ms) beats the exact
  `GROUP BY user` (62 ms) on one worker. In the ADR-0050 report, it was
  slower (73 vs 49 ms, a different run).
- **Memory:** unchanged, except the transient dictionary hash cache:
  16 bytes per entry, here 9 entries per segment.

## Not measured
- Instructions and cycles per row (no hardware counters on this machine).
- An idle machine.
