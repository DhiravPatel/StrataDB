# Compaction write throttle: behaviour and foreground latency: 2026-12-05 (ADR-0059)

## Conditions
- **Revision:** `0bb79fa` plus the working tree (ADR-0059, uncommitted);
  rustc 1.95.0.
- **Machine:** the development laptop (Apple Silicon, internal NVMe,
  APFS).
- **Load:** the load average from other processes was **25–170** during
  the A/B (169.9 at the start, 24.8 at the end). Every number below is
  affected by it.

## 1. Behaviour (tests)
`cargo test -p stratadb-storage --test merge_throttle` (debug build, load
about 100–170):

| test | result |
|---|---|
| 8 MiB compaction at 4 MiB/s | took at least `(bytes − 4 MiB burst) / rate`; every output byte went through the bucket; flushes 0 bytes |
| flush during a 64 KiB/s compaction (≈ 64 s if paced) | compaction done well within the 45 s bound; 1 foreground bypass; the rest unpaced |
| live change to unlimited during a wait | the wait ended; rate 0 reported |
| close during a background compaction at 64 KiB/s | close well within the 45 s bound; reopen: all 8,000 rows, 0 quarantined |
| `stats()` ×20 while a paced rewrite holds the manifest lock | under 5 s in all, with cached manifest fields; fresh after the commit |
| retention read during a paced rewrite | ended the pacing (1 foreground bypass) |
| a 5 MiB flush | one bandwidth sample; automatic rate = max(sample / 2, 8 MiB/s) |

**Found while testing.** Before this change `Engine::stats()` took the
manifest lock. In a debug build under this load, an unthrottled 8 MiB
compaction already held it for about 12 s, and every metrics scrape
waited that long. It now uses `try_lock` and cached values. The HTTP
retention read also waited; it now ends the pacing.

## 2. Foreground latency A/B
**Command:**
`AB_ROUNDS=3 AB_SEGS=32 cargo test --release -p stratadb-storage --test
merge_throttle merge_throttle_ab -- --ignored --nocapture`

**Setup:** each arm writes 32 segments of about 4 MiB (incompressible
bodies, `Durability::Sync`) to a fresh directory. It then compacts them
into one 123 MiB segment on a thread, while the main thread commits
single events (each waits for its WAL fsync) until the compaction ends.
The arms are unthrottled (rate 0) and throttled at 32 MiB/s; they
alternate within each round.

| round | arm | compaction time | commits during it | p50 ms | p99 ms | max ms |
|---|---|---|---|---|---|---|
| 0 | unthrottled | 47.10 s | 9,817 | 4.18 | 12.33 | 81.34 |
| 0 | throttled | 41.91 s | 9,780 | 3.99 | 11.93 | 38.19 |
| 1 | unthrottled | 35.18 s | 6,741 | 4.74 | 12.07 | 67.88 |
| 1 | throttled | 36.18 s | 8,842 | 3.96 | 9.46 | 279.09 |
| 2 | unthrottled | 24.11 s | 4,566 | 4.59 | 13.11 | 75.25 |
| 2 | throttled | 43.28 s | 10,902 | 3.92 | 11.25 | 76.27 |

The idle baselines (200 commits before each compaction) had a p50 of
3.99–4.76 ms and a p99 of 6.9–60.6 ms.

## Reading
- **Latency:** during compaction, commit p50 was lower when throttled in
  all three rounds (−5% to −17%), and so was p99 (−3% to −22%). The
  maximum was not better: one throttled round had a 279 ms outlier.
  - Three rounds on a machine whose load swung from 25 to 170 do not
    establish significance. The direction is consistent; the size is
    small.
  - The reason it is small: this NVMe absorbs a 123 MiB write in well
    under a second.
- **Compaction is CPU-bound here.** It took 24–47 s for 123 MiB in
  release mode, mostly reading, decoding and re-encoding under load. At
  32 MiB/s the write phase needs about 4 s, so pacing hardly changes the
  total. The spread (24–47 s within one arm) is load, not the throttle.
- **What the throttle is for:** slow or shared devices (network block
  storage, HDDs, busy multi-tenant hosts), where a burst write raises
  fsync latency for everyone. This laptop cannot show that.
- **The guarantees are what the tests pin down:** flushes, backups,
  retention calls and shutdown never wait for pacing, and monitoring never
  waits for a rewrite.

## Not measured
- A slow or shared device (the case the throttle is for), and an idle
  machine.
- Query read latency during compaction (only WAL commits were timed).
- The automatic rate's choice (50% of the measured bandwidth) against
  other fractions.
