//! cgroup v2 resource limits (spec VIII.2, STRATA-SYS-02-027/028/029).
//!
//! The engine sizes its thread pools and memory budget from the limits it
//! actually runs under, not from host totals. This module reads them:
//!
//! - **`cpu.max`:** the CPU quota (`"350000 100000"` = 3.5 CPUs). The
//!   tightest quota among the process's cgroup and its ancestors applies.
//! - **`cpuset.cpus.effective`:** the CPUs the cgroup may run on.
//! - **`memory.max` / `memory.high`:** the hard limit and the throttle
//!   point. The smallest value among the cgroup and its ancestors applies.
//! - **`io.max`:** per-device bandwidth and IOPS limits (reported).
//! - **`cpu.stat`:** `nr_periods`, `nr_throttled`, `throttled_usec`, read
//!   on demand for the throttling metric and admission control.
//!
//! [`plan_cpus`] turns the limits into the engine's CPU count:
//! `min(host, cpuset, floor(quota))`, at least 1 (STRATA-SYS-02-028).
//!
//! Parsing is pure and takes a reader closure, so every rule is tested on
//! fixture files. Unreadable or malformed files mean "no limit": the host
//! value then applies. All inputs are bounded (ancestor depth, cpuset
//! ranges, `io.max` lines).

use std::sync::OnceLock;

/// The cgroup v2 mount point.
pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";
/// Ancestors examined above the process's own cgroup.
pub const MAX_DEPTH: usize = 32;
/// Highest CPU number accepted in a cpuset.
pub const MAX_CPU_ID: usize = 1 << 16;
/// Ranges accepted in a cpuset list.
pub const MAX_CPUSET_RANGES: usize = 4096;
/// Devices accepted from `io.max`.
pub const MAX_IO_DEVICES: usize = 256;

/// A `cpu.max` quota: `quota_us` of CPU time per `period_us`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuQuota {
    pub quota_us: u64,
    pub period_us: u64,
}

impl CpuQuota {
    /// The quota in CPUs (3.5 for `"350000 100000"`).
    pub fn cpus(&self) -> f64 {
        self.quota_us as f64 / self.period_us as f64
    }

    /// Whole CPUs a worker pool may use: `floor(quota)`, at least 1.
    pub fn whole_cpus(&self) -> usize {
        usize::try_from(self.quota_us / self.period_us)
            .unwrap_or(usize::MAX)
            .max(1)
    }
}

/// Parse `cpu.max` (`"max 100000"` or `"<quota> <period>"`). `None` means
/// no quota (also for malformed contents).
pub fn parse_cpu_max(s: &str) -> Option<CpuQuota> {
    let mut it = s.split_whitespace();
    let quota = it.next()?;
    let period_us: u64 = match it.next() {
        Some(p) => p.parse().ok()?,
        // The kernel always writes the period; a bare quota uses the
        // default period of 100 ms.
        None => 100_000,
    };
    if quota == "max" || period_us == 0 || it.next().is_some() {
        return None;
    }
    let quota_us: u64 = quota.parse().ok()?;
    (quota_us > 0).then_some(CpuQuota {
        quota_us,
        period_us,
    })
}

/// Count the CPUs in a cpuset list (`"0-3,8,10-11"` = 7). Overlapping
/// ranges count once. `None` for an empty or malformed list.
pub fn parse_cpuset(s: &str) -> Option<usize> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut ranges = Vec::new();
    for part in s.split(',') {
        if ranges.len() >= MAX_CPUSET_RANGES {
            return None;
        }
        let part = part.trim();
        let (lo, hi) = match part.split_once('-') {
            Some((a, b)) => (a.parse::<usize>().ok()?, b.parse::<usize>().ok()?),
            None => {
                let n = part.parse::<usize>().ok()?;
                (n, n)
            }
        };
        if lo > hi || hi >= MAX_CPU_ID {
            return None;
        }
        ranges.push((lo, hi));
    }
    ranges.sort_unstable();
    let mut count = 0;
    let mut next = 0; // first CPU not yet counted
    for (lo, hi) in ranges {
        let lo = lo.max(next);
        if lo <= hi {
            count += hi - lo + 1;
            next = hi + 1;
        }
    }
    Some(count)
}

/// Parse `memory.max` / `memory.high`. `None` for `max` or malformed.
pub fn parse_memory(s: &str) -> Option<u64> {
    let s = s.trim();
    if s == "max" {
        return None;
    }
    s.parse().ok()
}

