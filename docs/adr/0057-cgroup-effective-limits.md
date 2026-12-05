# ADR-0057: Size thread pools and memory from the cgroup v2 effective limits

- **Status:** Accepted
- **Spec references:**
  - STRATA-SYS-02-027: read `cpu.max`, `cpuset.cpus.effective`,
    `memory.max`, `memory.high` and `io.max` from cgroup v2, and size
    thread pools and memory budgets from the effective limits, not host
    totals;
  - STRATA-SYS-02-028: with a fractional quota, size the worker pool to
    `floor(quota)`; track throttling from `cpu.stat` and export
    `strata_cgroup_cpu_throttled_seconds_total`;
  - STRATA-SYS-02-029: memory budget default 0.80 × the limit;
  - STRATA-SYS-03-014: thread budget `2 × cpus + 32`.
- **Extends:** ADR-0030 (memory regions), ADR-0036 (admission, AIMD).
- **Format:** none.

## Context
- **What was there:**
  - `strata doctor host` printed the leaf cgroup's `cpu.max`,
    `memory.max`, `memory.high` and cpuset, but nothing used them;
  - the memory budget read only the leaf cgroup's `memory.max`;
  - every pool and the default query parallelism used
    `available_parallelism()`;
  - admission computed CPU utilization against the whole-CPU count.
- **Why `available_parallelism` was not enough:**
  - on Linux it already floors the leaf-to-root `cpu.max` and applies
    the affinity mask. Under `--cpus=1.5` it returns 1. This is
    undocumented std behaviour, nothing reported where the number came
    from, and macOS ignores it;
  - it hides the fractional part. Admission measured utilization against
    1 CPU when 1.5 were available;
  - nothing read `cpu.stat`. A throttled server looked idle to the AIMD
    controller: its own CPU time stays moderate while it waits for the
    next quota period.
- **Memory:** above `memory.high` the kernel throttles and reclaims. A
  budget of 0.80 × `memory.max` could sit above `memory.high`.

## Decision
### `stratadb_common::cgroup`
- **Reading:** pure parsers for `cpu.max`, cpuset lists, `memory.max` /
  `memory.high`, `io.max` and `cpu.stat`. `Limits::read_from` takes
  `/proc/self/cgroup` and a reader closure, so every rule is tested on
  fixture files.
- **Ancestors:** the process's cgroup directory and its ancestors up to
  `/sys/fs/cgroup` (at most 32) are read:
  - `cpu.max`: the smallest quota in CPUs;
  - `memory.max` and `memory.high`: the smallest of each;
  - `cpuset.cpus.effective` and `io.max`: the innermost that sets one
    (the cpuset is already effective).
  So a systemd slice's quota applies to the service under it. In a
  container without a cgroup namespace (`/proc/self/cgroup` names a path
  that does not exist inside it), the mount point's files apply.
- **Bounds and failures:** unreadable or malformed files mean "no limit".
  Cpuset lists are capped at 4,096 ranges and CPU ids below 65,536.
  `io.max` is capped at 256 devices. A path containing `..` is refused.
- **Host count:** the affinity mask (`Cpus_allowed_list` of
  `/proc/self/status`), else `available_parallelism`. The affinity mask
  is used because std's count is already floored by the quota.

### CPU plan
- `effective = max(1, min(host, cpuset, floor(cpu.max)))`.
- `capacity = min(host, cpuset, cpu.max)`, fractional.
- `source` names the limit that set `effective`, if it binds below what
  it restricts: `cgroup cpu.max` (below the affinity count), or
  `cgroup cpuset` (below the machine's online CPUs,
  `/sys/devices/system/cpu/online`). Otherwise it is `host`.
- Computed once per process (`cgroup::cpu_plan()`): pools are fixed at
  start. Changing a running container's limits needs a restart
  (documented).

### What is sized from it
- **Thread plan:** `scan_threads` and `net_threads` default to
  `effective`; the thread budget is `2 × effective + 32`, and the
  blocking pool fills the rest. Explicit settings still win, and are
  checked against the budget.
- **Scan pool:** the default worker count, when no plan configures it
  (tests, embedded use).
- **Queries:** the default `QueryOptions::parallelism` is
  `min(effective, 8)`.
- **Memory:** the budget's base is `min(memory.max, memory.high)` over
  the cgroup and its ancestors. The source is reported as
  `cgroup memory.max`, `cgroup memory.high`,
  `cgroup v1 memory.limit_in_bytes` or `physical`.
- **Admission:**
  - utilization is process CPU time over `wall × capacity`, so a
    fractional quota counts as such;
  - an interval in which `nr_throttled` rose counts as fully utilized.
    AIMD then shrinks batch slots while interactive latency is over
    target, as on a saturated host;
  - throttled intervals are counted.

### Reporting
- **Metrics:**
  - `strata_cpu_logical`, `strata_cpu_effective{source}`;
  - `strata_cgroup_cpu_quota`, when set;
  - `strata_cgroup_cpu_throttled_seconds_total`,
    `strata_cgroup_cpu_throttled_periods_total` and
    `strata_cgroup_cpu_periods_total`, when `cpu.stat` reports them;
  - `strata_workload_cpu_throttled_intervals_total`.
