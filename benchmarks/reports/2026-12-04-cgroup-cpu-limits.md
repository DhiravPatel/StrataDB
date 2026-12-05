# Effective cgroup v2 limits on real Linux: 2026-12-04 (ADR-0057)

This is a correctness check, not a performance benchmark. It shows that
on a real kernel the engine reads its cgroup v2 limits, sizes its pools
from them, and exports CPU throttling.

**Conditions:**
- **Revision:** working tree on top of `0d09f8d` with ADR-0052–0057
  (uncommitted); rustc 1.95.0 (`rust:1.95-slim` image), debug build.
- **Machine:** a colima VM on the development laptop (Apple Silicon),
  4 vCPUs, about 4 GB of memory.
  - Kernel: Linux 6.8.0-117-generic, cgroup v2, Docker.
  - Limits are set with Docker's `--cpus`, `--cpuset-cpus` and
    `--memory`. The container has a cgroup namespace (`0::/`).
- **Raw output:** kept in the session scratchpad (`evidence_57.txt`,
  `evidence_57b.txt`); every number below is copied from it.

## 1. Live test: plan and throttling
**Command (in the container):**
`cargo test -p stratadb-common --lib cgroup::tests::live -- --include-ignored --nocapture`

The test prints the limits and plan, then runs 4 busy threads for 2 s.
With a quota it checks:
- usage stays within quota × wall time plus one period;
- `nr_throttled` rises when the quota is the binding limit.

| limits | `cpu.max` / cpuset | plan: effective, capacity, source | CPUs used by 4 burners | throttled periods | throttled time |
|---|---|---|---|---|---|
| `--cpus=0.5` | `50000 100000` / 0-3 | 1, 0.5, `cgroup cpu.max` | 0.51 | +20 | +6.98 s |
| `--cpus=1.5` | `150000 100000` / 0-3 | 1, 1.5, `cgroup cpu.max` | 1.52 | +21 | +5.01 s |
| `--cpus=2.5` | `250000 100000` / 0-3 | 2, 2.5, `cgroup cpu.max` | 2.52 | +20 | +2.93 s |
| `--cpus=3.5 --cpuset-cpus=0-1` | `350000 100000` / 0-1 | 2, 2.0, `cgroup cpuset` | 2.00 | +0 | 0 |
| none | `max 100000` / 0-3 | 4, 4.0, `host` | (no quota: plan check only) | | |

- **Quotas:** each is rounded down for the pools (`floor`, at least 1),
  while the fractional capacity is kept.
- **Cpuset:** with a cpuset of 2 CPUs under a 3.5-CPU quota, the cpuset
  binds and nothing is throttled.

### A bug found by the first live run
The first `--cpus=1.5` run reported `host: 1, capacity=1`. The host count
came from `std::thread::available_parallelism`, which on Linux already
floors the quota, so the fractional capacity was lost. The host count is
now the affinity mask (`Cpus_allowed_list` in `/proc/self/status`), and
the rerun gives `host: 4, capacity=1.5`.

A second issue came from the server run without limits. The source read
`cgroup cpuset` because the cpuset covered the whole machine. A limit is
now named only where it binds below what it restricts:
- the quota, below the affinity;
- the cpuset, below the machine's online CPUs.

## 2. `strata-server` end to end
**Script:** create a `cluster.read` token, start `strata-server serve`,
then read the startup log, `GET /api/v1/metrics` and
`GET /api/v1/admin/threads`. Next, burn 4 busy loops for 3 s in the same
container (other processes in the server's cgroup) and read the metrics
and `GET /api/v1/admin/workload` again.

| limits | effective CPUs (source) | thread plan: net / scan / blocking, budget | memory budget (source) | throttled seconds after the burn | throttled admission intervals |
|---|---|---|---|---|---|
| `--cpus=1.5 --memory=1g` | 1 (`cgroup cpu.max`) | 1 / 1 / 26, 34 | 858,993,459 = 0.80 × 1 GiB (`cgroup memory.max`) | 0 → 7.66 | 0 → 4 |
| `--cpus=3.5 --cpuset-cpus=0-1` | 2 (`cgroup cpuset`) | 2 / 2 / 26, 36 | 3,276,154,470 (`physical`) | 0 → 0 | 0 |
| none | 4 (`host`) | 4 / 4 / 26, 40 | 3,276,154,470 (`physical`) | 0 → 0 | 0 |

- **`--cpus=1.5`:** `/admin/threads` reports
  `logical_cpus 4, effective_cpus 1` and `cpu.capacity 1.5`. The cgroup
  object has `cpu_quota 1.5, cpuset_cpus 4, memory_max 1073741824`. The
  scan pool has 1 worker (`strata_scan_pool_workers 1`).
- **Admission:** in the throttled run, the controller counted 4 of its
  1 s intervals as CPU-saturated, although the server's own CPU
  utilization was near 0: the burn ran in other processes. This is the
  intended signal. The quota is shared by the whole cgroup, so a
  throttled cgroup is saturated for admission whoever used the CPU.
- **Before this change:** under `--cpus=1.5` std's count was also 1
  (floored), so the pools were already 1 thread on Linux by accident.
  What is new on Linux:
  - the fractional capacity for utilization;
  - the source and limits reported;
  - the throttling metrics and their use in admission;
  - `memory.high` and ancestor limits in the memory budget;
  - the same rules on every platform path, rather than std's behaviour.

## Not measured
- **`memory.high`:** Docker cannot set it from `docker run`; it is
  covered by fixture tests only. The same holds for limits on parent
  cgroups (systemd slices) and for `io.max`.
- **cgroup v1 hosts.**
- **Query latency under throttling:** that needs a dedicated, idle
  machine.
