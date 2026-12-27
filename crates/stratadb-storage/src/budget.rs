//! Read and CPU budgets of compaction and retention, and what maintenance
//! postponed, split and paused (spec STRATA-SYS-01-021, ADR-0071).
//!
//! The write limit ([`crate::throttle`]) paces a rewrite while it writes,
//! holding the manifest lock. These two budgets never sleep under a lock: a
//! rewrite runs at full speed, is charged afterwards for the bytes it read
//! and the CPU time it used, and the next one starts when that is paid; the
//! time the rewrite took counts. So they hold on average, and the unit of work
//! is one rewrite (one merge group: at most `target_segment_bytes` of input).
//!
//! - **Reads.** `merge_max_read_bytes_per_sec`: segment file bytes per second
//!   (0: unlimited).
//! - **CPU.** `merge_max_cpu_percent`: CPU time per wall time in percent of
//!   one CPU (0: unlimited). A rewrite runs on one thread, so 100 changes
//!   nothing. This is the same token bucket, counting nanoseconds.
//! - **Foreground.** The wait ends when a flush is due, foreground work waits
//!   for the manifest lock, or the engine closes. The pass ends too, and what
//!   is owed stays owed.
//! - **Falling behind.** While a tenant has more small segments than one merge
//!   can take, both budgets are suspended and nothing is owed: too many
//!   segments cost every query more than the merges do.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use stratadb_common::ratelimit::{Acquired, Clock, RateLimiter, SystemClock};

/// Bytes read, and CPU time used, that are free after a pause.
pub const READ_BURST: u64 = 4 << 20;
pub const CPU_BURST: Duration = Duration::from_millis(10);

/// The read and CPU budgets of one engine.
#[derive(Debug)]
pub struct MergeBudget {
    read: RateLimiter,
    cpu: RateLimiter,
    cpu_percent: u32,
    suspended: AtomicU64,
}

impl MergeBudget {
    /// `read_rate` in bytes per second, `cpu_percent` of one CPU (0:
    /// unlimited).
    pub fn new(read_rate: u64, cpu_percent: u32) -> Self {
        Self::with_clock(read_rate, cpu_percent, Arc::new(SystemClock))
    }

    pub fn with_clock(read_rate: u64, cpu_percent: u32, clock: Arc<dyn Clock>) -> Self {
        // One percent of a CPU is ten million nanoseconds per second.
        let cpu_rate = u64::from(cpu_percent) * 10_000_000;
        Self {
            read: RateLimiter::with_clock(read_rate, READ_BURST, Arc::clone(&clock)),
            cpu: RateLimiter::with_clock(cpu_rate, CPU_BURST.as_nanos() as u64, clock),
            cpu_percent,
            suspended: AtomicU64::new(0),
        }
    }

    /// Whether there is anything to wait for.
    pub fn is_limited(&self) -> bool {
        self.read.rate() != 0 || self.cpu.rate() != 0
    }

    /// Charge a rewrite that read `bytes` and used `cpu` time.
    pub fn charge(&self, bytes: u64, cpu: Duration) {
        self.read.charge(bytes);
        self.cpu
            .charge(u64::try_from(cpu.as_nanos()).unwrap_or(u64::MAX));
    }

    /// Wait, without holding any lock, until earlier rewrites are paid for.
    /// False when `stop` ended the wait first.
    pub fn wait(&self, stop: &dyn Fn() -> bool) -> bool {
        self.read.pay(stop) == Acquired::Granted && self.cpu.pay(stop) == Acquired::Granted
    }

    /// Merges are behind: go on at once, and owe nothing.
    pub fn suspend(&self) {
        self.read.forgive();
        self.cpu.forgive();
        self.suspended.fetch_add(1, Ordering::Relaxed);
    }
}