- **`GET /api/v1/admin/threads`:** `effective_cpus`, and a `cpu` object
  with the plan, the cgroup limits (`io.max` included) and the
  throttling counters.
- **Startup log:** an `effective resource limits` line, plus one line per
  `io.max` device.
- **`strata doctor host`:** reads through the same module, so it reports
  the ancestors' limits and the effective CPU count.

## Tests
- **`cgroup` unit tests:**
  - quota parsing (fractional, `max`, malformed);
  - cpuset counting (overlaps, bounds);
  - memory, `io.max` and `cpu.stat` parsing;
  - the affinity list;
  - the ancestor walk and its depth bound;
  - the tightest ancestor in a systemd slice;
  - containers with and without a cgroup namespace;
  - plan rounding, sources and capacity.
- **Memory:** `memory.high` below `memory.max` is chosen and labelled,
  v1 is labelled, and the cgroup and physical limits are picked between.
- **Admission:**
  - a fractional capacity lowers utilization against the whole count;
  - a throttled interval reads 1 and makes AIMD shrink batch slots where
    the unthrottled reading holds them.
- **Server (`tests/cpu_limits.rs`):**
  - 3.5 CPUs on a 16-CPU host gives a thread plan of 3 net and 3 scan
    threads, a budget of 38, and exact metric lines and JSON fields;
  - without a cgroup, only the host series appear.
- **`tests/http.rs`:** `/admin/threads` budget equals
  `2 × effective_cpus + 32`; `/metrics` has the CPU series.
- **Doctor:** a fixture whose slice quota (2.5) is tighter than the
  service's (4) reports 2.5 CPUs and `memory.high`.
- **Live (ignored, Linux only):** `live_cgroup_quota_and_throttling`
  prints the real plan, burns CPU on more threads than the quota allows,
  and checks the throttling counters and the quota.

## Evidence
Report `benchmarks/reports/2026-12-04-cgroup-cpu-limits.md` (Linux 6.8
in a colima VM with 4 CPUs, cgroup v2, Docker limits):

| limits | plan | burn result |
|---|---|---|
| `--cpus=0.5` | 1 worker, capacity 0.5, `cgroup cpu.max` | 0.51 CPUs used, +20 throttled periods |
| `--cpus=1.5` | 1 worker, capacity 1.5 | 1.52 CPUs, +21 throttled |
| `--cpus=2.5` | 2 workers, capacity 2.5 | 2.52 CPUs, +20 throttled |
| `--cpus=3.5 --cpuset-cpus=0-1` | 2 workers, `cgroup cpuset` | 2.00 CPUs, no throttling |
| none | 4 workers, `host` | |

**`strata-server` under `--cpus=1.5 --memory=1g`:**
- the thread plan is 1 net, 1 scan and 26 blocking threads, with a
  budget of 34;
- the memory budget is 0.80 × 1 GiB, from `cgroup memory.max`;
- `strata_cgroup_cpu_throttled_seconds_total` went from 0 to 7.66 after
  a 3 s burn in the container;
- admission counted 4 throttled intervals.
Without limits the server plans 4/4/26 with a budget of 40, from `host`.

**Two bugs caught by the live runs:**
- capacity read 1.0 under a 1.5 quota, because the host count came from
  std, already floored. It now comes from the affinity mask;
- the source read `cgroup cpuset` for a cpuset spanning the whole
  machine. A limit is now named only where it binds below what it
  restricts.

## Alternatives rejected
- **Keep `available_parallelism`:** right number on Linux, by accident.
  It gives no source, no fractional capacity and no throttling signal.
- **Ceil the quota:** with 3.5 CPUs, 4 busy workers are throttled in
  every period. Rounding down leaves the fraction for the net and
  blocking threads; the spec asks for `floor`.
- **Re-read the limits periodically and resize the pools:** the pools
  and memory regions are fixed at start by design (ADR-0030/0036). A
  restart after a limit change is simpler and is documented. Throttling
  is read live.
- **Size I/O concurrency from `io.max`:** no engine component is
  rate-based. The per-device in-flight cap bounds concurrency, not
  bandwidth, and `io.max` limits bytes and IOPS. `io.max` is reported,
  and sizing is a follow-up.
- **Read the affinity with `sched_getaffinity`:** that needs `unsafe` or
  a new dependency. `/proc/self/status` gives the same mask.

## Consequences
- **Behaviour change in containers:**
  - pools are sized from the quota or cpuset everywhere, not only where
    std happened to apply it;
  - the memory budget drops below `memory.high` when one is set;
  - the thread budget shrinks with the effective CPUs.
- **Not done:**
  - `io.max`-based sizing;
  - PSI `poll()` triggers (STRATA-SYS-02-030; PSI averages are already
    read each tick);
  - resizing on a live limit change;
  - cgroup v1 CPU limits (v1 memory is still read).
