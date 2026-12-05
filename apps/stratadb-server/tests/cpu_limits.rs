//! The CPU plan and cgroup throttling as the server reports them
//! (STRATA-SYS-02-027/028), from fixture cgroup files.

use std::collections::HashMap;

use stratadb_common::cgroup::{plan_cpus, CpuStat, Limits};
use stratadb_server::{cpu_limits_json, render_cpu_limits, ThreadPlan};

fn fixture() -> Limits {
    let files: HashMap<&str, &str> = [
        ("/sys/fs/cgroup/strata.slice/cpu.max", "350000 100000\n"),
        (
            "/sys/fs/cgroup/strata.slice/cpuset.cpus.effective",
            "0-15\n",
        ),
        ("/sys/fs/cgroup/strata.slice/memory.max", "4294967296\n"),
        ("/sys/fs/cgroup/strata.slice/memory.high", "3221225472\n"),
        (
            "/sys/fs/cgroup/strata.slice/io.max",
            "8:16 rbps=max wbps=1048576 riops=max wiops=120\n",
        ),
    ]
    .into_iter()
    .collect();
    Limits::read_from("0::/strata.slice\n", |p| {
        files.get(p).map(|s| (*s).to_owned())
    })
}

/// 3.5 CPUs on a 16-CPU host: pools are sized to 3, the budget to
/// 2 × 3 + 32, and the throttling counters are exported.
#[test]
fn a_fractional_quota_sizes_pools_and_exports_throttling() {
    let limits = fixture();
    let plan = plan_cpus(16, &limits);
    assert_eq!((plan.effective, plan.source), (3, "cgroup cpu.max"));
    assert_eq!(plan.capacity(), 3.5);

    let threads = ThreadPlan::for_cpus(plan.effective, None, None, None, 64, 64).unwrap();
    assert_eq!((threads.cpus, threads.net, threads.scan), (3, 3, 3));
    assert_eq!(threads.budget, 2 * 3 + 32);
    assert!(threads.total() <= threads.budget);

    let stat = CpuStat::parse(
        "usage_usec 90000000\nuser_usec 80000000\nsystem_usec 10000000\n\
         nr_periods 1200\nnr_throttled 75\nthrottled_usec 4250000\n",
    );
    let mut out = String::new();
    render_cpu_limits(&mut out, &plan, Some(&stat));
    for line in [
        "strata_cpu_logical 16\n",
        "strata_cpu_effective{source=\"cgroup cpu.max\"} 3\n",
        "strata_cgroup_cpu_quota 3.5\n",
        "# TYPE strata_cgroup_cpu_throttled_seconds_total counter\n",
        "strata_cgroup_cpu_throttled_seconds_total 4.25\n",
        "strata_cgroup_cpu_throttled_periods_total 75\n",
        "strata_cgroup_cpu_periods_total 1200\n",
    ] {
        assert!(out.contains(line), "missing {line:?} in\n{out}");
    }

    let v = cpu_limits_json(&plan, &limits, Some(&stat));
    assert_eq!(v["effective"], 3);
    assert_eq!(v["host"], 16);
    assert_eq!(v["capacity"], 3.5);
    assert_eq!(v["source"], "cgroup cpu.max");
    assert_eq!(v["cgroup"]["dir"], "/sys/fs/cgroup/strata.slice");
    assert_eq!(v["cgroup"]["cpu_quota"], 3.5);
    assert_eq!(v["cgroup"]["cpuset_cpus"], 16);
    assert_eq!(v["cgroup"]["memory_high"], 3_u64 << 30);
    assert_eq!(v["cgroup"]["io_max"][0]["device"], "8:16");
    assert_eq!(v["cgroup"]["io_max"][0]["wiops"], 120);
    assert!(v["cgroup"]["io_max"][0]["rbps"].is_null());
    assert_eq!(v["throttling"]["nr_throttled"], 75);
    assert_eq!(v["throttling"]["throttled_seconds"], 4.25);
}

/// Without a cgroup (macOS, cgroup v1) only the host series appear.
#[test]
fn no_cgroup_reports_the_host_only() {
    let limits = Limits::default();
    let plan = plan_cpus(8, &limits);
    assert_eq!((plan.effective, plan.source), (8, "host"));
    let mut out = String::new();
    render_cpu_limits(&mut out, &plan, None);
    assert!(out.contains("strata_cpu_effective{source=\"host\"} 8\n"));
    assert!(!out.contains("strata_cgroup_"), "{out}");
    let v = cpu_limits_json(&plan, &limits, None);
    assert!(v["cgroup"]["dir"].is_null());
    assert!(v["throttling"].is_null());
    // A cpu.stat without the cpu controller has no throttling fields.
    let mut out = String::new();
    render_cpu_limits(&mut out, &plan, Some(&CpuStat::parse("usage_usec 5\n")));
    assert!(!out.contains("throttled"), "{out}");
}
