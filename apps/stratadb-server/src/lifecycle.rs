//! Server, table and device lifecycles (spec IX.22.6–IX.22.8,
//! STRATA-ARCH-22-006/007/008), exported as `strata_state_*`.
//!
//! - **Server:** `STARTING → RECOVERING` (config loaded) `→ WARMING` (engine
//!   open: WAL replayed, catalog loaded) `→ READY` (listener bound) `↔ DEGRADED`
//!   (device degraded or failed, or table read-only) `→ DRAINING` (SIGTERM)
//!   `→ STOPPED` (engine closed).
//! - **Table** `logs`: `CREATING → ACTIVE` once the engine is open, and
//!   `ACTIVE ↔ READ_ONLY` while the engine is failed (WAL or manifest I/O) or
//!   disk space is below the reserve.
//! - **Device** (the data directory's device): a [`DeviceMonitor`] over the
//!   WAL fsync latency histogram. See its docs for the thresholds.
//!
//! [`Lifecycle::tick`] re-evaluates the conditions; the server calls it every
//! 10 s from a blocking task (it reads disk space).

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use stratadb_common::metrics::HistogramSnapshot;
use stratadb_common::state::{
    self, ConnectionState, DeviceState, InsertState, MergeState, QueryState, ServerState,
    TableState, Tracker, WalSegmentState,
};
use stratadb_storage::Engine;

/// Thresholds of the device health monitor.
#[derive(Debug, Clone, Copy)]
pub struct DeviceThresholds {
    /// fsyncs needed before the baseline p99 is trusted (`UNKNOWN → HEALTHY`).
    pub baseline_samples: u64,
    /// fsyncs a window needs before its p99 counts as evidence.
    pub window_samples: u64,
    /// A window is slow when its fsync p99 exceeds `factor ×` the baseline.
    pub factor: f64,
    /// Reads are slow when their window p99 exceeds `read_factor ×` the
    /// read baseline (spec STRATA-SYS-04-024: 10×).
    pub read_factor: f64,
    /// The read baseline is never taken below this: page-cache hits make a
    /// read p99 of microseconds, against which any cold read would look
    /// slow (the default 1 ms makes 10 ms the degraded threshold).
    pub read_baseline_floor: f64,
    /// Reads a window needs before its p99 counts as evidence.
    pub read_window_samples: u64,
    /// Slow windows for this long: `HEALTHY → DEGRADED` (spec: 30 s).
    pub degrade_after: Duration,
    /// No slow window for this long: `DEGRADED → HEALTHY` (spec: 5 min).
    pub recover_after: Duration,
}

impl Default for DeviceThresholds {
    fn default() -> Self {
        Self {
            baseline_samples: 64,
            window_samples: 16,
            factor: 4.0,
            read_factor: 10.0,
            read_baseline_floor: 0.001,
            read_window_samples: 64,
            degrade_after: Duration::from_secs(30),
            recover_after: Duration::from_secs(300),
        }
    }
}

/// One latency signal: a baseline p99 and the current run of slow or
/// normal windows.
#[derive(Debug)]
struct Signal {
    factor: f64,
    floor: f64,
    window_samples: u64,
    last: Option<HistogramSnapshot>,
    baseline: Option<f64>,
    slow_since: Option<Instant>,
    normal_since: Option<Instant>,
    /// The last window's p99 (seconds), when it carried evidence.
    last_p99: Option<f64>,
}

impl Signal {
    fn new(factor: f64, floor: f64, window_samples: u64) -> Self {
        Self {
            factor,
            floor,
            window_samples,
            last: None,
            baseline: None,
            slow_since: None,
            normal_since: None,
            last_p99: None,
        }
    }