/// Counts of maintenance work that did not simply run.
#[derive(Debug, Default)]
pub struct MaintenanceCounters {
    /// Rewrites postponed because the background memory region had no room.
    pub deferred_for_memory: AtomicU64,
    /// Merge groups made smaller to fit the background memory region.
    pub split_for_memory: AtomicU64,
    /// Passes that ended early because a flush was due or foreground work
    /// waited.
    pub paused: AtomicU64,
    /// Retention steps that failed (each is retried).
    pub retention_failures: AtomicU64,
    /// Expired segments dropped without being read.
    pub segments_dropped: AtomicU64,
}

impl MaintenanceCounters {
    pub fn add(counter: &AtomicU64, n: usize) {
        counter.fetch_add(n as u64, Ordering::Relaxed);
    }
}

/// A snapshot for `/metrics`.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize)]
pub struct MaintenanceStats {
    pub deferred_for_memory: u64,
    pub split_for_memory: u64,
    pub paused: u64,
    pub retention_failures: u64,
    pub segments_dropped: u64,
    /// Read budget (0: unlimited), bytes read and time waited for it.
    pub read_rate: u64,
    pub read_bytes: u64,
    pub read_wait_seconds: f64,
    /// CPU budget in percent of one CPU (0: unlimited), CPU time used and
    /// time waited for it.
    pub cpu_percent: u32,
    pub cpu_seconds: f64,
    pub cpu_wait_seconds: f64,
    /// Rewrites that did not wait because merges were behind.
    pub budget_suspended: u64,
}

impl MaintenanceStats {
    pub fn new(b: &MergeBudget, c: &MaintenanceCounters) -> Self {
        let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let (read, cpu) = (b.read.stats(), b.cpu.stats());
        Self {
            deferred_for_memory: n(&c.deferred_for_memory),
            split_for_memory: n(&c.split_for_memory),
            paused: n(&c.paused),
            retention_failures: n(&c.retention_failures),
            segments_dropped: n(&c.segments_dropped),
            read_rate: read.rate,
            read_bytes: read.bytes,
            read_wait_seconds: read.wait_ns as f64 / 1e9,
            cpu_percent: b.cpu_percent,
            cpu_seconds: cpu.bytes as f64 / 1e9,
            cpu_wait_seconds: cpu.wait_ns as f64 / 1e9,
            budget_suspended: n(&b.suspended),
        }
    }

