//! Open-loop load generation (spec VIII.19, STRATA-SYS-19-002/003).
//!
//! Requests are scheduled on a fixed timeline (`start + i / rate`); latency
//! is measured from the *intended* send time, so time a request spends
//! waiting because the system under test is slow is counted (no coordinated
//! omission). A dispatcher thread follows the timeline and hands requests to
//! a fixed pool of workers through a bounded channel; when every worker is
//! busy the dispatcher blocks, and the requests it releases late are still
//! charged from their intended time.
//!
//! Client capacity (STRATA-SYS-19-003): the run is flagged `CLIENT_BOUND`
//! (and excluded from comparisons) when the dispatcher — the only client
//! work outside the system under test — used more than 70% of one CPU
//! (excluding the deliberate spin before each send time), or
//! fell behind the timeline although workers were free (p99 dispatch lag
//! above `max(2 ms, 10% of the interval)`). Payloads are generated before the
//! timeline starts so their cost is not on the client's critical path.
//!
//! Closed-loop mode (each worker issues its next request when the previous
//! one finishes) measures throughput only and is labelled as such.

use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use stratadb_common::cpu;
use stratadb_common::Result;

use crate::stats::{summarize, Summary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Open,
    Closed,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoadReport {
    pub mode: Mode,
    /// What the numbers mean (closed-loop runs are throughput-only).
    pub label: &'static str,
    pub target_rate_per_s: Option<f64>,
    pub duration_s: f64,
    pub workers: usize,
    pub requests: usize,
    pub errors: usize,
    pub achieved_rate_per_s: f64,
    /// Milliseconds from intended send time to completion (open loop) or
    /// from actual start (closed loop).
    pub latency_ms: Summary,
    /// Raw latencies (ms) for regression tests: every request up to
    /// [`MAX_RAW_SAMPLES`], else an evenly strided subsample.
    pub latency_ms_samples: Vec<f64>,
    /// Milliseconds from actual start to completion.
    pub service_ms: Summary,
    /// Dispatcher lag behind the timeline for requests a free worker could
    /// take immediately (ms).
    pub dispatch_lag_ms: Option<Summary>,
    /// Requests that found every worker busy (system under test saturated).
    pub queued_behind_busy_workers: usize,
    /// Dispatcher CPU time / wall time (open loop).
    pub client_cpu_fraction: Option<f64>,
    pub flags: Vec<&'static str>,
    pub first_error: Option<String>,
    /// The interference load run at the same time, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alongside: Option<Box<LoadReport>>,
}

/// Bound on raw latency samples kept per load report.
pub const MAX_RAW_SAMPLES: usize = 20_000;

fn subsample(xs: &[f64]) -> Vec<f64> {
    if xs.len() <= MAX_RAW_SAMPLES {
        return xs.to_vec();
    }
    (0..MAX_RAW_SAMPLES)
        .map(|i| xs[i * xs.len() / MAX_RAW_SAMPLES])
        .collect()
}

/// The dispatcher spins (instead of sleeping) for the last part of each
/// interval so requests leave on time; the window starts here and adapts to
/// the OS's observed sleep overshoot.
const SPIN_WINDOW: Duration = Duration::from_millis(1);
/// Upper bound of the adaptive spin window.
const MAX_SPIN_WINDOW: Duration = Duration::from_millis(20);

struct Done {
    latency: Duration,
    service: Duration,
    ok: Result<()>,
}

/// A request index and its intended send time.
type Job = (usize, Instant);

/// The time and the workers, as the dispatcher sees them (tests simulate both).
trait Machine {
    fn now(&mut self) -> Instant;
    fn sleep(&mut self, d: Duration);
    /// Busy-wait until `t`.
    fn spin_until(&mut self, t: Instant);
    /// Hand a job over without blocking.
    fn try_send(&mut self, job: Job) -> std::result::Result<(), TrySendError<Job>>;
    /// Block until a worker takes the job; false if there are none left.
    fn send(&mut self, job: Job) -> bool;
}

/// Real time and worker threads behind a channel.
struct Threads(SyncSender<Job>);

impl Machine for Threads {
    fn now(&mut self) -> Instant {
        Instant::now()
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
    fn spin_until(&mut self, t: Instant) {
        while Instant::now() < t {
            std::hint::spin_loop();
        }
    }
    fn try_send(&mut self, job: Job) -> std::result::Result<(), TrySendError<Job>> {
        self.0.try_send(job)
    }
    fn send(&mut self, job: Job) -> bool {
        self.0.send(job).is_ok()
    }
}

/// What the dispatcher saw of one run.
#[derive(Debug, Default)]
struct Dispatched {
    /// Lateness (ms) of requests a free worker could take immediately.
    lags: Vec<f64>,
    /// Requests that found every worker busy.
    queued: usize,
    spun: Duration,
}

/// Send `n` requests, request `i` at `start + i * period`.
fn dispatch(m: &mut impl Machine, start: Instant, period: Duration, n: usize) -> Dispatched {
    let mut d = Dispatched {
        lags: Vec::with_capacity(n),
        ..Dispatched::default()
    };
    let mut unblocked_at = start;
    let mut window = SPIN_WINDOW;
    for i in 0..n {
        let intended = start + period.mul_f64(i as f64);
        // Sleep until shortly before the intended time (OS sleeps
        // overshoot by up to milliseconds under load), then spin to it.
        let now = m.now();
        if intended > now + window {
            let wake = intended - window;
            m.sleep(wake - now);
            // Timer coalescing can overshoot by milliseconds: widen the
            // spin window to 1.5× the worst overshoot seen.
            let over = m.now().saturating_duration_since(wake);
            window = window.max(over.mul_f64(1.5)).min(MAX_SPIN_WINDOW);
        }
        let spin_from = m.now();
        m.spin_until(intended);
        d.spun += m.now().saturating_duration_since(spin_from);
        match m.try_send((i, intended)) {
            // Requests that fell due while the dispatcher was blocked on
            // busy workers are late because of the system under test,
            // not the client: they count in latency, not in client lag.
            Ok(()) if intended >= unblocked_at => {
                d.lags.push(ms(m.now().saturating_duration_since(intended)))
            }
            Ok(()) => {}
            Err(TrySendError::Full(job)) => {
                d.queued += 1;
                if !m.send(job) {
                    break;
                }
                unblocked_at = m.now();
            }
            Err(TrySendError::Disconnected(_)) => break,
        }
    }
    d
}

/// Run `n` requests at `rate_per_s` (open) with `workers` threads; request
/// `i` runs `work(i)`.
pub fn run_open<F>(rate_per_s: f64, n: usize, workers: usize, work: F) -> LoadReport
where
    F: Fn(usize) -> Result<()> + Sync,
{
    let workers = workers.max(1);
    let (tx, rx) = sync_channel::<Job>(workers);
    let rx = Mutex::new(rx);
    let done: Mutex<Vec<Done>> = Mutex::new(Vec::with_capacity(n));
    let start = Instant::now() + Duration::from_millis(5);
    let (dispatched, dispatcher_cpu) = std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let next = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                let Ok((i, intended)) = next else { break };
                let began = Instant::now();
                let ok = work(i);
                let end = Instant::now();
                done.lock().unwrap_or_else(|e| e.into_inner()).push(Done {
                    latency: end.saturating_duration_since(intended),
                    service: end - began,
                    ok,
                });
            });
        }
        let cpu0 = cpu::thread_cpu_time();
        // Dropping the channel at the end of the call stops the workers.
        let d = dispatch(&mut Threads(tx), start, period(rate_per_s), n);
        // Deliberate spinning is timing precision, not client load.
        let cpu = cpu::thread_cpu_time()
            .saturating_sub(cpu0)
            .saturating_sub(d.spun);
        (d, cpu)
    });
    let wall = start.elapsed();
    let done = done.into_inner().unwrap_or_else(|e| e.into_inner());
    open_report(
        rate_per_s,
        n,
        workers,
        wall,
        done,
        &dispatched,
        dispatcher_cpu,
    )
}

