//! Compaction write throttling (spec STRATA-SYS-04-022, 01-021; ADR-0059).
//!
//! Background rewrites (compaction, retention, upgrades, index rebuilds)
//! write their output segment through a token bucket, so they leave device
//! bandwidth to foreground work: WAL fsyncs, flushes and query reads.
//! Flushes are never throttled.
//!
//! - **Rate.** `merge_max_write_bytes_per_sec`: a fixed rate, 0 for
//!   unlimited, or (the default) automatic. The automatic rate is 50% of
//!   the device write bandwidth measured from unthrottled segment writes
//!   (flushes): the median of the last [`SAMPLES`] writes of at least
//!   [`MEASURE_MIN_BYTES`], timed write plus fsync. Before the first
//!   measurement it is [`DEFAULT_RATE`]; it is never below [`MIN_RATE`].
//! - **Boost.** The server raises the rate ([`MergeThrottle::set_boost`])
//!   while foreground load is low (no queries running or queued, and no
//!   ingest in the last interval), by [`IDLE_BOOST`].
//! - **Bypass.** A throttled write stops waiting when an automatic flush is
//!   due (it runs on the thread that is busy with the rewrite), when a flush
//!   or other caller waits for the manifest lock that the rewrite holds, or
//!   when the engine closes. The rest of the file is written at full speed,
//!   so pacing never delays a flush or shutdown; the rewrite itself still
//!   does, for as long as an unthrottled one would.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use stratadb_common::ratelimit::{RateLimiter, RateLimiterStats};

const MIB: u64 = 1 << 20;

/// Automatic rate before any measurement.
pub const DEFAULT_RATE: u64 = 64 * MIB;
/// Lowest automatic rate.
pub const MIN_RATE: u64 = 8 * MIB;
/// Bytes saved up while idle.
pub const BURST: u64 = 4 * MIB;
/// Writes smaller than this are latency-bound and not measured.
pub const MEASURE_MIN_BYTES: u64 = 4 * MIB;
/// Measurements kept (median).
pub const SAMPLES: usize = 15;
/// Rate multiplier while foreground load is low.
pub const IDLE_BOOST: f64 = 4.0;

/// Why a throttled write stopped waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bypass {
    /// A flush is due, or a caller waits for the manifest lock.
    ForegroundWaiting,
    Closing,
}

/// A snapshot of the throttle (metrics, admin endpoint).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize)]
pub struct MergeThrottleStats {
    /// `None`: automatic; `Some(0)`: unlimited.
    pub configured: Option<u64>,
    /// The rate before the boost (0 = unlimited).
    pub base_rate: u64,
    pub boost: f64,
    /// The rate in force (0 = unlimited).
    pub rate: u64,
    /// Median measured device write bandwidth (0 = not measured yet).
    pub device_write_bandwidth: u64,
    pub samples: usize,
    /// Bytes written through the throttle, and time spent waiting.
    pub bytes: u64,
    pub wait_seconds: f64,
    pub waits: u64,
    pub bypassed_for_foreground: u64,
    pub bypassed_for_close: u64,
}

#[derive(Debug)]
struct Inner {
    configured: Option<u64>,
    boost: f64,
    samples: VecDeque<u64>,
}

/// The compaction write throttle of one engine.
#[derive(Debug)]
pub struct MergeThrottle {
    limiter: RateLimiter,
    inner: Mutex<Inner>,
    bypassed_for_foreground: AtomicU64,
    bypassed_for_close: AtomicU64,
}

impl MergeThrottle {
    pub fn new(configured: Option<u64>) -> Self {
        Self::with_limiter(configured, RateLimiter::new(0, BURST))
    }

