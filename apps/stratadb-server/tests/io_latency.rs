//! `strata_io_latency_seconds{device,op}` (STRATA-SYS-04-023): rendering,
//! and live values from a real engine's per-device histograms.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use stratadb_common::io::DeviceIoStats;
use stratadb_common::metrics::Histogram;
use stratadb_common::TenantId;
use stratadb_schema::Event;
use stratadb_server::render_io_latency;
use stratadb_storage::{Durability, Engine, EngineOptions};

fn series(text: &str, name: &str, labels: &str) -> f64 {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{name}{{{labels}}} ")))
        .unwrap_or_else(|| panic!("missing {name}{{{labels}}} in\n{text}"))
        .parse()
        .unwrap()
}

#[test]
fn one_histogram_per_device_and_operation() {
    let (r, w, f) = (Histogram::stage(), Histogram::stage(), Histogram::stage());
    r.observe(0.000_08);
    r.observe(0.003);
    w.observe(0.000_02);
    f.observe(0.002);
    let devs = vec![
        DeviceIoStats {
            dev: 1,
            name: "nvme0n1p2".into(),
            read: r.snapshot(),
            write: w.snapshot(),
            flush: f.snapshot(),
        },
        DeviceIoStats {
            dev: 2,
            name: r#"we"ird\dev"#.into(),
            read: Histogram::stage().snapshot(),
            write: Histogram::stage().snapshot(),
            flush: Histogram::stage().snapshot(),
        },
    ];
    let mut out = String::new();
    render_io_latency(&mut out, &devs);
    assert_eq!(
        out.matches("# TYPE strata_io_latency_seconds histogram")
            .count(),
        1
    );
    assert_eq!(
        series(
            &out,
            "strata_io_latency_seconds_count",
            r#"device="nvme0n1p2",op="read""#
        ),
        2.0
    );
    assert_eq!(
        series(
            &out,
            "strata_io_latency_seconds_count",
            r#"device="nvme0n1p2",op="write""#
        ),
        1.0
    );
    assert_eq!(
        series(
            &out,
            "strata_io_latency_seconds_count",
            r#"device="nvme0n1p2",op="flush""#
        ),
        1.0
    );
    assert!(
        (series(
            &out,
            "strata_io_latency_seconds_sum",
            r#"device="nvme0n1p2",op="read""#
        ) - 0.003_08)
            .abs()
            < 1e-9
    );
    // Buckets are cumulative and end at +Inf.
    assert_eq!(
        series(
            &out,
            "strata_io_latency_seconds_bucket",
            r#"device="nvme0n1p2",op="read",le="+Inf""#
        ),
        2.0
    );
    // Label values are escaped.
    assert!(out.contains(r#"device="we\"ird\\dev",op="flush""#), "{out}");
    // No devices: nothing rendered.
    let mut none = String::new();
    render_io_latency(&mut none, &[]);
    assert!(none.is_empty());
}

/// A real engine on the portable backend: WAL appends and fsyncs, a flush
/// and a segment read land in its data device's histograms.
#[test]
fn a_real_engine_reports_its_data_device() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(dir.path());
    o.background = false;
    o.wal.durability = Durability::Sync;
    let e = Engine::open(o).unwrap();
    let t = TenantId::new("io").unwrap();
    for i in 0..20i64 {
        e.write_batch(
            &t,
            vec![Event::new(t.clone(), 1_795_170_600_000_000_000 + i, 1)],
        )
        .unwrap();
    }
    e.flush().unwrap();
    let rows = stratadb_query::execute(&e.snapshot(&t), "SELECT * FROM logs", &Default::default())
        .unwrap()
        .rows
        .len();
    assert_eq!(rows, 20);
    let dev = e.data_device().unwrap();
    let all = e.io_device_stats();
    let d = all
        .iter()
        .find(|d| d.dev == dev)
        .unwrap_or_else(|| panic!("{dev} not in {all:?}"));
    assert!(d.write.count > 0, "{d:?}");
    assert!(
        d.flush.count >= 20,
        "one fsync per synchronous batch: {d:?}"
    );
    assert!(d.read.count > 0, "segment read back after the flush: {d:?}");
    let mut out = String::new();
    render_io_latency(&mut out, &all);
    let labels = format!(r#"device="{}",op="flush""#, d.name);
    assert!(series(&out, "strata_io_latency_seconds_count", &labels) >= 20.0);
}

/// The lifecycle tick feeds the data device's read latency to the device
/// monitor: after enough segment reads its read baseline is known (and
/// floored at 1 ms, since these reads hit the page cache).
#[test]
fn the_lifecycle_tick_reads_the_data_device() {
    use stratadb_server::lifecycle::Lifecycle;
    let dir = tempfile::tempdir().unwrap();
    let mut o = EngineOptions::new(dir.path());
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    let t = TenantId::new("io").unwrap();
    for s in 0..4i64 {
        e.write_batch(
            &t,
            (0..10)
                .map(|i| Event::new(t.clone(), 1_795_170_600_000_000_000 + s * 100 + i, 1))
                .collect(),
        )
        .unwrap();
        e.flush().unwrap();
    }
    let life = Lifecycle::default();
    life.tick(&e, std::time::Instant::now());
    for _ in 0..40 {
        stratadb_query::execute(&e.snapshot(&t), "SELECT * FROM logs", &Default::default())
            .unwrap();
    }
    life.tick(&e, std::time::Instant::now());
    let h = life.device_health();
    assert_eq!(h["read_baseline_p99_s"], serde_json::json!(0.001), "{h}");
    assert!(h["state"].is_string());
}