fn period(rate_per_s: f64) -> Duration {
    Duration::from_secs_f64(1.0 / rate_per_s.max(1e-9))
}

/// Judge an open-loop run of `n` requests that took `wall`.
fn open_report(
    rate_per_s: f64,
    n: usize,
    workers: usize,
    wall: Duration,
    done: Vec<Done>,
    dispatched: &Dispatched,
    dispatcher_cpu: Duration,
) -> LoadReport {
    let lag = summarize(&dispatched.lags);
    let queued = dispatched.queued;
    let client_cpu = dispatcher_cpu.as_secs_f64() / wall.as_secs_f64().max(1e-9);
    let lag_limit = (period(rate_per_s).as_secs_f64() * 1000.0 * 0.1).max(2.0);
    let mut flags = Vec::new();
    if client_cpu > 0.7 || (lag.n > 0 && lag.p99 > lag_limit) {
        flags.push("CLIENT_BOUND");
    }
    let achieved = done.len() as f64 / wall.as_secs_f64().max(1e-9);
    if achieved < 0.95 * rate_per_s || queued > n / 100 {
        flags.push("SATURATED");
    }
    finish(
        Mode::Open,
        "open-loop: latency from intended send time (no coordinated omission)",
        Some(rate_per_s),
        wall,
        workers,
        done,
        Some(lag),
        queued,
        Some(client_cpu),
        flags,
    )
}

