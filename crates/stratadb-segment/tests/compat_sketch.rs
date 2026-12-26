//! Column distributions extension v1 (footer tag 5, ADR-0049) against a
//! committed golden encoding, `tests/fixtures/column-dist-v1/dist.bin`.
//!
//! - **Decoding:** the fixture must decode to exactly the distributions of
//!   the rows below.
//! - **Encoding:** today's writer must produce exactly the fixture's bytes
//!   for the same rows; a different encoding (including the value hash, the
//!   HyperLogLog layout or the sampling) needs a new extension version.
//!
//! **Never regenerate it to make a failing test pass**: a failure is a
//! compatibility break.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::disallowed_methods)] // test code; reads and writes the fixture file directly

use std::path::{Path, PathBuf};

use stratadb_common::TenantId;
use stratadb_schema::{Event, Value};
use stratadb_segment::sketch::{str_hash, value_hash, DistSet, HistKind, EXT_SKETCH};
use stratadb_segment::stats::StatField;
use stratadb_segment::RowRef;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/column-dist-v1/dist.bin")
}

/// Rows exercising every field kind: exact and summarized counts, sparse
/// and dense registers, number and timestamp histograms, and a reservoir
/// that overflows its sample (5000 numbers > 4096).
fn events() -> Vec<Event> {
    let t = TenantId::new("fixture").unwrap();
    (0..5000i64)
        .map(|i| {
            let mut e = Event::new(
                t.clone(),
                1_700_000_000_000_000_000 + i * 1000,
                1_700_000_000_000_000_100 + i,
            );
            e.service = Some(["api", "db", "web"][(i % 3) as usize].to_owned());
            e.trace_id = Some(format!("{i:032x}"));
            e.attributes.insert(
                "status".into(),
                Value::Int([200, 200, 404, 500][(i % 4) as usize]),
            );
            e.attributes
                .insert("x".into(), Value::Float(i as f64 / 7.0));
            if i % 5 == 0 {
                e.attributes.insert("at".into(), Value::Timestamp(i * 3));
            }
            e.resource_attributes
                .insert("host".into(), Value::String(format!("h{}", i % 2)));
            e
        })
        .collect()
}

fn build() -> DistSet {
    let evs = events();
    let rows: Vec<RowRef<'_>> = evs
        .iter()
        .enumerate()
        .map(|(i, e)| RowRef {
            seq: 1,
            idx: i as u32,
            event: e.into(),
        })
        .collect();
    DistSet::build(&rows)
}

#[test]
#[ignore = "writes the golden fixture; run only when intentionally creating a NEW extension version"]
fn regenerate_column_dist_v1_fixture() {
    let path = fixture();
    assert!(!path.exists(), "fixture exists; never regenerate it");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, build().to_extension().data).unwrap();
}

#[test]
fn the_v1_fixture_decodes_exactly_and_the_writer_is_unchanged() {
    let bytes = std::fs::read(fixture()).unwrap();
    let ext = build().to_extension();
    assert_eq!(ext.tag, EXT_SKETCH);
    assert!(!ext.required, "optional: older readers ignore it");
    assert_eq!(
        ext.data, bytes,
        "the writer's encoding changed: bump the extension version"
    );
    let d = DistSet::decode(&bytes).unwrap();
    assert_eq!(d, build());
    assert_eq!(d.rows, 5000);
    // Spot checks of the decoded values.
    let svc = d.get(&StatField::Service).unwrap();
    assert!(svc.exact);
    assert_eq!((svc.values, svc.ndv), (5000, 3));
    assert_eq!(svc.eq_rows(str_hash("db")), 1667.0);
    let status = d.get(&StatField::Attr("status".into())).unwrap();
    assert_eq!(
        status.eq_rows(value_hash(&Value::Int(200)).unwrap()),
        2500.0
    );
    let x = d
        .get(&StatField::Attr("x".into()))
        .unwrap()
        .hist
        .clone()
        .unwrap();
    assert_eq!(x.count, 5000, "all values counted, bounds from the sample");
    assert_eq!(x.bounds.last(), Some(&(4999.0 / 7.0)));
    assert_eq!(status.hist.as_ref().unwrap().kind, HistKind::Numbers);
    let trace = d.get(&StatField::TraceId).unwrap();
    assert!(!trace.exact, "5000 distinct values: summarized");
    assert!((trace.ndv as f64 - 5000.0).abs() < 5000.0 * 0.13);
    let at = d.get(&StatField::Attr("at".into())).unwrap();
    assert_eq!(at.values, 1000);
    assert_eq!(at.hist.as_ref().unwrap().kind, HistKind::Timestamps);
    assert_eq!(at.hist.as_ref().unwrap().bounds.first(), Some(&0.0));
    assert!(d.get(&StatField::Resource("host".into())).is_some());
    assert!(d.event_time.is_some());
}