/// One device's `io.max` line. `None` fields are unlimited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoLimit {
    /// `MAJ:MIN`.
    pub device: String,
    pub rbps: Option<u64>,
    pub wbps: Option<u64>,
    pub riops: Option<u64>,
    pub wiops: Option<u64>,
}

/// Parse `io.max` (`"8:16 rbps=max wbps=1048576 riops=max wiops=120"` per
/// line). Lines with no limit are dropped; at most [`MAX_IO_DEVICES`].
pub fn parse_io_max(s: &str) -> Vec<IoLimit> {
    let mut out = Vec::new();
    for line in s.lines().take(MAX_IO_DEVICES) {
        let mut it = line.split_whitespace();
        let Some(device) = it.next() else { continue };
        if !device.contains(':') {
            continue;
        }
        let mut l = IoLimit {
            device: device.to_owned(),
            rbps: None,
            wbps: None,
            riops: None,
            wiops: None,
        };
        for kv in it {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            let v = if v == "max" { None } else { v.parse().ok() };
            match k {
                "rbps" => l.rbps = v,
                "wbps" => l.wbps = v,
                "riops" => l.riops = v,
                "wiops" => l.wiops = v,
                _ => {}
            }
        }
        if l.rbps.is_some() || l.wbps.is_some() || l.riops.is_some() || l.wiops.is_some() {
            out.push(l);
        }
    }
    out
}

/// CPU accounting from `cpu.stat`. The throttling fields exist only when
/// the cpu controller is enabled for the cgroup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuStat {
    pub usage_usec: u64,
    pub nr_periods: Option<u64>,
    pub nr_throttled: Option<u64>,
    pub throttled_usec: Option<u64>,
}

impl CpuStat {
    pub fn parse(s: &str) -> Self {
        let mut st = Self::default();
        for line in s.lines() {
            let mut it = line.split_whitespace();
            let (Some(k), Some(v)) = (it.next(), it.next()) else {
                continue;
            };
            let Ok(v) = v.parse::<u64>() else { continue };
            match k {
                "usage_usec" => st.usage_usec = v,
                "nr_periods" => st.nr_periods = Some(v),
                "nr_throttled" => st.nr_throttled = Some(v),
                "throttled_usec" => st.throttled_usec = Some(v),
                _ => {}
            }
        }
        st
    }

    /// Time throttled, in seconds (0 when not reported).
    pub fn throttled_seconds(&self) -> f64 {
        self.throttled_usec.unwrap_or(0) as f64 / 1e6
    }
}

/// The process's own cgroup v2 directory from `/proc/self/cgroup`
/// (`"0::/system.slice/x.service"` → `/sys/fs/cgroup/system.slice/x.service`).
/// `None` on a v1-only host.
pub fn own_dir(proc_self_cgroup: &str) -> Option<String> {
    let path = proc_self_cgroup
        .lines()
        .find_map(|l| l.strip_prefix("0::"))?
        .trim()
        .trim_end_matches('/');
    if path.contains("..") {
        return None;
    }
    Some(format!("{CGROUP_ROOT}{path}"))
}

/// The process's cgroup directory and its ancestors up to the mount point,
/// innermost first (at most [`MAX_DEPTH`] + 1 entries).
fn dirs(own: &str) -> Vec<String> {
    let mut out = vec![own.to_owned()];
    let mut cur = own;
    while out.len() <= MAX_DEPTH {
        match cur.rfind('/') {
            Some(i) if cur.len() > CGROUP_ROOT.len() && i >= CGROUP_ROOT.len() => {
                cur = &cur[..i];
                out.push(cur.to_owned());
            }
            _ => break,
        }
    }
    out
}

/// The cgroup v2 limits that apply to this process.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    /// The process's cgroup directory; `None` without cgroup v2.
    pub dir: Option<String>,
    /// The tightest `cpu.max` of the cgroup and its ancestors.
    pub cpu_quota: Option<CpuQuota>,
    /// CPUs in `cpuset.cpus.effective`.
    pub cpuset_cpus: Option<usize>,
    /// The smallest `memory.max` of the cgroup and its ancestors.
    pub memory_max: Option<u64>,
    /// The smallest `memory.high` of the cgroup and its ancestors.
    pub memory_high: Option<u64>,
    /// `io.max` of the innermost cgroup that sets one.
    pub io_max: Vec<IoLimit>,
    /// The machine's online CPUs (`/sys/devices/system/cpu/online`), to
    /// tell a cpuset that restricts from one that spans the machine.
    pub online_cpus: Option<usize>,
}