/// Upper bound on requests of one closed-loop run (bounded memory).
pub const MAX_CLOSED_REQUESTS: usize = 1_000_000;

/// Closed loop for `duration` (or [`MAX_CLOSED_REQUESTS`] requests, whichever
/// comes first): each worker repeats `work` back to back.
pub fn run_closed<F>(duration: Duration, workers: usize, work: F) -> LoadReport
where
    F: Fn(usize) -> Result<()> + Sync,
{
    let workers = workers.max(1);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done: Mutex<Vec<Done>> = Mutex::new(Vec::new());
    let start = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let mut local = Vec::new();
                while start.elapsed() < duration {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= MAX_CLOSED_REQUESTS {
                        break;
                    }
                    let began = Instant::now();
                    let ok = work(i);
                    let d = began.elapsed();
                    local.push(Done {
                        latency: d,
                        service: d,
                        ok,
                    });
                }
                done.lock().unwrap_or_else(|e| e.into_inner()).extend(local);
            });
        }
    });
    let wall = start.elapsed();
    let done = done.into_inner().unwrap_or_else(|e| e.into_inner());
    finish(
        Mode::Closed,
        "closed-loop: throughput only; latencies are service times and understate queueing",
        None,
        wall,
        workers,
        done,
        None,
        0,
        None,
        Vec::new(),
    )
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

