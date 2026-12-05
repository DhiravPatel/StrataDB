//! Per-row attribute evaluation (ADR-0053, ADR-0054): queries whose filters, outputs,
//! sort keys, group keys or aggregate arguments evaluate attributes row by
//! row. Results are pinned by checksums here, so a build before and after a
//! change can be compared on the same data.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use stratadb_common::TenantId;
use stratadb_query::{execute, QueryOptions};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;

fn tenant() -> TenantId {
    TenantId::new("attr").unwrap()
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn event(n: i64) -> Event {
    let r = mix(n as u64);
    let mut ev = Event::new(tenant(), BASE + n * 1_000_000, BASE + n);
    ev.service = Some(format!("svc-{}", r % 8));
    let a = &mut ev.attributes;
    a.insert(
        "user".into(),
        Value::String(format!("u{}", (r >> 8) % 100_000)),
    );
    a.insert("lat".into(), Value::Float((r % 10_000) as f64 / 7.0));
    a.insert(
        "code".into(),
        Value::Int([200, 404, 500][((r >> 40) % 3) as usize]),
    );
    a.insert(
        "at".into(),
        Value::Timestamp(BASE + (r % 3_600_000_000_000) as i64),
    );
    ev.resource_attributes
        .insert("host".into(), Value::String(format!("h{}", (r >> 20) % 50)));
    ev
}

fn engine(dir: &std::path::Path, segs: i64, per: i64) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    for s in 0..segs {
        e.write_batch(&tenant(), (s * per..(s + 1) * per).map(event).collect())
            .unwrap();
        e.flush().unwrap();
    }
    e
}

/// Queries that evaluate attributes per row.
const QUERIES: &[&str] = &[
    // Row outputs.
    "SELECT attributes['user'], attributes['lat'], resource_attributes['host'] FROM logs LIMIT 50000",
    // Top-k sort key.
    "SELECT attributes['user'] FROM logs ORDER BY attributes['lat'] DESC LIMIT 10",
    // Top-k on a string attribute, and on a dictionary column then a float
    // (ADR-0054: keys read in place).
    "SELECT attributes['lat'] FROM logs ORDER BY attributes['user'] LIMIT 10",
    "SELECT attributes['user'] FROM logs ORDER BY service DESC, attributes['lat'] LIMIT 10",
    // Computed group key.
    "SELECT time_bucket(INTERVAL '10 minutes', attributes['at']), count(*) FROM logs \
     GROUP BY time_bucket(INTERVAL '10 minutes', attributes['at'])",
    // Computed aggregate argument.
    "SELECT count(attributes['lat'] > 700) FROM logs",
    // Filter (whatever the vectorized filter leaves to rows).
    "SELECT count(*) FROM logs WHERE attributes['code'] = 500 OR attributes['user'] LIKE 'u1%'",
];

#[test]
fn per_row_attribute_queries_are_stable() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path(), 3, 2000);
    for par in [1usize, 3] {
        let o = QueryOptions {
            parallelism: par,
            target_ms_per_worker: 0.0,
            ..QueryOptions::default()
        };
        let base = QueryOptions {
            parallelism: 1,
            ..QueryOptions::default()
        };
        for sql in QUERIES {
            let a = execute(&e.snapshot(&tenant()), sql, &o).unwrap();
            let b = execute(&e.snapshot(&tenant()), sql, &base).unwrap();
            assert_eq!(format!("{:?}", a.rows), format!("{:?}", b.rows), "{sql}");
            assert!(!a.rows.is_empty(), "{sql}");
        }
    }
    // Values checked against the generator.
    let out = execute(
        &e.snapshot(&tenant()),
        "SELECT count(attributes['lat'] > 700), count(*) FROM logs WHERE attributes['code'] = 500",
        &QueryOptions::default(),
    )
    .unwrap();
    let evs: Vec<Event> = (0..6000).map(event).collect();
    let n500 = evs
        .iter()
        .filter(|e| e.attributes["code"] == Value::Int(500))
        .count() as i64;
    assert_eq!(out.rows[0][1], Some(Value::Int(n500)));
    // `count` of a comparison counts its non-null truth values: all rows.
    assert_eq!(out.rows[0][0], Some(Value::Int(n500)));
}

/// Timing for the report (`benchmarks/reports/2026-12-04-borrowed-row-evaluation.md`):
/// `cargo test --release -p stratadb-query --test attr_lookup attr_lookup_timing -- --ignored --nocapture`.
/// Prints a checksum per query so builds can be compared on the same data.
#[test]
#[ignore = "benchmark; run in release"]
fn attr_lookup_timing() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path(), 20, 20_000);
    for par in [1usize, 4] {
        let o = QueryOptions {
            parallelism: par,
            max_memory_bytes: 1 << 30,
            ..QueryOptions::default()
        };
        for sql in QUERIES {
            let mut t = Vec::new();
            let mut sum = String::new();
            for _ in 0..9 {
                let start = std::time::Instant::now();
                let out = execute(&e.snapshot(&tenant()), sql, &o).unwrap();
                t.push(start.elapsed().as_secs_f64() * 1e3);
                sum = format!("{:016x}", {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    format!("{:?}", out.rows).hash(&mut h);
                    h.finish()
                });
            }
            t.sort_by(f64::total_cmp);
            println!(
                "RESULT par={par} median={:.2} min={:.2} max={:.2} sum={sum} q={sql}",
                t[4], t[0], t[8]
            );
        }
    }
}