    /// Take the cumulative histogram; set the baseline once `baseline_samples`
    /// are in; then classify the window. `learn` lets a normal window move
    /// the baseline (only while the device is healthy).
    fn observe(
        &mut self,
        now: Instant,
        cum: &HistogramSnapshot,
        baseline_samples: u64,
        learn: bool,
    ) {
        let window = diff(cum, self.last.as_ref());
        self.last = Some(cum.clone());
        let Some(base) = self.baseline else {
            if cum.count >= baseline_samples {
                self.baseline = p99(cum).map(|b| b.max(self.floor));
            }
            return;
        };
        if window.count < self.window_samples {
            // No evidence: an idle device counts as normal.
            self.last_p99 = None;
            self.slow_since = None;
            self.normal_since.get_or_insert(now);
            return;
        }
        let wp = p99(&window).unwrap_or(0.0);
        self.last_p99 = Some(wp);
        if wp > self.factor * base {
            self.normal_since = None;
            self.slow_since.get_or_insert(now);
        } else {
            self.slow_since = None;
            self.normal_since.get_or_insert(now);
            if learn {
                self.baseline = Some((base + (wp - base) / 8.0).max(self.floor));
            }
        }
    }

    fn slow_for(&self, now: Instant, d: Duration) -> bool {
        self.slow_since.is_some_and(|t| now.duration_since(t) >= d)
    }

    fn normal_for(&self, now: Instant, d: Duration) -> bool {
        // A signal without a baseline yet has no say.
        self.baseline.is_none()
            || self
                .normal_since
                .is_some_and(|t| now.duration_since(t) >= d)
    }
}

/// Device health from storage latency (spec IX.22.8, STRATA-SYS-04-024).
///
/// Two signals, each with its own baseline:
/// - **WAL fsync p99** (required): the baseline is the p99 of the first
///   `baseline_samples` fsyncs; `UNKNOWN → HEALTHY` once it is known.
/// - **Data-device read p99** (optional, from the I/O engine's per-device
///   histograms, STRATA-SYS-04-023): its baseline is taken the same way,
///   but never below `read_baseline_floor`.
///
/// Baselines follow healthy windows slowly (EWMA, weight 1/8) so a device
/// that is gradually busier is not called degraded. Each tick's window is
/// the difference of two histogram snapshots; windows with too few samples
/// carry no evidence either way.
/// - **Degrading:** if either signal is slow (its window p99 above its
///   factor × baseline) for `degrade_after`, the device is `DEGRADED`.
/// - **Recovering:** once every signal has been normal for
///   `recover_after`, it is `HEALTHY` again.
/// - **Failure:** an I/O failure (the engine is fail-stopped) moves a known
///   device to `FAILED`, which only an operator clears (a restart starts
///   `UNKNOWN`).
///
/// p99 values are histogram bucket upper bounds, so a factor should be at
/// least the bucket ratio (the WAL buckets are ~2–2.5× apart, the read
/// buckets 2–2.5×).
#[derive(Debug)]
pub struct DeviceMonitor {
    th: DeviceThresholds,
    life: Tracker<DeviceState>,
    fsync: Signal,
    read: Signal,
    /// Which signal degraded the device (for logs and status).
    reason: Option<&'static str>,
}

fn diff(now: &HistogramSnapshot, before: Option<&HistogramSnapshot>) -> HistogramSnapshot {
    let mut w = now.clone();
    if let Some(b) = before {
        for (x, y) in w.buckets.iter_mut().zip(&b.buckets) {
            *x = x.saturating_sub(*y);
        }
        w.count = w.count.saturating_sub(b.count);
        w.sum = (w.sum - b.sum).max(0.0);
    }
    w
}

/// p99 as a finite bucket bound (`+Inf` maps to the largest finite bound).
fn p99(h: &HistogramSnapshot) -> Option<f64> {
    let q = h.quantile_upper_bound(0.99)?;
    Some(if q.is_finite() {
        q
    } else {
        h.bounds.last().copied().unwrap_or(f64::MAX) * 2.0
    })
}