#[allow(clippy::too_many_arguments)]
fn finish(
    mode: Mode,
    label: &'static str,
    rate: Option<f64>,
    wall: Duration,
    workers: usize,
    done: Vec<Done>,
    lag: Option<Summary>,
    queued: usize,
    client_cpu: Option<f64>,
    flags: Vec<&'static str>,
) -> LoadReport {
    let errors = done.iter().filter(|d| d.ok.is_err()).count();
    let first_error = done
        .iter()
        .find_map(|d| d.ok.as_ref().err().map(|e| e.to_string()));
    let lat: Vec<f64> = done.iter().map(|d| ms(d.latency)).collect();
    let svc: Vec<f64> = done.iter().map(|d| ms(d.service)).collect();
    LoadReport {
        mode,
        label,
        target_rate_per_s: rate,
        duration_s: wall.as_secs_f64(),
        workers,
        requests: done.len(),
        errors,
        achieved_rate_per_s: done.len() as f64 / wall.as_secs_f64().max(1e-9),
        latency_ms: summarize(&lat),
        latency_ms_samples: subsample(&lat),
        service_ms: summarize(&svc),
        dispatch_lag_ms: lag,
        queued_behind_busy_workers: queued,
        client_cpu_fraction: client_cpu,
        flags,
        first_error,
        alongside: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine without threads or real time: `free_at` holds when each
    /// worker is done, every request takes `service` (from `stalled_until` if
    /// it begins earlier), and every sleep ends `oversleep` late.
    struct Sim {
        now: Instant,
        stalled_until: Instant,
        free_at: Vec<Instant>,
        /// When requests in the channel are taken out by a worker.
        taken_at: Vec<Instant>,
        service: Duration,
        oversleep: Duration,
        done: Vec<Done>,
    }

    impl Machine for Sim {
        fn now(&mut self) -> Instant {
            self.now
        }
        fn sleep(&mut self, d: Duration) {
            self.now += d + self.oversleep;
        }
        fn spin_until(&mut self, t: Instant) {
            self.now = self.now.max(t);
        }
        fn try_send(&mut self, job: Job) -> std::result::Result<(), TrySendError<Job>> {
            self.taken_at.retain(|t| *t > self.now);
            // The channel has one slot per worker.
            if self.taken_at.len() >= self.free_at.len() {
                return Err(TrySendError::Full(job));
            }
            let worker = self.free_at.iter_mut().min().unwrap();
            let began = self.now.max(*worker);
            *worker = began.max(self.stalled_until) + self.service;
            self.taken_at.push(began);
            self.done.push(Done {
                latency: worker.saturating_duration_since(job.1),
                service: *worker - began,
                ok: Ok(()),
            });
            Ok(())
        }
        fn send(&mut self, job: Job) -> bool {
            self.now = self.taken_at.iter().min().copied().unwrap();
            self.try_send(job).is_ok()
        }
    }

    /// [`run_open`] on a simulated machine whose dispatcher uses the CPU
    /// for `cpu` of every second.
    fn simulate(
        load: (f64, usize, usize),
        service: Duration,
        oversleep: Duration,
        cpu: f64,
    ) -> LoadReport {
        simulate_stalled(load, service, oversleep, cpu, Duration::ZERO)
    }

    /// The same when nothing finishes in the first `stall` of the run.
    fn simulate_stalled(
        (rate, n, workers): (f64, usize, usize),
        service: Duration,
        oversleep: Duration,
        cpu: f64,
        stall: Duration,
    ) -> LoadReport {
        let now = Instant::now();
        let start = now + Duration::from_millis(5);
        let mut m = Sim {
            now,
            stalled_until: start + stall,
            free_at: vec![now; workers],
            taken_at: Vec::new(),
            service,
            oversleep,
            done: Vec::new(),
        };
        let d = dispatch(&mut m, start, period(rate), n);
        let end = m.free_at.iter().max().unwrap();
        let wall = end.saturating_duration_since(start);
        open_report(rate, n, workers, wall, m.done, &d, wall.mul_f64(cpu))
    }

    const fn us(n: u64) -> Duration {
        Duration::from_micros(n)
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn a_run_with_capacity_tracks_the_offered_rate() {
        // Sleeps that end late by less than the spin window, and by more:
        // the window adapts after the first one.
        for (oversleep, late) in [(us(0), 0), (us(900), 0), (us(3000), 1)] {
            let r = simulate((200.0, 100, 4), us(100), oversleep, 0.01);
            assert_eq!((r.requests, r.errors), (100, 0));
            assert_eq!(r.flags, [""; 0], "{oversleep:?}");
            assert_eq!(r.queued_behind_busy_workers, 0);
            assert!(near(r.latency_ms.median, 0.1), "{:?}", r.latency_ms);
            // 100 requests, one every 5 ms, and the service of the last.
            assert!(near(r.achieved_rate_per_s, 100.0 / 0.4951));
            let lag = r.dispatch_lag_ms.unwrap();
            assert_eq!(lag.n, 100);
            assert!(near(lag.max, late as f64 * 2.0), "{lag:?}");
            let samples = &r.latency_ms_samples;
            assert_eq!(samples.iter().filter(|l| **l > 0.11).count(), late);
        }
    }

    #[test]
    fn a_client_that_cannot_keep_up_is_flagged() {
        // Sleeps end far later than the widest spin window can absorb. The
        // requests that fell due meanwhile leave late, with workers free.
        let r = simulate((200.0, 100, 4), us(100), us(30_000), 0.01);
        assert_eq!(r.flags, ["CLIENT_BOUND"]);
        assert!(near(r.dispatch_lag_ms.unwrap().max, 29.0));
        // The dispatcher needs most of a CPU.
        for (cpu, flags) in [(0.69, vec![]), (0.71, vec!["CLIENT_BOUND"])] {
            let r = simulate((200.0, 100, 4), us(100), us(0), cpu);
            assert_eq!(r.flags, flags);
            assert!(near(r.client_cpu_fraction.unwrap(), cpu));
        }
    }

    #[test]
    fn a_stall_of_the_system_counts_in_latency_but_not_in_client_lag() {
        // 100 ms of the 500 ms: the 4 workers and the 4 slots of the channel
        // fill up, and the dispatcher blocks. When it continues, workers are
        // free, so it hands over overdue requests without blocking.
        let r = simulate_stalled((200.0, 100, 4), us(100), us(0), 0.01, us(100_000));
        assert_eq!(r.flags, ["SATURATED"]);
        let lag = r.dispatch_lag_ms.unwrap();
        assert!(near(lag.max, 0.0), "{lag:?}");
        assert!(lag.n + r.queued_behind_busy_workers < 100);
        // The 20 requests due during the stall waited for its end.
        let samples = &r.latency_ms_samples;
        assert!(near(samples[0], 100.1), "{samples:?}");
        assert_eq!(samples.iter().filter(|l| **l > 1.0).count(), 20);
    }

    #[test]
    fn a_saturated_system_is_not_blamed_on_the_client() {
        // 1 worker, 5 ms of service per request, offered 400/s (one every
        // 2.5 ms): request i ends at 5 (i + 1) ms but was due at 2.5 i ms. A
        // closed-loop client would report 5 ms for every request
        // (coordinated omission).
        let r = simulate((400.0, 40, 1), us(5000), us(500), 0.01);
        assert_eq!(r.flags, ["SATURATED"]);
        assert!(r.queued_behind_busy_workers > 30);
        assert!(near(r.service_ms.max, 5.0), "{:?}", r.service_ms);
        for (i, l) in r.latency_ms_samples.iter().enumerate() {
            assert!(near(*l, 5.0 + 2.5 * i as f64), "request {i}: {l} ms");
        }
        // Enough workers to hide it from the dispatcher: 100 requests, one
        // every 5 ms, and 100 ms of service end 20% late.
        let r = simulate((200.0, 100, 25), us(100_000), us(0), 0.01);
        assert_eq!(r.queued_behind_busy_workers, 0);
        assert_eq!(r.flags, ["SATURATED"]);
    }

    #[test]
    fn open_loop_counts_queueing_from_intended_time() {
        // The same system with real threads. A sleep never ends early, so
        // the last of 40 requests, due at 97.5 ms, ends after 200 ms.
        for _ in 0..50 {
            let r = run_open(400.0, 40, 1, |_| {
                std::thread::sleep(Duration::from_millis(5));
                Ok(())
            });
            assert_eq!(r.requests, 40);
            assert!(r.latency_ms.max >= 102.5, "{:?}", r.latency_ms);
            assert!(r.flags.contains(&"SATURATED"), "{:?}", r.flags);
            // Service excludes the queueing: one worker's requests do not
            // overlap.
            assert!(r.service_ms.min >= 5.0);
            assert!(r.service_ms.mean * 40.0 <= r.duration_s * 1e3 + 0.01);
            // The channel is bounded, so the dispatcher runs into the busy
            // worker, unless load holds it up before every single request:
            // one run in which it does not is enough.
            if r.queued_behind_busy_workers > 0 {
                return;
            }
        }
        panic!("no request ever found the worker busy");
    }

    /// Real threads and real time. What load cannot change is checked as it
    /// is. That requests leave on time is compared with a plain sleep
    /// measured in turn: load only delays both, so one run in which the
    /// machine kept up is enough, while a dispatcher that is always late
    /// never passes.
    #[test]
    fn open_loop_with_capacity_tracks_the_offered_rate() {
        let (mut plain, mut open) = (f64::MAX, f64::MAX);
        for _ in 0..50 {
            let t = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            plain = plain.min(ms(t.elapsed()) - 5.0);

            let ran = Mutex::new(Vec::new());
            let r = run_open(200.0, 100, 4, |i| {
                ran.lock().unwrap().push(i);
                std::thread::sleep(Duration::from_millis(1));
                Ok(())
            });
            let mut ran = ran.into_inner().unwrap();
            ran.sort_unstable();
            assert!(ran.into_iter().eq(0..100), "every request once");
            assert_eq!((r.requests, r.errors), (100, 0));
            // Never before its time: the latency covers the whole service.
            assert!(r.latency_ms.min >= 1.0, "{:?}", r.latency_ms);
            assert!(r.duration_s >= 0.495, "{}", r.duration_s);
            assert!(r.client_cpu_fraction.unwrap() < 0.7);

            // The best request of the run, without the sleep in it.
            open = open.min(r.latency_ms.min - 1.0);
            if open < plain + 2.0 {
                return;
            }
        }
        panic!("best request {open} ms late, a plain sleep {plain} ms");
    }

    #[test]
    fn raw_samples_are_bounded() {
        let xs: Vec<f64> = (0..50_000).map(f64::from).collect();
        let s = subsample(&xs);
        assert_eq!(s.len(), MAX_RAW_SAMPLES);
        assert_eq!((s[0], s[1]), (0.0, 2.0));
        assert_eq!(subsample(&xs[..10]), &xs[..10]);
    }

    #[test]
    fn errors_are_counted_and_closed_loop_is_labelled() {
        let r = run_open(1000.0, 20, 2, |i| {
            if i % 4 == 0 {
                Err(stratadb_common::Error::invalid_input("boom"))
            } else {
                Ok(())
            }
        });
        assert_eq!(r.errors, 5);
        assert!(r.first_error.unwrap().contains("boom"));
        let c = run_closed(Duration::from_millis(30), 2, |_| Ok(()));
        assert_eq!(c.mode, Mode::Closed);
        assert!(c.label.contains("throughput only"));
        assert!(c.requests > 0 && c.target_rate_per_s.is_none());
    }
}
