# ADR-0061: Per-device I/O latency histograms and read-latency device health

- **Status:** Accepted
- **Spec references:**
  - STRATA-SYS-04-023: the I/O engine keeps per-device latency histograms
    for reads, writes and flushes, `strata_io_latency_seconds{device,op}`;
  - STRATA-SYS-04-024: if a device's p99 read latency exceeds 10× its
    baseline for 30 s, mark it degraded, stop placing new parts on it, and
    alert; reads continue;
  - IX.22.8: the device lifecycle.
- **Extends:**
  - ADR-0027 (the I/O engine; per-device in-flight gates,
    STRATA-SYS-04-008);
  - the device monitor (WAL fsync p99).
- **Format:** none.

## Context
- **What was missing:**
  - the I/O engine counted reads, bytes and in-flight calls, but timed
    nothing per device;
  - device health came only from the WAL's fsync histogram;
  - a data device whose reads became slow (a failing SSD, a noisy
    neighbour on shared block storage) was invisible until queries timed
    out.
- **Where devices already live:** the portable backend has a gate per
  device (`st_dev`) that every `pread`, `pwrite` and `fsync` passes. That
  is where per-device state belongs.

## Decision
### Histograms
- **Where:** each device gate holds three histograms (`read`, `write`,
  `flush`) with microsecond buckets (1 µs … 10 s).
- **What is timed:** the system call, after the device permit is taken.
  Waiting for the permit is the engine's own queueing, not device
  latency (it is in `strata_io_inflight_waits_total`). A short read's
  resubmission is timed as another call.
- **Names:** devices are named once, when first seen: the block device
  behind `/sys/dev/block/MAJ:MIN` on Linux (`nvme0n1p2`), otherwise
  `MAJ:MIN` (with the platform's `dev_t` encoding).
- **Bounds:** 256 devices; later devices share one `other` entry.
- **API:** `IoEngine::device_stats()`. It is a default method, empty for
  backends without devices; `FaultyIo` delegates to the engine it wraps.
  `Engine::io_device_stats()` and `Engine::data_device()` (the data
  directory's `st_dev`) expose it.
- **Metrics:** `strata_io_latency_seconds{device,op}`, a Prometheus
  histogram per device and operation, with escaped label values.

### Read latency in device health
- **Two signals:** the device monitor gains a second signal next to WAL
  fsync p99: the data device's read p99, read from those histograms every
  10 s tick.
- **Each signal has its own:**
  - **baseline:** the p99 of its first 64 samples, then an EWMA of
    healthy windows, weight 1/8;
  - **factor:** fsync 4× (unchanged); read 10× (the spec);
  - **window minimum:** fsync 16 samples; read 64 samples.
- **Floor:** the read baseline is never below 1 ms
  (`read_baseline_floor`). Most reads hit the page cache, so a raw
  baseline would be a few microseconds, and any cold read would look like
  "10× slower". With the floor, the device is called degraded only when
  read p99 stays above 10 ms.
- **Degrading and recovering:** the device degrades if either signal is
  slow for 30 s, and recovers when every signal has been normal for
  5 min.
- **Reporting:** the reason (`fsync` or `read`) is logged, and reported in
  `GET /api/v1/ready` under `"device"` with both baselines. The
  device-state series in `/metrics` follow it.
- **Unchanged:** `UNKNOWN → HEALTHY` still needs the fsync baseline.
  Without per-device statistics (other backends) the monitor is exactly
  the old fsync-only monitor; `observe` keeps that API.
- **"Stop placing new parts on it":** this does not apply yet. One engine
  has one data directory, so there is nowhere else to place parts. A
  degraded device makes the server `DEGRADED`; reads continue (it stays
  ready).

## Tests
- **I/O engine:**
  - `dev_t` decoding per platform; naming, including `MAJ:MIN` with no
    block device behind it;
  - real `pwrite`, `fsync` and `pread` calls are counted per device and
    operation;
  - the wrapper delegates; backends without devices report none;
  - the 257th device shares `other`, and known devices keep their entry.
- **Device monitor:**
  - page-cache-fast reads give a 1 ms baseline;
  - 5 ms cold reads stay healthy for minutes;
  - windows with too few reads are not evidence;
  - 50 ms reads degrade within 30 s with reason `read`;
  - 5 min of normal reads recover it and clear the reason;
  - without read data it is the fsync-only monitor;
  - the existing fsync tests are unchanged.
- **Server (`tests/io_latency.rs`):**
  - rendering: counts, sums, cumulative buckets to `+Inf`, one header,
    escaped labels, nothing when there are no devices;
  - a real engine (synchronous WAL, a flush, a query) reports writes, at
    least 20 fsyncs and segment reads on its data directory's device,
    and the rendered series agree.
- **`tests/lifecycle.rs`:** `/ready` carries `"device"`.

## Evidence
- **Cost, measured** (`io::tests::device_latency_cost`, release, laptop
  at load ≈ 4, three runs): recording takes **~58 ns per I/O call**
  (two clock reads and a histogram update).
  - A page-cached 4 KiB read through the engine takes ~590 ns, so that
    worst case costs ~9.7%.
  - Reads that reach a device (tens of µs and up) pay well under 1%.
- **Not measured:** an end-to-end degraded device (it needs fault
  injection at the block layer). The decision logic is covered by the
  monitor tests with synthetic histograms; collection by real engine I/O.

## Alternatives rejected
- **Time from submission (including the permit wait):** that would
  blame the device for the engine's own queueing. Permit waits have
  their own counter.
- **One read histogram for all devices:** the spec asks for per-device
  histograms, and health needs the data device's alone.
- **Sampling 1 in N calls** to cut the 58 ns: a degraded window may hold
  only some hundred reads, and sampling would delay detection. The cost
  matters only for cached reads, which are cheap anyway.
- **No floor on the read baseline:** cache-hit p99s of microseconds would
  turn every cold scan into a false "degraded".

## Consequences
- **New:** `/metrics` gains 3 histograms per device (about 25 series
  each); `/ready` gains `"device"`.
- **Cost:** every storage system call pays about 58 ns.
- **Not done:**
  - placement away from degraded devices (one data directory);
  - write-latency health (fsync covers durability writes);
  - per-device latency for an io_uring backend (when it exists, it must
    fill the same histograms).