impl DeviceMonitor {
    pub fn new(th: DeviceThresholds) -> Self {
        Self {
            th,
            life: Tracker::new(DeviceState::Unknown),
            fsync: Signal::new(th.factor, 0.0, th.window_samples),
            read: Signal::new(
                th.read_factor,
                th.read_baseline_floor,
                th.read_window_samples,
            ),
            reason: None,
        }
    }

    pub fn state(&self) -> DeviceState {
        self.life.state()
    }

    /// Baseline fsync p99 in seconds, once measured.
    pub fn baseline(&self) -> Option<f64> {
        self.fsync.baseline
    }

    /// Baseline read p99 in seconds, once measured.
    pub fn read_baseline(&self) -> Option<f64> {
        self.read.baseline
    }

    /// The last window's read p99, when it carried evidence.
    pub fn read_p99(&self) -> Option<f64> {
        self.read.last_p99
    }

    /// Which latency degraded the device (`"fsync"` or `"read"`).
    pub fn reason(&self) -> Option<&'static str> {
        self.reason
    }

    /// Feed the cumulative fsync histogram and whether the engine has failed
    /// with an I/O error. Returns the state after the observation.
    pub fn observe(
        &mut self,
        now: Instant,
        fsync: &HistogramSnapshot,
        io_failed: bool,
    ) -> DeviceState {
        self.observe_with_reads(now, fsync, None, io_failed)
    }

    /// Like [`observe`](Self::observe), with the data device's cumulative
    /// read-latency histogram as a second signal.
    pub fn observe_with_reads(
        &mut self,
        now: Instant,
        fsync: &HistogramSnapshot,
        reads: Option<&HistogramSnapshot>,
        io_failed: bool,
    ) -> DeviceState {
        let learn = self.state() == DeviceState::Healthy;
        self.fsync
            .observe(now, fsync, self.th.baseline_samples, learn);
        if let Some(r) = reads {
            self.read.observe(now, r, self.th.baseline_samples, learn);
        }
        if io_failed {
            if matches!(self.state(), DeviceState::Healthy | DeviceState::Degraded) {
                self.life.to(DeviceState::Failed, "storage I/O failure");
                tracing::error!(component = "device", "device FAILED: storage I/O failure");
            }
            return self.state();
        }
        match self.state() {
            DeviceState::Unknown => {
                if self.fsync.baseline.is_some() {
                    self.life
                        .to(DeviceState::Healthy, "baseline latency measured");
                    tracing::info!(
                        component = "device",
                        baseline_p99_s = self.fsync.baseline,
                        "device HEALTHY: fsync baseline measured"
                    );
                }
                self.state()
            }
            DeviceState::Healthy | DeviceState::Degraded => self.settle(now),
            DeviceState::Failed => self.state(),
        }
    }

    fn settle(&mut self, now: Instant) -> DeviceState {
        let d = self.th.degrade_after;
        match self.state() {
            DeviceState::Healthy => {
                let why = if self.fsync.slow_for(now, d) {
                    Some((
                        "fsync",
                        "fsync p99 above factor × baseline",
                        self.th.factor,
                        self.fsync.baseline,
                    ))
                } else if self.read.slow_for(now, d) {
                    Some((
                        "read",
                        "read p99 above 10× baseline",
                        self.th.read_factor,
                        self.read.baseline,
                    ))
                } else {
                    None
                };
                if let Some((sig, note, factor, base)) = why {
                    self.reason = Some(sig);
                    self.life.to(DeviceState::Degraded, note);
                    tracing::warn!(
                        component = "device",
                        signal = sig,
                        baseline_p99_s = base,
                        "device DEGRADED: {sig} p99 above {factor}× baseline for {d:?}"
                    );
                }
            }
            DeviceState::Degraded
                if self.fsync.normal_for(now, self.th.recover_after)
                    && self.read.normal_for(now, self.th.recover_after) =>
            {
                self.reason = None;
                self.life.to(DeviceState::Healthy, "latency normal");
                tracing::info!(component = "device", "device HEALTHY again");
            }
            _ => {}
        }
        self.state()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding a tracker leaves it consistent (moves are single
    // assignments), so poisoning is ignored.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The process-level lifecycles: one server, the `logs` table, one device.
#[derive(Debug)]
pub struct Lifecycle {
    /// Last warning about retained obsolete bytes (rate limit).
    retained_warned: Mutex<Option<Instant>>,
    server: Mutex<Tracker<ServerState>>,
    table: Mutex<Option<Tracker<TableState>>>,
    device: Mutex<DeviceMonitor>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self::new(DeviceThresholds::default())
    }
}

impl Lifecycle {
    /// The server is `STARTING`. Also makes every machine's series appear in
    /// `/metrics` before its first entity.
    pub fn new(th: DeviceThresholds) -> Self {
        state::touch::<QueryState>();
        state::touch::<InsertState>();
        state::touch::<WalSegmentState>();
        state::touch::<MergeState>();
        state::touch::<ConnectionState>();
        state::touch::<TableState>();
        Self {
            retained_warned: Mutex::new(None),
            server: Mutex::new(Tracker::new(ServerState::Starting)),
            table: Mutex::new(None),
            device: Mutex::new(DeviceMonitor::new(th)),
        }
    }

    pub fn server(&self) -> ServerState {
        lock(&self.server).state()
    }

    pub fn table(&self) -> Option<TableState> {
        lock(&self.table).as_ref().map(Tracker::state)
    }

    pub fn device(&self) -> DeviceState {
        lock(&self.device).state()
    }

    /// The device state and, when degraded, which latency caused it
    /// (`"fsync"` or `"read"`), with the baselines (seconds).
    pub fn device_health(&self) -> serde_json::Value {
        use stratadb_common::state::State as _;
        let m = lock(&self.device);
        serde_json::json!({
            "state": m.state().name(),
            "reason": m.reason(),
            "fsync_baseline_p99_s": m.baseline(),
            "read_baseline_p99_s": m.read_baseline(),
        })
    }

    /// Configuration loaded; opening the engine (WAL replay) next.
    pub fn recovering(&self) {
        lock(&self.server).to(ServerState::Recovering, "config loaded");
    }

    /// The engine is open: the table's metadata is published.
    pub fn warming(&self) {
        lock(&self.server).to(ServerState::Warming, "WAL replayed, catalog loaded");
        let mut t = Tracker::new(TableState::Creating);
        t.to(TableState::Active, "metadata published");
        *lock(&self.table) = Some(t);
    }

    /// Serving: the listener is bound.
    pub fn ready(&self) {
        lock(&self.server).to(ServerState::Ready, "listener bound");
    }

    /// SIGTERM. The spec has no `DEGRADED → DRAINING` edge, so a degraded
    /// server stops from `DEGRADED` (its time there is still recorded).
    pub fn draining(&self) {
        let mut s = lock(&self.server);
        if s.state() == ServerState::Ready {
            s.to(ServerState::Draining, "SIGTERM");
        }
    }

    /// Queries finished and memtables flushed (the engine is closed).
    pub fn stopped(&self) {
        let mut s = lock(&self.server);
        if s.state() == ServerState::Draining {
            s.to(ServerState::Stopped, "drained");
        }
    }

    /// Re-evaluate device, table and server health.
    pub fn tick(&self, engine: &Engine, now: Instant) {
        // Retained obsolete segments above 10% of the disk (spec
        // STRATA-SYS-17-005): warn, at most every 5 minutes, naming the
        // oldest holders.
        let snaps = engine.snapshots();
        if snaps.warn {
            let mut last = lock(&self.retained_warned);
            if last.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(300)) {
                let holders: Vec<String> = snaps
                    .open
                    .iter()
                    .filter(|s| s.obsolete_segments_pinned > 0)
                    .take(5)
                    .map(|s| format!("{}({} ms)", s.holder.as_deref().unwrap_or("?"), s.age_ms))
                    .collect();
                tracing::warn!(
                    component = "storage",
                    retained_bytes = snaps.obsolete_bytes,
                    ratio = snaps.obsolete_ratio,
                    holders = ?holders,
                    "replaced segments retained on disk exceed 10% of the volume; long-running queries pin them (GET /api/v1/admin/snapshots)"
                );
                *last = Some(now);
            }
        }
        let failed = engine.failure();
        let fsync = engine.stats().wal_metrics.sync_seconds;
        // Read latency of the data directory's device (STRATA-SYS-04-024).
        let reads = engine.data_device().and_then(|dev| {
            engine
                .io_device_stats()
                .into_iter()
                .find(|d| d.dev == dev)
                .map(|d| d.read)
        });
        let device =
            lock(&self.device).observe_with_reads(now, &fsync, reads.as_ref(), failed.is_some());
        let read_only = failed.is_some() || engine.disk_below_reserve();
        let table_ro = {
            let mut g = lock(&self.table);
            if let Some(t) = g.as_mut() {
                match (t.state(), read_only) {
                    (TableState::Active, true) => {
                        let why = match &failed {
                            Some(f) => format!("engine failed: {f}"),
                            None => "disk space below the reserve".to_owned(),
                        };
                        tracing::warn!(component = "server", reason = %why, "table logs READ_ONLY");
                        t.to(TableState::ReadOnly, &why);
                    }
                    (TableState::ReadOnly, false) => {
                        tracing::info!(component = "server", "table logs ACTIVE again");
                        t.to(TableState::Active, "condition cleared");
                    }
                    _ => {}
                }
            }
            g.as_ref()
                .is_some_and(|t| t.state() == TableState::ReadOnly)
        };
        let degraded = table_ro || matches!(device, DeviceState::Degraded | DeviceState::Failed);
        let mut s = lock(&self.server);
        match (s.state(), degraded) {
            (ServerState::Ready, true) => {
                tracing::warn!(component = "server", "server DEGRADED");
                s.to(ServerState::Degraded, "device degraded or table read-only");
            }
            (ServerState::Degraded, false) => {
                tracing::info!(component = "server", "server READY again");
                s.to(ServerState::Ready, "condition cleared");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use stratadb_common::metrics::Histogram;

    const B: &[f64] = &[
        0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.1,
    ];

    #[test]
    fn device_degrades_after_sustained_slow_windows_and_recovers() {
        let h = Histogram::new(B);
        let mut m = DeviceMonitor::new(DeviceThresholds::default());
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let feed = |n: usize, v: f64| (0..n).for_each(|_| h.observe(v));
        assert_eq!(m.observe(at(0), &h.snapshot(), false), DeviceState::Unknown);
        feed(100, 0.0004);
        assert_eq!(
            m.observe(at(10), &h.snapshot(), false),
            DeviceState::Healthy
        );
        assert_eq!(m.baseline(), Some(0.0005));
        // Slow (25 ms vs 0.5 ms) but not for 30 s yet.
        feed(50, 0.02);
        assert_eq!(
            m.observe(at(20), &h.snapshot(), false),
            DeviceState::Healthy
        );
        // One normal window resets the clock.
        feed(50, 0.0004);
        assert_eq!(
            m.observe(at(30), &h.snapshot(), false),
            DeviceState::Healthy
        );
        for (i, s) in [40, 50, 60].into_iter().enumerate() {
            feed(50, 0.02);
            let st = m.observe(at(s), &h.snapshot(), false);
            assert_eq!(st, DeviceState::Healthy, "window {i}");
        }
        feed(50, 0.02);
        assert_eq!(
            m.observe(at(70), &h.snapshot(), false),
            DeviceState::Degraded
        );
        // Too-small windows are no evidence; normal latency for 5 min recovers.
        feed(50, 0.0004);
        assert_eq!(
            m.observe(at(80), &h.snapshot(), false),
            DeviceState::Degraded
        );
        feed(3, 0.02);
        assert_eq!(
            m.observe(at(200), &h.snapshot(), false),
            DeviceState::Degraded
        );
        feed(50, 0.0004);
        assert_eq!(
            m.observe(at(380), &h.snapshot(), false),
            DeviceState::Healthy
        );
        // I/O failure.
        assert_eq!(m.observe(at(390), &h.snapshot(), true), DeviceState::Failed);
        feed(100, 0.0004);
        assert_eq!(
            m.observe(at(400), &h.snapshot(), false),
            DeviceState::Failed
        );
    }

    /// STRATA-SYS-04-024: data-device reads slower than 10× their baseline
    /// for 30 s degrade the device; page-cache-fast reads cannot set a
    /// microsecond baseline (the 1 ms floor), so ordinary cold reads do not.
    #[test]
    fn slow_reads_degrade_the_device_and_cache_hits_do_not_set_the_bar() {
        let mut m = DeviceMonitor::new(DeviceThresholds::default());
        let fsync = Histogram::latency();
        let reads = Histogram::stage();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let feed = |h: &Histogram, n: usize, v: f64| (0..n).for_each(|_| h.observe(v));
        let tick = |m: &mut DeviceMonitor, s: u64| {
            m.observe_with_reads(at(s), &fsync.snapshot(), Some(&reads.snapshot()), false)
        };
        // Baselines: fsync 0.5 ms; reads at 20 µs (page cache) → floored to 1 ms.
        feed(&fsync, 64, 0.0005);
        feed(&reads, 64, 0.000_02);
        assert_eq!(tick(&mut m, 0), DeviceState::Healthy);
        assert_eq!(m.read_baseline(), Some(0.001));
        // Cold reads at 5 ms are within 10 × 1 ms: healthy for minutes.
        for s in (10..200).step_by(10) {
            feed(&reads, 100, 0.005);
            assert_eq!(tick(&mut m, s), DeviceState::Healthy, "at {s} s");
        }
        // Too few reads in a window carry no evidence.
        feed(&reads, 10, 1.0);
        assert_eq!(tick(&mut m, 210), DeviceState::Healthy);
        // Reads at 50 ms (> 10 × baseline) for 30 s: DEGRADED, by reads.
        let mut s = 220;
        while m.state() == DeviceState::Healthy {
            feed(&reads, 100, 0.05);
            tick(&mut m, s);
            assert!(s <= 260, "degraded within 30 s of slow windows");
            s += 10;
        }
        assert_eq!(m.state(), DeviceState::Degraded);
        assert_eq!(m.reason(), Some("read"));
        assert!(m.read_p99().unwrap() >= 0.05);
        // Normal again for 5 minutes: HEALTHY, reason cleared.
        let start = s;
        while m.state() == DeviceState::Degraded {
            feed(&reads, 100, 0.002);
            tick(&mut m, s);
            assert!(s <= start + 320, "recovered after 5 min of normal windows");
            s += 10;
        }
        assert!(s - start >= 300);
        assert_eq!(m.state(), DeviceState::Healthy);
        assert_eq!(m.reason(), None);
        // Without read samples (no per-device stats) the monitor is the
        // fsync-only monitor.
        let mut f = DeviceMonitor::new(DeviceThresholds::default());
        assert_eq!(
            f.observe(at(0), &fsync.snapshot(), false),
            DeviceState::Healthy
        );
        assert_eq!(f.read_baseline(), None);
    }

    #[test]
    fn unknown_device_needs_a_baseline_and_cannot_fail() {
        let h = Histogram::new(B);
        let mut m = DeviceMonitor::new(DeviceThresholds::default());
        (0..10).for_each(|_| h.observe(0.001));
        let t = Instant::now();
        assert_eq!(m.observe(t, &h.snapshot(), false), DeviceState::Unknown);
        // The spec has no UNKNOWN → FAILED edge.
        assert_eq!(m.observe(t, &h.snapshot(), true), DeviceState::Unknown);
        assert_eq!(m.baseline(), None);
    }
}
