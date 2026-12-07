//! A byte-rate token bucket (spec STRATA-SYS-04-022, 01-021): compaction
//! and other background rewrites take tokens before each write, so their
//! device bandwidth stays below a limit and foreground I/O keeps its share.
//!
//! - **Rate.** Bytes per second; 0 means unlimited. It can be changed at any
//!   time ([`RateLimiter::set_rate`]) and takes effect within one wait slice
//!   (50 ms) for callers already waiting.
//! - **Burst.** Up to `burst` bytes accumulate while idle, so short writes
//!   after a pause are not delayed.
//! - **Debt.** A caller takes its tokens at once, even into debt, then waits
//!   until the debt is paid. Callers therefore queue fairly, and the debt is
//!   bounded by the callers' request sizes (writers request at most one
//!   chunk, [`CHUNK_BYTES`], at a time).
//! - **Bypass.** Each wait slice asks the caller's `bypass` closure whether
//!   to stop waiting (a flush waiting for the manifest lock, shutdown). A
//!   bypassed wait forgives the debt and is counted.
//!
//! Time comes from a [`Clock`], so tests run on a manual clock without
//! sleeping.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Largest single request writers make (and the unit they write in).
pub const CHUNK_BYTES: usize = 1 << 20;

/// Longest single sleep, so rate changes and bypasses are seen quickly.
pub const WAIT_SLICE: Duration = Duration::from_millis(50);

/// Time source.
pub trait Clock: Send + Sync + std::fmt::Debug {
    fn now(&self) -> Instant;
    fn sleep(&self, d: Duration);
}