impl Limits {
    /// Read the limits given `/proc/self/cgroup` and a file reader.
    pub fn read_from(proc_self_cgroup: &str, read: impl Fn(&str) -> Option<String>) -> Self {
        let Some(own) = own_dir(proc_self_cgroup) else {
            return Self::default();
        };
        let mut l = Self {
            dir: Some(own.clone()),
            online_cpus: read("/sys/devices/system/cpu/online")
                .as_deref()
                .and_then(parse_cpuset),
            ..Self::default()
        };
        for d in dirs(&own) {
            let get = |f: &str| read(&format!("{d}/{f}"));
            if let Some(q) = get("cpu.max").as_deref().and_then(parse_cpu_max) {
                if l.cpu_quota.is_none_or(|c| q.cpus() < c.cpus()) {
                    l.cpu_quota = Some(q);
                }
            }
            if l.cpuset_cpus.is_none() {
                l.cpuset_cpus = get("cpuset.cpus.effective")
                    .as_deref()
                    .and_then(parse_cpuset);
            }
            if let Some(m) = get("memory.max").as_deref().and_then(parse_memory) {
                l.memory_max = Some(l.memory_max.map_or(m, |c| c.min(m)));
            }
            if let Some(m) = get("memory.high").as_deref().and_then(parse_memory) {
                l.memory_high = Some(l.memory_high.map_or(m, |c| c.min(m)));
            }
            if l.io_max.is_empty() {
                l.io_max = get("io.max")
                    .as_deref()
                    .map(parse_io_max)
                    .unwrap_or_default();
            }
        }
        l
    }

    /// Read this process's limits (Linux; empty elsewhere).
    pub fn detect() -> Self {
        match std::fs::read_to_string("/proc/self/cgroup") {
            Ok(cg) => Self::read_from(&cg, |p| std::fs::read_to_string(p).ok()),
            Err(_) => Self::default(),
        }
    }

    /// The memory limit to size budgets from, and its file: the smaller of
    /// `memory.max` and `memory.high` (above `memory.high` the kernel
    /// throttles and reclaims).
    pub fn memory_limit(&self) -> Option<(u64, &'static str)> {
        match (self.memory_max, self.memory_high) {
            (Some(m), Some(h)) if h < m => Some((h, "cgroup memory.high")),
            (Some(m), _) => Some((m, "cgroup memory.max")),
            (None, Some(h)) => Some((h, "cgroup memory.high")),
            (None, None) => None,
        }
    }

    /// Read `cpu.stat` of this process's cgroup.
    pub fn cpu_stat(&self, read: impl Fn(&str) -> Option<String>) -> Option<CpuStat> {
        let d = self.dir.as_ref()?;
        read(&format!("{d}/cpu.stat")).map(|s| CpuStat::parse(&s))
    }
}

/// PSI `avg10` (percent) of the `some` or `full` line of a pressure file
/// (`some avg10=1.50 avg60=0.20 avg300=0.05 total=12345`).
pub fn parse_psi_avg10(text: &str, kind: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.split_whitespace().next() == Some(kind))?
        .split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// Memory use and pressure of this process's cgroup, read now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MemoryUse {
    /// `memory.current` of the process's cgroup (includes page cache).
    pub current: Option<u64>,
    /// `inactive_file` of the cgroup's `memory.stat`: page cache the kernel
    /// reclaims first.
    pub inactive_file: Option<u64>,
    /// `some avg10` of the cgroup's `memory.pressure`, else of
    /// `/proc/pressure/memory` (percent of time some task stalled).
    pub psi_some_avg10: Option<f64>,
}

impl MemoryUse {
    /// The working set: `memory.current − inactive_file`, as kubelet
    /// computes it for eviction. A database that reads files keeps
    /// `memory.current` near the limit with clean page cache; the working
    /// set is what the kernel cannot easily reclaim.
    pub fn working_set(&self) -> Option<u64> {
        self.current
            .map(|c| c.saturating_sub(self.inactive_file.unwrap_or(0)))
    }
}

/// `inactive_file` from a cgroup `memory.stat`.
pub fn parse_inactive_file(memory_stat: &str) -> Option<u64> {
    memory_stat.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        (it.next()? == "inactive_file").then(|| it.next()?.parse().ok())?
    })
}