    /// `(name, kind, help, value)` of every series, for `/metrics`.
    pub fn series(&self) -> [(&'static str, &'static str, &'static str, f64); 12] {
        [
            (
                "maintenance_deferred_memory_total",
                "counter",
                "Merges and retention rewrites postponed because the background memory region had no room.",
                self.deferred_for_memory as f64,
            ),
            (
                "maintenance_split_memory_total",
                "counter",
                "Merge groups made smaller to fit the background memory region.",
                self.split_for_memory as f64,
            ),
            (
                "maintenance_paused_total",
                "counter",
                "Compaction and retention passes that ended early because a flush was due or foreground work waited.",
                self.paused as f64,
            ),
            (
                "retention_failures_total",
                "counter",
                "Retention rewrites that failed; other tenants went on and each is retried.",
                self.retention_failures as f64,
            ),
            (
                "retention_segments_dropped_total",
                "counter",
                "Expired segments dropped without being read.",
                self.segments_dropped as f64,
            ),
            (
                "merge_read_rate_bytes",
                "gauge",
                "Read budget of compaction and retention in bytes per second (0 = unlimited).",
                self.read_rate as f64,
            ),
            (
                "merge_read_bytes_total",
                "counter",
                "Segment bytes read by compaction and retention.",
                self.read_bytes as f64,
            ),
            (
                "merge_read_wait_seconds_total",
                "counter",
                "Time compaction and retention waited for the read budget.",
                self.read_wait_seconds,
            ),
            (
                "merge_cpu_limit_percent",
                "gauge",
                "CPU budget of compaction and retention in percent of one CPU (0 = unlimited).",
                f64::from(self.cpu_percent),
            ),
            (
                "merge_cpu_seconds_total",
                "counter",
                "CPU time used by compaction and retention.",
                self.cpu_seconds,
            ),
            (
                "merge_cpu_wait_seconds_total",
                "counter",
                "Time compaction and retention waited for the CPU budget.",
                self.cpu_wait_seconds,
            ),
            (
                "merge_budget_suspended_total",
                "counter",
                "Rewrites that ignored the read and CPU budgets because merges were behind.",
                self.budget_suspended as f64,
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stratadb_common::ratelimit::ManualClock;

    const MIB: u64 = 1 << 20;
    fn never() -> bool {
        false
    }

    fn budget(read: u64, cpu: u32) -> (Arc<ManualClock>, MergeBudget) {
        let clock = Arc::new(ManualClock::default());
        let c: Arc<dyn Clock> = clock.clone();
        (clock, MergeBudget::with_clock(read, cpu, c))
    }

    /// Rewrites of `bytes` and `cpu` one after the other, each of which takes
    /// its CPU time: how long `n` of them take.
    fn run(clock: &ManualClock, b: &MergeBudget, n: u32, bytes: u64, cpu: Duration) -> f64 {
        let from = clock.elapsed();
        for _ in 0..n {
            assert!(b.wait(&never));
            clock.advance(cpu);
            b.charge(bytes, cpu);
        }
        assert!(b.wait(&never));
        (clock.elapsed() - from).as_secs_f64()
    }

    #[test]
    fn unlimited_never_waits() {
        let (clock, b) = budget(0, 0);
        assert!(!b.is_limited());
        let t = run(&clock, &b, 10, 100 * MIB, Duration::from_secs(1));
        assert!((t - 10.0).abs() < 1e-6, "{t}");
    }

    #[test]
    fn each_budget_holds_on_average() {
        // 64 MiB per rewrite at 32 MiB/s: two seconds each.
        let (clock, b) = budget(32 * MIB, 0);
        let t = run(&clock, &b, 10, 64 * MIB, Duration::from_millis(500));
        assert!((19.8..=20.0).contains(&t), "{t}");
        // One second of CPU at 25% of a CPU: four seconds each.
        let (clock, b) = budget(0, 25);
        let t = run(&clock, &b, 10, 64 * MIB, Duration::from_secs(1));
        assert!((39.5..=40.0).contains(&t), "{t}");
        // Both: the tighter one decides.
        let (clock, b) = budget(32 * MIB, 25);
        let t = run(&clock, &b, 10, 64 * MIB, Duration::from_secs(1));
        assert!((39.5..=40.1).contains(&t), "{t}");
        // A whole CPU is no limit for one thread.
        let (clock, b) = budget(0, 100);
        let t = run(&clock, &b, 10, 0, Duration::from_secs(1));
        assert!((t - 10.0).abs() < 1e-6, "{t}");
    }

    #[test]
    fn an_interrupted_wait_leaves_the_debt_and_a_backlog_clears_it() {
        let (clock, b) = budget(MIB, 0);
        b.charge(14 * MIB, Duration::ZERO);
        assert!(!b.wait(&|| true), "a flush is due");
        assert_eq!(clock.elapsed(), Duration::ZERO);
        clock.advance(Duration::from_secs(9));
        assert!(b.wait(&never));
        let t = clock.elapsed().as_secs_f64();
        assert!((t - 10.0).abs() < 0.01, "10 MiB beyond the burst: {t}");
        b.charge(1000 * MIB, Duration::from_secs(100));
        b.suspend();
        assert!(b.wait(&never));
        assert!((clock.elapsed().as_secs_f64() - t).abs() < 1e-6);
        let s = MaintenanceStats::new(&b, &MaintenanceCounters::default());
        assert_eq!((s.budget_suspended, s.read_bytes), (1, 1014 * MIB));
        assert!((s.cpu_seconds - 100.0).abs() < 1e-6);
    }

    #[test]
    fn series_have_distinct_names() {
        let s = MaintenanceStats::default().series();
        let names: std::collections::BTreeSet<_> = s.iter().map(|x| x.0).collect();
        assert_eq!(names.len(), s.len());
    }
}
