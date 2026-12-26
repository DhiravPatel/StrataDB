#![allow(clippy::disallowed_methods)] // tests damage files on purpose, bypassing the I/O engine

use std::collections::BTreeSet;

use proptest::prelude::*;
use proptest::sample::Index;
use stratadb_common::codec::Encoder;
use stratadb_common::{ErrorKind, TenantId};
use stratadb_schema::codec::{encode_map, encode_value};
use stratadb_schema::Event;

use super::*;
use crate::columns::project_map_keys;
use crate::{write_segment, RowRef};

fn arb_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        4 => "[a-z]{0,8}".prop_map(Value::String),
        1 => ".{0,6}".prop_map(Value::String),
        1 => Just(Value::Null),
        1 => any::<i64>().prop_map(Value::Int),
        1 => any::<f64>().prop_map(Value::Float),
        1 => prop::collection::vec(any::<u8>(), 0..5).prop_map(Value::Bytes),
        1 => prop::collection::btree_map("[ab]", any::<u64>().prop_map(Value::UInt), 0..3)
            .prop_map(Value::Map),
    ]
}

fn arb_map() -> impl Strategy<Value = BTreeMap<String, Value>> {
    let key = prop::sample::select(vec!["", "a", "b", "code", "x.y"]);
    prop::collection::btree_map(key.prop_map(str::to_owned), arb_value(), 0..5)
}

fn arb_damage() -> impl Strategy<Value = Option<(Index, u8)>> {
    prop::option::of((any::<Index>(), prop_oneof![any::<u8>(), 0u8..10]))
}

fn damage(buf: &mut [u8], d: &Option<(Index, u8)>) {
    if let (Some((i, b)), false) = (d, buf.is_empty()) {
        buf[i.index(buf.len())] = *b;
    }
}

fn picked(mask: &[bool], rows: usize) -> Vec<u32> {
    (0..rows as u32)
        .filter(|i| mask[*i as usize % mask.len()])
        .collect()
}

/// Also how values are compared: as encoded, NaN equals itself.
fn encode_values(rows: &[Option<Value>]) -> Vec<u8> {
    let mut e = Encoder::new();
    for v in rows {
        e.put_u8(u8::from(v.is_some()));
        if let Some(v) = v {
            encode_value(&mut e, v);
        }
    }
    e.into_inner()
}

fn encode_maps(maps: &[BTreeMap<String, Value>]) -> Vec<u8> {
    let mut e = Encoder::new();
    maps.iter().for_each(|m| encode_map(&mut e, m));
    e.into_inner()
}

/// The selected rows of a column decoded whole.
fn only<T: Clone + Default>(all: &[T], sel: &[u32]) -> Vec<T> {
    let mut out = vec![T::default(); all.len()];
    for i in sel {
        out[*i as usize] = all[*i as usize].clone();
    }
    out
}