    /// With a given limiter (tests use a manual clock).
    pub fn with_limiter(configured: Option<u64>, limiter: RateLimiter) -> Self {
        let t = Self {
            limiter,
            inner: Mutex::new(Inner {
                configured,
                boost: 1.0,
                samples: VecDeque::with_capacity(SAMPLES),
            }),
            bypassed_for_foreground: AtomicU64::new(0),
            bypassed_for_close: AtomicU64::new(0),
        };
        t.apply(&t.lock());
        t
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn median(samples: &VecDeque<u64>) -> u64 {
        let mut v: Vec<u64> = samples.iter().copied().collect();
        v.sort_unstable();
        v.get(v.len() / 2).copied().unwrap_or(0)
    }

    fn base(i: &Inner) -> u64 {
        match i.configured {
            Some(r) => r,
            None => match Self::median(&i.samples) {
                0 => DEFAULT_RATE,
                bw => (bw / 2).max(MIN_RATE),
            },
        }
    }

    fn apply(&self, i: &Inner) {
        let base = Self::base(i);
        let rate = if base == 0 {
            0
        } else {
            (base as f64 * i.boost).min(u64::MAX as f64) as u64
        };
        self.limiter.set_rate(rate);
    }

    /// Set the rate (`None`: automatic, `Some(0)`: unlimited); takes effect
    /// for writes already waiting.
    pub fn set_configured(&self, rate: Option<u64>) {
        let mut i = self.lock();
        i.configured = rate;
        self.apply(&i);
    }

    /// Multiply the rate by `boost` (at least 1).
    pub fn set_boost(&self, boost: f64) {
        let mut i = self.lock();
        i.boost = if boost.is_finite() {
            boost.max(1.0)
        } else {
            1.0
        };
        self.apply(&i);
    }

    /// Record an unthrottled write of `bytes` that took `io_time` (write
    /// plus fsync).
    pub fn observe_write(&self, bytes: u64, io_time: Duration) {
        let secs = io_time.as_secs_f64();
        if bytes < MEASURE_MIN_BYTES || secs <= 0.0 {
            return;
        }
        let bw = (bytes as f64 / secs).min(u64::MAX as f64) as u64;
        let mut i = self.lock();
        if i.samples.len() == SAMPLES {
            i.samples.pop_front();
        }
        i.samples.push_back(bw);
        self.apply(&i);
    }

    pub fn limiter(&self) -> &RateLimiter {
        &self.limiter
    }

    pub fn record_bypass(&self, why: Bypass) {
        match why {
            Bypass::ForegroundWaiting => &self.bypassed_for_foreground,
            Bypass::Closing => &self.bypassed_for_close,
        }
        .fetch_add(1, Ordering::Relaxed);
    }

    pub fn stats(&self) -> MergeThrottleStats {
        let i = self.lock();
        let l: RateLimiterStats = self.limiter.stats();
        MergeThrottleStats {
            configured: i.configured,
            base_rate: Self::base(&i),
            boost: i.boost,
            rate: l.rate,
            device_write_bandwidth: Self::median(&i.samples),
            samples: i.samples.len(),
            bytes: l.bytes,
            wait_seconds: l.wait_ns as f64 / 1e9,
            waits: l.waits,
            bypassed_for_foreground: self.bypassed_for_foreground.load(Ordering::Relaxed),
            bypassed_for_close: self.bypassed_for_close.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_rate_is_half_the_median_measured_bandwidth() {
        let t = MergeThrottle::new(None);
        assert_eq!(t.stats().rate, DEFAULT_RATE, "before any measurement");
        // Small writes are not measured.
        t.observe_write(MIB, Duration::from_millis(1));
        assert_eq!(t.stats().samples, 0);
        // 512 MiB/s, then one outlier at 4 GiB/s: the median ignores it.
        for _ in 0..4 {
            t.observe_write(64 * MIB, Duration::from_millis(125));
        }
        t.observe_write(64 * MIB, Duration::from_micros(15_625));
        let s = t.stats();
        assert_eq!(s.samples, 5);
        assert_eq!(s.device_write_bandwidth, 512 * MIB);
        assert_eq!(s.rate, 256 * MIB);
        // Slow devices: never below the floor.
        let slow = MergeThrottle::new(None);
        slow.observe_write(4 * MIB, Duration::from_secs(1));
        assert_eq!(slow.stats().rate, MIN_RATE);
        // Bounded history.
        for _ in 0..100 {
            t.observe_write(8 * MIB, Duration::from_millis(125));
        }
        assert_eq!(t.stats().samples, SAMPLES);
        assert_eq!(t.stats().device_write_bandwidth, 64 * MIB);
    }

    #[test]
    fn configured_rate_boost_and_unlimited() {
        let t = MergeThrottle::new(Some(10 * MIB));
        assert_eq!((t.stats().base_rate, t.stats().rate), (10 * MIB, 10 * MIB));
        t.observe_write(64 * MIB, Duration::from_millis(125));
        assert_eq!(t.stats().rate, 10 * MIB, "a set rate ignores measurements");
        t.set_boost(IDLE_BOOST);
        assert_eq!(t.stats().rate, 40 * MIB);
        t.set_boost(0.2);
        assert_eq!(t.stats().rate, 10 * MIB, "boost is at least 1");
        t.set_boost(f64::NAN);
        assert_eq!(t.stats().boost, 1.0);
        t.set_configured(Some(0));
        t.set_boost(IDLE_BOOST);
        assert_eq!(t.stats().rate, 0, "unlimited stays unlimited");
        t.set_configured(None);
        t.set_boost(1.0);
        assert_eq!(t.stats().rate, 256 * MIB, "automatic again: half of 512");
        t.record_bypass(Bypass::ForegroundWaiting);
        t.record_bypass(Bypass::Closing);
        t.record_bypass(Bypass::Closing);
        let s = t.stats();
        assert_eq!((s.bypassed_for_foreground, s.bypassed_for_close), (1, 2));
    }
}