/// The real clock.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// Why a wait ended early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acquired {
    /// Tokens were available, or the debt was paid.
    Granted,
    /// The caller's bypass closure ended the wait.
    Bypassed,
}

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Counters of a [`RateLimiter`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct RateLimiterStats {
    /// Current rate in bytes per second (0 = unlimited).
    pub rate: u64,
    pub burst: u64,
    /// Bytes requested.
    pub bytes: u64,
    /// Requests that had to wait.
    pub waits: u64,
    /// Time spent waiting.
    pub wait_ns: u64,
    /// Waits ended by the bypass closure.
    pub bypassed: u64,
}

/// A token bucket over bytes.
#[derive(Debug)]
pub struct RateLimiter {
    rate: AtomicU64,
    burst: u64,
    bucket: Mutex<Bucket>,
    clock: Arc<dyn Clock>,
    bytes: AtomicU64,
    waits: AtomicU64,
    wait_ns: AtomicU64,
    bypassed: AtomicU64,
}

impl RateLimiter {
    /// A limiter of `rate` bytes per second (0 = unlimited) that saves up
    /// to `burst` bytes while idle, on the real clock.
    pub fn new(rate: u64, burst: u64) -> Self {
        Self::with_clock(rate, burst, Arc::new(SystemClock))
    }

    pub fn with_clock(rate: u64, burst: u64, clock: Arc<dyn Clock>) -> Self {
        let now = clock.now();
        Self {
            rate: AtomicU64::new(rate),
            burst,
            bucket: Mutex::new(Bucket {
                tokens: burst as f64,
                last: now,
            }),
            clock,
            bytes: AtomicU64::new(0),
            waits: AtomicU64::new(0),
            wait_ns: AtomicU64::new(0),
            bypassed: AtomicU64::new(0),
        }
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Change the rate (0 = unlimited). Waiting callers see it within one
    /// [`WAIT_SLICE`].
    pub fn set_rate(&self, rate: u64) {
        self.rate.store(rate, Ordering::Relaxed);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Bucket> {
        self.bucket.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Refill for the time since the last refill (capped at the burst).
    fn refill(&self, b: &mut Bucket, rate: u64) {
        let now = self.clock.now();
        let dt = now.saturating_duration_since(b.last).as_secs_f64();
        b.last = now;
        b.tokens = (b.tokens + dt * rate as f64).min(self.burst as f64);
    }

    /// Take `bytes` tokens, waiting while the bucket is in debt. `bypass`
    /// is asked before every wait slice; when it returns true the wait ends
    /// at once and the debt is forgiven.
    pub fn acquire(&self, bytes: u64, bypass: &dyn Fn() -> bool) -> Acquired {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        {
            let mut b = self.lock();
            let rate = self.rate();
            if rate == 0 {
                // Unlimited: keep the bucket full for when a limit returns.
                b.tokens = self.burst as f64;
                b.last = self.clock.now();
                return Acquired::Granted;
            }
            self.refill(&mut b, rate);
            b.tokens -= bytes as f64;
            if b.tokens >= 0.0 {
                return Acquired::Granted;
            }
        }
        self.waits.fetch_add(1, Ordering::Relaxed);
        let started = self.clock.now();
        let outcome = loop {
            if bypass() {
                let mut b = self.lock();
                b.tokens = b.tokens.max(0.0);
                b.last = self.clock.now();
                self.bypassed.fetch_add(1, Ordering::Relaxed);
                break Acquired::Bypassed;
            }
            let wait = {
                let mut b = self.lock();
                let rate = self.rate();
                if rate == 0 {
                    b.tokens = self.burst as f64;
                    break Acquired::Granted;
                }
                self.refill(&mut b, rate);
                if b.tokens >= 0.0 {
                    break Acquired::Granted;
                }
                // At least 1 µs, so float dust cannot make a zero sleep
                // that never refills.
                Duration::from_secs_f64(-b.tokens / rate as f64).max(Duration::from_micros(1))
            };
            self.clock.sleep(wait.min(WAIT_SLICE));
        };
        let waited = self.clock.now().saturating_duration_since(started);
        self.wait_ns.fetch_add(
            u64::try_from(waited.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        outcome
    }

    pub fn stats(&self) -> RateLimiterStats {
        RateLimiterStats {
            rate: self.rate(),
            burst: self.burst,
            bytes: self.bytes.load(Ordering::Relaxed),
            waits: self.waits.load(Ordering::Relaxed),
            wait_ns: self.wait_ns.load(Ordering::Relaxed),
            bypassed: self.bypassed.load(Ordering::Relaxed),
        }
    }
}

/// A clock for tests: `sleep` advances it instead of sleeping.
#[derive(Debug)]
pub struct ManualClock {
    base: Instant,
    offset_ns: AtomicU64,
}

impl Default for ManualClock {
    fn default() -> Self {
        Self {
            base: Instant::now(),
            offset_ns: AtomicU64::new(0),
        }
    }
}

impl ManualClock {
    pub fn advance(&self, d: Duration) {
        self.offset_ns.fetch_add(
            u64::try_from(d.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
    /// Time elapsed on this clock.
    pub fn elapsed(&self) -> Duration {
        Duration::from_nanos(self.offset_ns.load(Ordering::Relaxed))
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.base + self.elapsed()
    }
    fn sleep(&self, d: Duration) {
        self.advance(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn limiter(rate: u64, burst: u64) -> (Arc<ManualClock>, RateLimiter) {
        let c = Arc::new(ManualClock::default());
        let l = RateLimiter::with_clock(rate, burst, Arc::clone(&c) as Arc<dyn Clock>);
        (c, l)
    }

    fn never() -> bool {
        false
    }

    #[test]
    fn the_rate_holds_after_the_burst() {
        let (clock, l) = limiter(10 * MIB, 2 * MIB);
        // 2 MiB of burst, then 30 MiB more at 10 MiB/s: 3 s.
        for _ in 0..32 {
            assert_eq!(l.acquire(MIB, &never), Acquired::Granted);
        }
        let t = clock.elapsed().as_secs_f64();
        assert!((t - 3.0).abs() < 0.01, "{t}");
        let s = l.stats();
        assert_eq!((s.bytes, s.waits, s.bypassed), (32 * MIB, 30, 0));
        assert!((s.wait_ns as f64 / 1e9 - 3.0).abs() < 0.01);
        // Idle time refills the burst, and no more.
        clock.advance(Duration::from_secs(60));
        let before = clock.elapsed();
        l.acquire(2 * MIB, &never);
        assert_eq!(clock.elapsed(), before, "burst available");
        l.acquire(MIB, &never);
        assert!(
            (clock.elapsed() - before).as_secs_f64() >= 0.099,
            "only the burst was saved"
        );
    }

    #[test]
    fn unlimited_never_waits_and_rate_changes_apply_to_waiters() {
        let (clock, l) = limiter(0, MIB);
        for _ in 0..100 {
            l.acquire(MIB, &never);
        }
        assert_eq!(clock.elapsed(), Duration::ZERO);
        assert_eq!(l.stats().waits, 0);
        // At 1 MiB/s a 5 MiB debt takes 4 s; the rate changes mid-wait.
        l.set_rate(MIB);
        let changed = std::cell::Cell::new(false);
        let c2 = Arc::clone(&clock);
        let bypass = || {
            if !changed.get() && c2.elapsed() >= Duration::from_secs(1) {
                l.set_rate(100 * MIB);
                changed.set(true);
            }
            false
        };
        l.acquire(5 * MIB, &bypass);
        let t = clock.elapsed().as_secs_f64();
        // 1 s at 1 MiB/s pays 1 MiB; the other 3 MiB at 100 MiB/s.
        assert!((1.0..1.2).contains(&t), "{t}");
        // Back to unlimited while in debt: the wait ends.
        l.set_rate(MIB);
        let before = clock.elapsed();
        let c3 = Arc::clone(&clock);
        let to_zero = || {
            if c3.elapsed() >= before + Duration::from_millis(100) {
                l.set_rate(0);
            }
            false
        };
        assert_eq!(l.acquire(10 * MIB, &to_zero), Acquired::Granted);
        assert!(clock.elapsed() - before < Duration::from_millis(200));
    }

    #[test]
    fn a_bypass_ends_the_wait_and_forgives_the_debt() {
        let (clock, l) = limiter(MIB, 0);
        let c = Arc::clone(&clock);
        let after = move || c.elapsed() >= Duration::from_millis(120);
        assert_eq!(l.acquire(100 * MIB, &after), Acquired::Bypassed);
        let t = clock.elapsed();
        assert!(
            t >= Duration::from_millis(120) && t <= Duration::from_millis(200),
            "{t:?}"
        );
        assert_eq!(l.stats().bypassed, 1);
        // The debt is gone: the next request pays only for itself.
        let before = clock.elapsed();
        l.acquire(MIB / 2, &never);
        let d = (clock.elapsed() - before).as_secs_f64();
        assert!((d - 0.5).abs() < 0.01, "{d}");
    }

    #[test]
    fn concurrent_callers_share_the_rate() {
        // Real threads on a real clock, 20 MiB/s: 4 threads × 2 MiB beyond
        // a 0-byte burst need at least 0.4 s in total.
        let l = Arc::new(RateLimiter::new(20 * MIB, 0));
        let t0 = Instant::now();
        let hs: Vec<_> = (0..4)
            .map(|_| {
                let l = Arc::clone(&l);
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        l.acquire(MIB / 4, &never);
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap_or_else(|_| panic!("thread panicked"));
        }
        let t = t0.elapsed().as_secs_f64();
        assert!(t >= 0.39, "the shared rate held: {t}");
        assert_eq!(l.stats().bytes, 8 * MIB);
    }
}