/// A column as values, whatever its form.
fn as_values(c: &Column) -> Vec<Option<Value>> {
    let string = |s: Option<&str>| s.map(|s| Value::String(s.to_owned()));
    match c {
        Column::Text(t) => (0..t.len()).map(|i| string(t.get(i))).collect(),
        Column::Data(ColumnData::Values(v)) => v.to_vec(),
        Column::Data(ColumnData::Strs(v)) => (0..v.len()).map(|i| string(v.get(i))).collect(),
        other => panic!("not values: {other:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1500))]

    /// Selected decoding of an `OptValue` chunk equals decoding it whole:
    /// the same values, or an error for the same chunks.
    #[test]
    fn selected_values_equal_decoding(
        rows in prop::collection::vec(prop::option::of(arb_value()), 1..10),
        hurt in arb_damage(),
        mask in prop::collection::vec(any::<bool>(), 1..10),
        text in any::<bool>(),
        some in any::<bool>(),
    ) {
        let mut buf = encode_values(&rows);
        damage(&mut buf, &hurt);
        let want = decode_column(ColumnId::Body, Encoding::OptValue, &buf, rows.len());
        let sel = match some {
            true => picked(&mask, rows.len()),
            false => (0..rows.len() as u32).collect(),
        };
        let hint = Select { rows: some.then_some(&sel[..]), text };
        let got = values(buf, rows.len(), &hint);
        prop_assert_eq!(got.is_ok(), want.is_ok());
        if let (Ok(got), Ok(ColumnData::Values(want))) = (got, want) {
            prop_assert!(text || matches!(got, Column::Data(_)));
            prop_assert_eq!(encode_values(&as_values(&got)), encode_values(&only(&want, &sel)));
        }
    }

    /// Whole maps of selected rows equal decoding every map and adding
    /// every shredded value; a key found in both places is reported even in
    /// a row nobody asked for.
    #[test]
    fn selected_maps_equal_decoding(
        maps in prop::collection::vec(arb_map(), 1..8),
        shredded in prop::collection::btree_map(
            prop::sample::select(vec!["b", "code", "z"]).prop_map(str::to_owned),
            prop::collection::vec(prop::option::weighted(0.4, arb_value()), 8),
            0..3,
        ),
        clash in any::<bool>(),
        hurt in prop::option::weighted(0.4, (any::<Index>(), any::<Index>(), any::<u8>())),
        mask in prop::collection::vec(any::<bool>(), 1..10),
    ) {
        let mut maps = maps;
        let n = maps.len();
        for (k, col) in shredded.iter().filter(|_| !clash) {
            for (m, v) in maps.iter_mut().zip(col) {
                if v.is_some() {
                    m.remove(k);
                }
            }
        }
        let mut chunks = vec![encode_maps(&maps)];
        chunks.extend(shredded.values().map(|col| encode_values(&col[..n])));
        if let Some((c, i, b)) = hurt {
            let c = c.index(chunks.len());
            damage(&mut chunks[c], &Some((i, b)));
        }
        let sel = picked(&mask, n);
        let twice = || Err(Error::corruption("map", "twice"));

        let whole = || -> Result<Maps> {
            let mut all = decode_column(ColumnId::Attributes, Encoding::Map, &chunks[0], n)?
                .into_maps()?;
            for (k, chunk) in shredded.keys().zip(&chunks[1..]) {
                let col = decode_column(ColumnId::Body, Encoding::OptValue, chunk, n)?;
                for (m, v) in all.iter_mut().zip(col.into_values()?) {
                    if v.is_some_and(|v| m.insert(k.clone(), v).is_some()) {
                        return twice();
                    }
                }
            }
            Ok(all)
        };
        let selected = || -> Result<Maps> {
            let index = KeyIndex::new(shredded.keys().map(String::as_str));
            let (mut maps, both) = map_rows(&chunks[0], n, &sel, &index)?;
            for (i, (k, chunk)) in shredded.keys().zip(&chunks[1..]).enumerate() {
                if merge_key(chunk, &mut maps, &sel, k, clashes(&both, i))? {
                    return twice();
                }
            }
            Ok(maps)
        };
        let (want, got) = (whole(), selected());
        prop_assert_eq!(want.is_ok(), got.is_ok(), "{:?} {:?}", want, got);
        if let (Ok(want), Ok(got)) = (want, got) {
            prop_assert_eq!(encode_maps(&got), encode_maps(&only(&want, &sel)));
        }
    }

    /// Projecting keys for selected rows equals projecting them for all.
    #[test]
    fn selected_projection_equals_projection(
        maps in prop::collection::vec(arb_map(), 1..8),
        keys in prop::collection::btree_set(
            prop::sample::select(vec!["", "a", "code", "none"]).prop_map(str::to_owned),
            1..4,
        ),
        hurt in arb_damage(),
        mask in prop::collection::vec(any::<bool>(), 1..10),
    ) {
        let keys: Vec<String> = keys.into_iter().collect();
        let mut buf = encode_maps(&maps);
        damage(&mut buf, &hurt);
        let sel = picked(&mask, maps.len());
        let want = project_map_keys(&buf, maps.len(), &keys);
        let got = project_rows(&buf, maps.len(), &keys, &sel);
        prop_assert_eq!(want.is_ok(), got.is_ok());
        if let (Ok(want), Ok(got)) = (want, got) {
            for (w, g) in want.iter().zip(&got) {
                prop_assert_eq!(encode_values(g), encode_values(&only(w, &sel)));
            }
        }
    }
}

fn event(i: usize) -> Event {
    let mut e = Event::new(TenantId::new("t").unwrap(), 1_000 + i as i64, 1);
    e.trace_id = (!i.is_multiple_of(7)).then(|| format!("{i:032x}"));
    e.event_id = Some(format!("e{i}"));
    e.service = Some(format!("svc{}", i % 3));
    e.body = match i % 50 {
        0 => None,
        // One value in fifty is not a string.
        7 => Some(Value::Int(i as i64)),
        _ => Some(Value::String(format!("message {i} \u{e9}"))),
    };
    e.attributes
        .insert("user".into(), Value::String(format!("u{}", i % 11)));
    e.attributes.insert("ms".into(), Value::Float(i as f64));
    if i.is_multiple_of(40) {
        e.attributes.insert("rare".into(), Value::Bool(true));
    }
    e.resource_attributes
        .insert("host".into(), Value::String("h".into()));
    e
}

fn segment(dir: &std::path::Path, n: usize) -> SegmentReader {
    let events: Vec<Event> = (0..n).map(event).collect();
    let mut rows: Vec<RowRef<'_>> = events
        .iter()
        .enumerate()
        .map(|(i, event)| RowRef {
            seq: 1 + i as u64,
            idx: 0,
            event: event.into(),
        })
        .collect();
    let t = TenantId::new("t").unwrap();
    let w = write_segment(&dir.join("s.sseg"), 1, &t, &mut rows, 0).unwrap();
    SegmentReader::open(&w.path).unwrap()
}

#[test]
fn selected_reads_of_a_segment_equal_whole_reads() {
    let dir = tempfile::tempdir().unwrap();
    let n = 900;
    let r = segment(dir.path(), n);
    assert!(r.footer().shredded(Scope::Attributes, "user").is_some());
    assert!(r.footer().shredded(Scope::Attributes, "rare").is_none());
    let all: Vec<u32> = (0..n as u32).collect();
    let strings: Vec<u32> = (0..n as u32).filter(|i| i % 50 != 7).collect();
    let selections = [
        None,
        Some(vec![]),
        Some(vec![0]),
        Some(vec![3, 57, 899]),
        Some(strings),
        Some(all.clone()),
    ];
    let keys = ["ms", "none", "rare", "user"].map(String::from);
    let mut texts = BTreeSet::new();
    for rows in &selections {
        let sel = rows.as_deref().unwrap_or(&all);
        for text in [false, true] {
            let hint = Select {
                rows: rows.as_deref(),
                text,
            };
            for id in ColumnId::ALL {
                let whole = r.read_column(id).unwrap();
                let got = r.read_column_select(id, &hint).unwrap();
                if matches!(got, Column::Text(_)) {
                    assert!(text);
                    texts.insert(id);
                }
                match (&whole, &got) {
                    (ColumnData::Maps(w), Column::Data(ColumnData::Maps(g))) => {
                        assert_eq!(**g, only(w, sel), "{id:?}");
                    }
                    // Cheap to decode, or nothing left out: whole.
                    (w, Column::Data(g)) if w == g => {}
                    (w, g) => {
                        let w = as_values(&Column::Data(w.clone()));
                        assert_eq!(as_values(g), only(&w, sel), "{id:?} {rows:?}");
                    }
                }
            }
            let (whole, bytes) = r.read_map_keys(Scope::Attributes, &keys).unwrap();
            let (got, got_bytes) = r
                .read_map_keys_select(Scope::Attributes, &keys, &hint)
                .unwrap();
            assert_eq!((bytes, whole.len()), (got_bytes, got.len()));
            for (w, g) in whole.iter().zip(&got) {
                assert_eq!(as_values(g), only(w, sel));
            }
            assert_eq!(matches!(got[3], Column::Text(_)), text);
            for (key, w) in [("user", &whole[3]), ("ms", &whole[0])] {
                let c = r.footer().shredded(Scope::Attributes, key).unwrap();
                let got = match r.read_shredded_encoded(c, &hint).unwrap() {
                    // Numbers are text only when none of them is used.
                    Encoded::Text(t) => {
                        assert!(text && (key == "user" || sel.is_empty()));
                        as_values(&Column::Text(t))
                    }
                    Encoded::Values(v) => (0..n).map(|i| v.value(i).unwrap()).collect(),
                };
                assert_eq!(only(&got, sel), only(w, sel), "{key}");
            }
        }
    }
    let ids = [ColumnId::TraceId, ColumnId::SpanId, ColumnId::EventId];
    assert_eq!(
        texts,
        ids.into_iter()
            .chain([ColumnId::Body])
            .collect::<BTreeSet<_>>()
    );
    let bad = Select {
        rows: Some(&[900]),
        text: true,
    };
    assert!(r.read_column_select(ColumnId::Body, &bad).is_err());
    assert!(r
        .read_map_keys_select(Scope::Attributes, &keys, &bad)
        .is_err());
}

/// A flipped byte of a chunk fails every selected read of the chunk, even
/// when no row of it is selected.
#[test]
fn a_damaged_chunk_fails_selected_reads() {
    let dir = tempfile::tempdir().unwrap();
    let r = segment(dir.path(), 300);
    let path = r.path().to_owned();
    let clean = std::fs::read(&path).unwrap();
    let mut chunks = Vec::new();
    for id in [ColumnId::TraceId, ColumnId::Body, ColumnId::Attributes] {
        let m = r.footer().column(id).unwrap();
        chunks.push((id, m.offset, m.len));
    }
    for c in &r.footer().shredded {
        if c.scope == Scope::Attributes {
            chunks.push((ColumnId::Attributes, c.offset, c.len));
        }
    }
    drop(r);
    assert!(chunks.len() > 3);
    for (id, offset, len) in chunks {
        for at in [0, len / 2, len - 1] {
            let mut bytes = clean.clone();
            bytes[(offset + at) as usize] ^= 0x20;
            std::fs::write(&path, &bytes).unwrap();
            let r = SegmentReader::open(&path).unwrap();
            for rows in [&[][..], &[5]] {
                for text in [false, true] {
                    let hint = Select {
                        rows: Some(rows),
                        text,
                    };
                    let e = r.read_column_select(id, &hint).unwrap_err();
                    assert_eq!(e.kind(), ErrorKind::Corruption, "{id:?}: {e}");
                }
            }
        }
    }
}
