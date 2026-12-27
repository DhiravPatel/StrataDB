//! The estimate that flushes and merges reserve for their index builders
//! ([`IndexLoad::memory_bytes`], ADR-0071) against what a process really
//! allocates for them.
//!
//! No `unsafe` means no counting allocator, so the operating system counts:
//! each shape of rows is built in two processes of their own, one of which
//! also builds the indexes, and the difference of their peak memory is what
//! the indexes took.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::path::Path;
use std::process::Command;

use stratadb_common::TenantId;
use stratadb_schema::{Event, Value};
use stratadb_segment::bloom::BloomSet;
use stratadb_segment::index_input::IndexInput;
use stratadb_segment::index_memory::{IndexKinds, IndexLoad};
use stratadb_segment::ngram::NgramSet;
use stratadb_segment::sketch::DistSet;
use stratadb_segment::stats::StatsSet;
use stratadb_segment::RowRef;

const SHAPE: &str = "STRATADB_INDEX_MEMORY_SHAPE";
const BUILD: &str = "STRATADB_INDEX_MEMORY_BUILD";
const MIB: f64 = 1024.0 * 1024.0;

fn events(shape: &str) -> Vec<Event> {
    let t = TenantId::new("t").unwrap();
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut random = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let n = if shape == "few" { 2_000 } else { 150_000 };
    (0..n)
        .map(|i: i64| {
            let mut e = Event::new(t.clone(), i, i);
            match shape {
                // Every id is distinct: the largest hash tables.
                "ids" | "few" => {
                    e.trace_id = Some(format!("{:016x}{:016x}", random(), random()));
                    e.span_id = Some(format!("{:016x}", random()));
                    e.event_id = Some(format!("event-{i}"));
                }
                // Many attribute values, all indexed keys present.
                "attributes" => {
                    for k in 0..12 {
                        e.attributes.insert(format!("key.{k}"), Value::Int(i % 100));
                    }
                    let id = Value::String(format!("{:016x}", random()));
                    e.attributes.insert("request_id".into(), id);
                }
                // Text with nearly every ASCII trigram.
                "text" => {
                    let c = |r: u64| char::from(b' ' + (r % 95) as u8);
                    e.body = Some(Value::String((0..60).map(|_| c(random())).collect()));
                }
                // Text with as many trigrams outside ASCII as are kept.
                "wide" => {
                    let c = |r: u64| char::from_u32(0x4E00 + (r % 20_000) as u32).unwrap();
                    e.body = Some(Value::String((0..13).map(|_| c(random())).collect()));
                }
                _ => panic!("unknown shape {shape}"),
            }
            e
        })
        .collect()
}

/// Builds one shape; a no-op unless launched by [`peak`].
#[test]
#[allow(clippy::disallowed_methods)] // reads procfs, not a storage file
fn child() {
    let Ok(shape) = std::env::var(SHAPE) else {
        return;
    };
    let events = events(&shape);
    let rows: Vec<RowRef<'_>> = events
        .iter()
        .enumerate()
        .map(|(i, e)| RowRef {
            seq: 1,
            idx: i as u32,
            event: e.into(),
        })
        .collect();
    let keys = ["request_id".to_owned()];
    let kinds = IndexKinds {
        bloom_fields: 4,
        ngram_body: true,
        ngram_attributes: 0,
        summaries: true,
    };
    println!(
        "ESTIMATE {}",
        IndexLoad::of_rows(&rows).memory_bytes(&kinds)
    );
    if std::env::var(BUILD).is_ok() {
        // As the storage engine does.
        let input = IndexInput::new(&rows);
        let extensions = [
            BloomSet::from_input(&input, &keys, &[]).to_extension(),
            NgramSet::from_input(&input, true, &[], &[]).to_extension(),
            StatsSet::from_input(&input).to_extension(),
            DistSet::from_input(&input).to_extension(),
        ];
        std::hint::black_box(&extensions);
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    if let Some(kib) = status.lines().find_map(|l| l.strip_prefix("VmHWM:")) {
        let kib: u64 = kib.trim().trim_end_matches(" kB").parse().unwrap();
        println!("PEAK {}", kib * 1024);
    }
}

/// Peak memory of a child process and its estimate, in bytes; `None` where
/// neither procfs nor `time -l` tells.
fn peak(shape: &str, build: bool) -> Option<(u64, u64)> {
    let exe = std::env::current_exe().unwrap();
    let time = Path::new("/usr/bin/time");
    let mut c = if cfg!(target_os = "macos") && time.exists() {
        let mut c = Command::new(time);
        c.arg("-l").arg(exe);
        c
    } else {
        Command::new(exe)
    };
    c.args(["child", "--exact", "--nocapture", "--test-threads=1"]);
    c.env(SHAPE, shape);
    if build {
        c.env(BUILD, "1");
    }
    let out = c.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{text}{err}");
    let after = |key: &str| {
        let at = text.find(key)? + key.len();
        text[at..].split_whitespace().next()?.parse::<u64>().ok()
    };
    let footprint = err
        .lines()
        .find_map(|l| l.trim().strip_suffix("peak memory footprint"))
        .and_then(|n| n.trim().parse().ok());
    Some((after("PEAK ").or(footprint)?, after("ESTIMATE ")?))
}

#[test]
fn the_estimate_covers_what_the_builders_allocate() {
    for shape in ["few", "ids", "attributes", "text", "wide"] {
        let (Some((rows, estimate)), Some((both, _))) = (peak(shape, false), peak(shape, true))
        else {
            eprintln!("peak memory is not available here");
            return;
        };
        let real = both.saturating_sub(rows) as f64;
        let estimate = estimate as f64;
        println!(
            "{shape}: allocated {:.1} MiB, estimated {:.1} MiB",
            real / MIB,
            estimate / MIB
        );
        // Processes of the same program differ by a little.
        let noise = 2.0 * MIB;
        assert!(real <= estimate + noise, "{shape}: {real} > {estimate}");
        assert!(
            estimate <= 4.0 * real + 4.0 * noise,
            "{shape}: {estimate} is far above {real}"
        );
    }
}
