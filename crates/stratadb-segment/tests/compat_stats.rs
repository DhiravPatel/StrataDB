//! Column statistics extension v1 (footer tag 4, ADR-0048) against a
//! committed golden encoding, `tests/fixtures/column-stats-v1/stats.bin`.
//!
//! - **Decoding:** the fixture must decode to exactly the statistics below.
//! - **Encoding:** today's writer must produce exactly the fixture's bytes
//!   for the same rows; a different encoding needs a new extension version.
//!
//! **Never regenerate it to make a failing test pass**: a failure is a
//! compatibility break.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::disallowed_methods)] // test code; reads and writes the fixture file directly

use std::path::{Path, PathBuf};

use stratadb_common::TenantId;
use stratadb_schema::{Event, Value};
use stratadb_segment::stats::{Cmp, StatField, StatsSet, EXT_STATS, PREFIX};
use stratadb_segment::RowRef;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/column-stats-v1/stats.bin")
}

/// Rows exercising every field kind and flag.
fn events() -> Vec<Event> {
    let t = TenantId::new("fixture").unwrap();
    let long = "z".repeat(PREFIX + 10);
    (0..8i64)
        .map(|i| {
            let mut e = Event::new(
                t.clone(),
                1_700_000_000_000_000_000 + i,
                1_700_000_000_000_000_100 + i,
            );
            e.service = Some(["api", "db"][(i % 2) as usize].to_owned());
            e.severity_text = (i % 3 == 0).then(|| "warn".to_owned());
            e.trace_id = Some(format!("{i:032x}"));
            e.body = Some(match i {
                0 => Value::String(long.clone()),
                1 => Value::Null,
                2 => Value::Int(-(1 << 40)),
                3 => Value::Float(f64::NAN),
                4 => Value::Bool(true),
                5 => Value::Bytes(vec![0, 255, i as u8]),
                6 => Value::List(vec![Value::Int(1)]),
                _ => Value::Timestamp(-5),
            });
            e.attributes
                .insert("n".into(), Value::Float(i as f64 * 1.5 - 3.0));
            e.attributes
                .insert("u".into(), Value::UInt(u64::MAX - i as u64));
            if i % 2 == 0 {
                e.attributes.insert("flag".into(), Value::Bool(i % 4 == 0));
            }
            e.resource_attributes
                .insert("host".into(), Value::String(format!("h{}", i % 3)));
            e
        })
        .collect()
}

fn build() -> StatsSet {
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
    StatsSet::build(&rows)
}

#[test]
#[ignore = "writes the golden fixture; run only when intentionally creating a NEW extension version"]
fn regenerate_column_stats_v1_fixture() {
    let path = fixture();
    assert!(!path.exists(), "fixture exists; never regenerate it");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, build().to_extension().data).unwrap();
}

#[test]
fn the_v1_fixture_decodes_exactly_and_the_writer_is_unchanged() {
    let bytes = std::fs::read(fixture()).unwrap();
    let ext = build().to_extension();
    assert_eq!(ext.tag, EXT_STATS);
    assert!(!ext.required, "optional: older readers ignore it");
    assert_eq!(
        ext.data, bytes,
        "the writer's encoding changed: bump the extension version"
    );
    let s = StatsSet::decode(&bytes).unwrap();
    assert_eq!(s, build());
    assert_eq!(s.rows, 8);
    // Spot checks of the decoded values.
    let svc = s.get(&StatField::Service).unwrap();
    assert_eq!(
        (svc.present, svc.str.clone()),
        (8, Some((b"api".to_vec(), b"db".to_vec())))
    );
    let body = s.get(&StatField::Body).unwrap();
    assert_eq!((body.present, body.nulls), (8, 1));
    assert!(body.has_nan && body.has_true && body.has_list && !body.has_false);
    assert_eq!(body.str.as_ref().unwrap().0.len(), PREFIX);
    assert!(!body.str_max_exact);
    assert_eq!(body.num, Some((-(1i64 << 40) as f64, -(1i64 << 40) as f64)));
    assert_eq!(body.ts, Some((-5, -5)));
    assert_eq!(body.bytes, Some((vec![0, 255, 5], vec![0, 255, 5])));
    let sev = s.get(&StatField::SeverityText).unwrap();
    assert_eq!(sev.present, 3);
    assert_eq!(
        s.get(&StatField::IngestTime).unwrap().ts,
        Some((1_700_000_000_000_000_100, 1_700_000_000_000_000_107))
    );
    assert_eq!(
        s.get(&StatField::Attr("n".into())).unwrap().num,
        Some((-3.0, 7.5))
    );
    let flag = s.get(&StatField::Attr("flag".into())).unwrap();
    assert_eq!(
        (flag.present, flag.has_true, flag.has_false),
        (4, true, true)
    );
    assert!(s.get(&StatField::Resource("host".into())).is_some());
    assert!(!s.may_match(&StatField::Service, Cmp::Eq, &Value::from("web")));
}