impl Limits {
    /// Read `memory.current`, `inactive_file` and memory PSI (cgroup-local
    /// first).
    pub fn memory_use(&self, read: impl Fn(&str) -> Option<String>) -> MemoryUse {
        let local = |f: &str| self.dir.as_ref().and_then(|d| read(&format!("{d}/{f}")));
        MemoryUse {
            current: local("memory.current").as_deref().and_then(parse_memory),
            inactive_file: local("memory.stat")
                .as_deref()
                .and_then(parse_inactive_file),
            psi_some_avg10: local("memory.pressure")
                .or_else(|| read("/proc/pressure/memory"))
                .as_deref()
                .and_then(|t| parse_psi_avg10(t, "some")),
        }
    }
}

/// [`MemoryUse`] of this process, read now.
pub fn memory_use() -> MemoryUse {
    limits().memory_use(|p| std::fs::read_to_string(p).ok())
}

/// The CPU count the engine sizes its pools from, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct CpuPlan {
    /// CPUs this process may run on: its affinity mask on Linux
    /// (`Cpus_allowed_list`), else `available_parallelism`. Not reduced by
    /// the quota, so a fractional quota's capacity stays visible.
    pub host: usize,
    /// CPUs in the cgroup's cpuset.
    pub cpuset: Option<usize>,
    /// The CPU quota in CPUs (fractional).
    pub quota: Option<f64>,
    /// `min(host, cpuset, floor(quota))`, at least 1.
    pub effective: usize,
    /// Which limit set `effective`: `"cgroup cpu.max"`, `"cgroup cpuset"`
    /// or `"host"`.
    pub source: &'static str,
}

impl CpuPlan {
    /// CPU capacity in CPUs, fractional quota included (for utilization).
    pub fn capacity(&self) -> f64 {
        let whole = self.host.min(self.cpuset.unwrap_or(usize::MAX)).max(1) as f64;
        self.quota.map_or(whole, |q| q.min(whole))
    }
}

/// Size the engine's CPU count from the host and the cgroup limits
/// (STRATA-SYS-02-028: a fractional quota rounds down).
pub fn plan_cpus(host: usize, limits: &Limits) -> CpuPlan {
    let host = host.max(1);
    let quota = limits.cpu_quota.map(|q| q.whole_cpus());
    let effective = host
        .min(limits.cpuset_cpus.unwrap_or(usize::MAX))
        .min(quota.unwrap_or(usize::MAX))
        .max(1);
    // A limit is named only where it binds below what it restricts: the
    // quota below the affinity, the cpuset below the machine (the affinity
    // mask already reflects the cpuset, so it cannot tell).
    let source = if quota.is_some_and(|q| q == effective && q < host) {
        "cgroup cpu.max"
    } else if limits.cpuset_cpus.is_some_and(|c| {
        c.max(1) == effective && (c < host || limits.online_cpus.is_some_and(|o| c < o))
    }) {
        "cgroup cpuset"
    } else {
        "host"
    };
    CpuPlan {
        host,
        cpuset: limits.cpuset_cpus,
        quota: limits.cpu_quota.map(|q| q.cpus()),
        effective,
        source,
    }
}

/// This process's limits, read once (pools are sized at start).
pub fn limits() -> &'static Limits {
    static L: OnceLock<Limits> = OnceLock::new();
    L.get_or_init(Limits::detect)
}

/// CPUs in `Cpus_allowed_list` of `/proc/self/status` (the affinity mask).
pub fn parse_affinity(proc_self_status: &str) -> Option<usize> {
    proc_self_status
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
        .and_then(parse_cpuset)
}

/// CPUs this process may run on, before any quota. On Linux
/// `available_parallelism` already applies `floor(cpu.max)`, which would
/// hide a fractional quota's capacity (1.5 CPUs would read as 1), so the
/// affinity mask is read instead.
pub fn host_cpus() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .as_deref()
        .and_then(parse_affinity)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// This process's CPU plan, computed once.
pub fn cpu_plan() -> &'static CpuPlan {
    static P: OnceLock<CpuPlan> = OnceLock::new();
    P.get_or_init(|| plan_cpus(host_cpus(), limits()))
}

/// `cpu.stat` of this process's cgroup, read now (Linux with cgroup v2).
pub fn cpu_stat() -> Option<CpuStat> {
    limits().cpu_stat(|p| std::fs::read_to_string(p).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn reader(files: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = files
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |p| m.get(p).cloned()
    }

    #[test]
    fn cpu_max_parses_quota_and_unlimited() {
        let q = parse_cpu_max("350000 100000\n").unwrap();
        assert_eq!(q.cpus(), 3.5);
        assert_eq!(q.whole_cpus(), 3);
        assert_eq!(parse_cpu_max("max 100000\n"), None);
        assert_eq!(parse_cpu_max("50000 100000").unwrap().whole_cpus(), 1);
        assert_eq!(parse_cpu_max("200000 100000").unwrap().whole_cpus(), 2);
        assert_eq!(parse_cpu_max("150000").unwrap().cpus(), 1.5);
        for bad in ["", "x 100000", "1000 0", "0 100000", "1 2 3", "-5 100000"] {
            assert_eq!(parse_cpu_max(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn cpuset_counts_unique_cpus() {
        assert_eq!(parse_cpuset("0-3,8,10-11\n"), Some(7));
        assert_eq!(parse_cpuset("5"), Some(1));
        assert_eq!(parse_cpuset("0-3,2-5"), Some(6));
        assert_eq!(parse_cpuset("4-7,0-1"), Some(6));
        assert_eq!(parse_cpuset("0-1,0-1,1"), Some(2));
        for bad in ["", "\n", "3-1", "a", "0-", "0,,1", "0-70000"] {
            assert_eq!(parse_cpuset(bad), None, "{bad:?}");
        }
        let many = (0..MAX_CPUSET_RANGES + 1)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(parse_cpuset(&many), None);
    }

    #[test]
    fn memory_and_io_parse() {
        assert_eq!(parse_memory("max\n"), None);
        assert_eq!(parse_memory("1073741824\n"), Some(1 << 30));
        assert_eq!(parse_memory("lots"), None);
        let io = parse_io_max(
            "8:0 rbps=max wbps=max riops=max wiops=max\n\
             8:16 rbps=max wbps=1048576 riops=max wiops=120\n\
             junk\n",
        );
        assert_eq!(
            io,
            vec![IoLimit {
                device: "8:16".into(),
                rbps: None,
                wbps: Some(1 << 20),
                riops: None,
                wiops: Some(120),
            }]
        );
        let flood = "8:1 wiops=5\n".repeat(MAX_IO_DEVICES * 2);
        assert_eq!(parse_io_max(&flood).len(), MAX_IO_DEVICES);
    }

    #[test]
    fn cpu_stat_parses_throttling() {
        let s = CpuStat::parse(
            "usage_usec 9000000\nuser_usec 1\nsystem_usec 2\n\
             nr_periods 400\nnr_throttled 37\nthrottled_usec 2500000\n",
        );
        assert_eq!(s.usage_usec, 9_000_000);
        assert_eq!(s.nr_periods, Some(400));
        assert_eq!(s.nr_throttled, Some(37));
        assert_eq!(s.throttled_seconds(), 2.5);
        // No cpu controller: no throttling fields.
        let s = CpuStat::parse("usage_usec 5\nuser_usec 3\nsystem_usec 2\n");
        assert_eq!(s.nr_throttled, None);
        assert_eq!(s.throttled_seconds(), 0.0);
    }

    #[test]
    fn memory_use_prefers_the_cgroup_files() {
        assert_eq!(
            parse_psi_avg10("some avg10=12.50 avg60=1.00 avg300=0.00 total=5\nfull avg10=3.00 avg60=0 avg300=0 total=1\n", "some"),
            Some(12.5)
        );
        assert_eq!(parse_psi_avg10("full avg10=3.00 total=1\n", "some"), None);
        assert_eq!(parse_psi_avg10("some avg60=1.0\n", "some"), None);
        let l = Limits {
            dir: Some("/sys/fs/cgroup/s".into()),
            ..Limits::default()
        };
        let both = reader(&[
            ("/sys/fs/cgroup/s/memory.current", "734003200\n"),
            (
                "/sys/fs/cgroup/s/memory.stat",
                "anon 300000000\nfile 400000000\nactive_file 100000000\ninactive_file 300003200\n",
            ),
            (
                "/sys/fs/cgroup/s/memory.pressure",
                "some avg10=7.25 avg60=0 avg300=0 total=9\n",
            ),
            (
                "/proc/pressure/memory",
                "some avg10=99.00 avg60=0 avg300=0 total=9\n",
            ),
        ]);
        assert_eq!(
            l.memory_use(&both),
            MemoryUse {
                current: Some(700 << 20),
                inactive_file: Some(300_003_200),
                psi_some_avg10: Some(7.25)
            }
        );
        assert_eq!(l.memory_use(&both).working_set(), Some(434_000_000));
        assert_eq!(
            parse_inactive_file("active_file 5\ninactive_file_x 3\n"),
            None
        );
        let host_psi = reader(&[(
            "/proc/pressure/memory",
            "some avg10=4.00 avg60=0 avg300=0 total=9\n",
        )]);
        assert_eq!(
            Limits::default().memory_use(host_psi),
            MemoryUse {
                current: None,
                inactive_file: None,
                psi_some_avg10: Some(4.0)
            }
        );
    }

    #[test]
    fn affinity_from_proc_status() {
        let status = "Name:\tstrata-server\nCpus_allowed:\tff\nCpus_allowed_list:\t0-3,6\n";
        assert_eq!(parse_affinity(status), Some(5));
        assert_eq!(parse_affinity("Name:\tx\n"), None);
        assert!(host_cpus() >= 1);
    }

    #[test]
    fn own_dir_and_ancestors() {
        assert_eq!(
            own_dir("0::/system.slice/s.service\n").as_deref(),
            Some("/sys/fs/cgroup/system.slice/s.service")
        );
        assert_eq!(own_dir("0::/\n").as_deref(), Some("/sys/fs/cgroup"));
        assert_eq!(own_dir("4:memory:/x\n"), None);
        assert_eq!(own_dir("0::/../etc\n"), None);
        assert_eq!(
            dirs("/sys/fs/cgroup/a/b"),
            vec!["/sys/fs/cgroup/a/b", "/sys/fs/cgroup/a", "/sys/fs/cgroup"]
        );
        assert_eq!(dirs("/sys/fs/cgroup"), vec!["/sys/fs/cgroup"]);
        let deep = format!("{CGROUP_ROOT}{}", "/x".repeat(100));
        assert_eq!(dirs(&deep).len(), MAX_DEPTH + 1);
    }

    /// A systemd service inside a slice: the slice's quota is tighter than
    /// the service's, the service's memory.high below every memory.max.
    #[test]
    fn limits_take_the_tightest_ancestor() {
        let l = Limits::read_from(
            "0::/strata.slice/strata.service\n",
            reader(&[
                (
                    "/sys/fs/cgroup/strata.slice/strata.service/cpu.max",
                    "800000 100000",
                ),
                ("/sys/fs/cgroup/strata.slice/cpu.max", "350000 100000"),
                (
                    "/sys/fs/cgroup/strata.slice/strata.service/cpuset.cpus.effective",
                    "0-5",
                ),
                ("/sys/fs/cgroup/strata.slice/cpuset.cpus.effective", "0-15"),
                (
                    "/sys/fs/cgroup/strata.slice/strata.service/memory.max",
                    "8589934592",
                ),
                ("/sys/fs/cgroup/strata.slice/memory.max", "4294967296"),
                (
                    "/sys/fs/cgroup/strata.slice/strata.service/memory.high",
                    "3221225472",
                ),
                ("/sys/fs/cgroup/strata.slice/memory.high", "max"),
                (
                    "/sys/fs/cgroup/strata.slice/strata.service/io.max",
                    "8:16 wbps=1048576",
                ),
                ("/sys/fs/cgroup/strata.slice/io.max", "8:0 rbps=5"),
                ("/sys/fs/cgroup/cpu.max", "max 100000"),
                ("/sys/devices/system/cpu/online", "0-31\n"),
            ]),
        );
        assert_eq!(
            l.dir.as_deref(),
            Some("/sys/fs/cgroup/strata.slice/strata.service")
        );
        assert_eq!(l.cpu_quota.unwrap().cpus(), 3.5);
        assert_eq!(l.cpuset_cpus, Some(6));
        assert_eq!(l.online_cpus, Some(32));
        assert_eq!(l.memory_max, Some(4 << 30));
        assert_eq!(l.memory_high, Some(3 << 30));
        assert_eq!(l.memory_limit(), Some((3 << 30, "cgroup memory.high")));
        assert_eq!(l.io_max.len(), 1);
        assert_eq!(l.io_max[0].device, "8:16");
        let st = l
            .cpu_stat(reader(&[(
                "/sys/fs/cgroup/strata.slice/strata.service/cpu.stat",
                "usage_usec 1\nnr_throttled 2\nthrottled_usec 3000000\n",
            )]))
            .unwrap();
        assert_eq!(st.nr_throttled, Some(2));
        assert_eq!(st.throttled_seconds(), 3.0);
    }

    /// A container with a cgroup namespace sees its own cgroup at the
    /// mount point; a container without one sees a path that does not
    /// exist inside it, and the mount point's files apply.
    #[test]
    fn containers_with_and_without_a_namespace() {
        let files = [
            ("/sys/fs/cgroup/cpu.max", "150000 100000"),
            ("/sys/fs/cgroup/memory.max", "536870912"),
        ];
        for cg in ["0::/\n", "0::/docker/0123abcd\n"] {
            let l = Limits::read_from(cg, reader(&files));
            assert_eq!(l.cpu_quota.unwrap().cpus(), 1.5, "{cg}");
            assert_eq!(l.memory_limit(), Some((512 << 20, "cgroup memory.max")));
            assert_eq!(l.memory_high, None);
        }
        assert_eq!(Limits::read_from("", reader(&files)), Limits::default());
        assert_eq!(
            Limits::read_from("0::/\n", reader(&[])).memory_limit(),
            None
        );
    }

    #[test]
    fn plan_rounds_a_fractional_quota_down() {
        let lim = |quota: Option<&str>, cpuset: Option<usize>| Limits {
            cpu_quota: quota.and_then(parse_cpu_max),
            cpuset_cpus: cpuset,
            ..Limits::default()
        };
        let p = plan_cpus(16, &lim(Some("350000 100000"), None));
        assert_eq!((p.effective, p.source), (3, "cgroup cpu.max"));
        assert_eq!(p.capacity(), 3.5);
        let p = plan_cpus(16, &lim(Some("50000 100000"), None));
        assert_eq!((p.effective, p.source), (1, "cgroup cpu.max"));
        assert_eq!(p.capacity(), 0.5);
        let p = plan_cpus(16, &lim(Some("800000 100000"), Some(4)));
        assert_eq!((p.effective, p.source), (4, "cgroup cpuset"));
        assert_eq!(p.capacity(), 4.0);
        let p = plan_cpus(4, &lim(Some("1600000 100000"), None));
        assert_eq!((p.effective, p.source), (4, "host"));
        assert_eq!(p.capacity(), 4.0);
        let p = plan_cpus(8, &lim(None, None));
        assert_eq!((p.effective, p.source), (8, "host"));
        // A cpuset spanning the machine is not a limit; one below the
        // machine's online CPUs is, though the affinity mask equals it.
        let p = plan_cpus(8, &lim(None, Some(8)));
        assert_eq!((p.effective, p.source), (8, "host"));
        let narrowed = Limits {
            online_cpus: Some(16),
            ..lim(None, Some(8))
        };
        let p = plan_cpus(8, &narrowed);
        assert_eq!((p.effective, p.source), (8, "cgroup cpuset"));
        // An affinity mask tighter than the quota binds.
        let p = plan_cpus(1, &lim(Some("150000 100000"), None));
        assert_eq!((p.effective, p.source), (1, "host"));
        assert_eq!(p.capacity(), 1.0);
        let p = plan_cpus(0, &lim(None, Some(0)));
        assert_eq!(p.effective, 1);
    }

    /// Run inside a Linux container with a CPU quota, for example
    /// `docker run --cpus=1.5 ...`: prints the limits and the plan, burns
    /// CPU on more threads than the quota allows, and checks that
    /// `cpu.stat` records throttling. Evidence for ADR-0057.
    #[test]
    #[ignore = "needs a Linux cgroup v2 with a CPU quota"]
    fn live_cgroup_quota_and_throttling() {
        let l = limits();
        let p = cpu_plan();
        println!("limits: {l:?}");
        println!("plan: {p:?} capacity={}", p.capacity());
        let Some(q) = l.cpu_quota else {
            // No quota: the plan is the host (or a narrower cpuset).
            assert_eq!(p.effective, p.host.min(l.cpuset_cpus.unwrap_or(usize::MAX)));
            assert_eq!(p.capacity(), p.effective as f64);
            return;
        };
        assert_eq!(p.effective, q.whole_cpus().min(p.host));
        assert_eq!(p.capacity(), q.cpus().min(p.host as f64));
        let before = cpu_stat().expect("cpu.stat");
        let burners = p.host.max(4);
        let t0 = std::time::Instant::now();
        let hs: Vec<_> = (0..burners)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut x = 0u64;
                    while t0.elapsed() < std::time::Duration::from_secs(2) {
                        x = std::hint::black_box(
                            x.wrapping_mul(6364136223846793005).wrapping_add(1),
                        );
                    }
                    x
                })
            })
            .collect();
        for h in hs {
            let _ = h.join();
        }
        let wall = t0.elapsed().as_secs_f64();
        let after = cpu_stat().expect("cpu.stat");
        println!("cpu.stat before: {before:?}");
        println!("cpu.stat after:  {after:?}");
        let used = (after.usage_usec - before.usage_usec) as f64 / 1e6;
        println!(
            "{burners} burners for {wall:.2} s: {used:.2} CPU-s used ({:.2} CPUs), throttled periods +{}, throttled +{:.2} s",
            used / wall,
            after.nr_throttled.unwrap_or(0) - before.nr_throttled.unwrap_or(0),
            after.throttled_seconds() - before.throttled_seconds()
        );
        if q.cpus() < p.host as f64 {
            // The quota binds: more burners than it allows are throttled.
            assert!(after.nr_throttled > before.nr_throttled);
        }
        // The quota holds: usage over the run stays within one period of
        // slack of quota × wall time.
        let slack = q.cpus() * q.period_us as f64 / 1e6;
        assert!(used <= q.cpus() * wall + slack, "{used} CPU-s in {wall} s");
    }

    /// Run inside a Linux container with a memory limit (`docker run
    /// --memory=512m ...`): page cache from writing and reading a file
    /// raises `memory.current` but hardly the working set; touched heap
    /// memory raises both. Evidence for ADR-0058.
    #[test]
    #[ignore = "needs a Linux cgroup v2 with a memory limit"]
    fn live_working_set_excludes_clean_page_cache() {
        use std::io::{Read, Write};
        const MIB: u64 = 1 << 20;
        let l = limits();
        let (limit, src) = l.memory_limit().expect("a memory limit");
        let show = |what: &str, u: &MemoryUse| {
            println!(
                "{what:>12}: current {:>4} MiB, inactive_file {:>4} MiB, working set {:>4} MiB (limit {} MiB, {src})",
                u.current.unwrap_or(0) / MIB,
                u.inactive_file.unwrap_or(0) / MIB,
                u.working_set().unwrap_or(0) / MIB,
                limit / MIB
            );
        };
        let base = memory_use();
        show("start", &base);
        let path = std::env::temp_dir().join("strata-live-pagecache");
        let chunk = vec![7u8; MIB as usize];
        {
            let mut f = std::fs::File::create(&path).unwrap();
            for _ in 0..160 {
                f.write_all(&chunk).unwrap();
            }
            f.sync_all().unwrap();
        }
        let mut buf = vec![0u8; MIB as usize];
        let mut f = std::fs::File::open(&path).unwrap();
        while f.read(&mut buf).unwrap() > 0 {}
        let files = memory_use();
        show("160 MiB file", &files);
        let heap: Vec<u8> = vec![1u8; 160 * MIB as usize];
        let touched = std::hint::black_box(&heap)
            .iter()
            .step_by(4096)
            .map(|&b| u64::from(b))
            .sum::<u64>();
        let anon = memory_use();
        show("160 MiB heap", &anon);
        let _ = std::fs::remove_file(&path);
        assert_eq!(touched, 160 * MIB / 4096);
        let grew = |a: &MemoryUse, b: &MemoryUse, f: fn(&MemoryUse) -> Option<u64>| {
            f(b).unwrap_or(0).saturating_sub(f(a).unwrap_or(0))
        };
        let current = |u: &MemoryUse| u.current;
        let working = |u: &MemoryUse| u.working_set();
        // The file is charged to the cgroup, but it is clean page cache.
        assert!(grew(&base, &files, current) >= 100 * MIB);
        assert!(grew(&base, &files, working) <= 40 * MIB);
        // Heap memory is working set.
        assert!(grew(&files, &anon, working) >= 140 * MIB);
    }

    #[test]
    fn this_process_has_a_plan() {
        let p = cpu_plan();
        assert!(p.effective >= 1 && p.effective <= p.host);
        assert!(p.capacity() > 0.0);
    }
}
