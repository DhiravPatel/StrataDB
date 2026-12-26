//! What the per-segment index builders read: a segment's rows, with the
//! attribute values grouped by key.
//!
//! A flush, a compaction and an index check build four extensions (Bloom,
//! trigram, statistics, distributions) from the same rows. Grouping the
//! attribute maps once spares each of them its own walk over every map and
//! its own key lookups, and lets it work through one field at a time.
//! Nothing is copied: keys and values are borrowed from the rows (one
//! pointer per attribute value).

use std::collections::{BTreeMap, HashMap};

use stratadb_schema::Value;

use crate::stats::StatField;
use crate::RowRef;

/// The values of one attribute key, in row order. Rows without the key have
/// no entry.
#[derive(Debug)]
pub(crate) struct KeyValues<'a> {
    pub key: &'a str,
    pub values: Vec<&'a Value>,
}

/// Rows to index (see the module docs).
#[derive(Debug)]
pub struct IndexInput<'a> {
    pub(crate) rows: &'a [RowRef<'a>],
    /// Sorted by key, like every key list below.
    pub(crate) attributes: Vec<KeyValues<'a>>,
    pub(crate) resources: Vec<KeyValues<'a>>,
}

impl<'a> IndexInput<'a> {
    pub fn new(rows: &'a [RowRef<'a>]) -> Self {
        let mut attributes = Grouper::default();
        let mut resources = Grouper::default();
        for r in rows {
            attributes.add(r.event.attributes);
            resources.add(r.event.resource_attributes);
        }
        IndexInput {
            rows,
            attributes: attributes.finish(),
            resources: resources.finish(),
        }
    }

    /// The `max` most frequent attribute keys, and as many resource keys,
    /// with their values.
    pub(crate) fn frequent_keys(&self, max: usize) -> Vec<(StatField, &[&'a Value])> {
        let attr = |c: &KeyValues<'_>| StatField::Attr(c.key.to_owned());
        let resource = |c: &KeyValues<'_>| StatField::Resource(c.key.to_owned());
        let attributes = most_frequent(&self.attributes, max).into_iter();
        let resources = most_frequent(&self.resources, max).into_iter();
        attributes
            .map(|c| (attr(c), &c.values[..]))
            .chain(resources.map(|c| (resource(c), &c.values[..])))
            .collect()
    }
}

/// The values of `key`; empty when no row has it.
pub(crate) fn values_of<'a, 'b>(cols: &'b [KeyValues<'a>], key: &str) -> &'b [&'a Value] {
    match cols.binary_search_by(|c| c.key.cmp(key)) {
        Ok(i) => &cols[i].values,
        Err(_) => &[],
    }
}

/// The `max` most frequent keys (ties by name).
fn most_frequent<'a, 'b>(cols: &'b [KeyValues<'a>], max: usize) -> Vec<&'b KeyValues<'a>> {
    let mut v: Vec<&KeyValues<'a>> = cols.iter().collect();
    if v.len() > max {
        v.sort_by(|a, b| {
            let by_count = b.values.len().cmp(&a.values.len());
            by_count.then(a.key.cmp(b.key))
        });
        v.truncate(max);
    }
    v
}

/// Up to eight bytes as a little-endian number, zero-padded.
#[inline]
pub(crate) fn short_word(b: &[u8]) -> u64 {
    if let Some(w) = b.first_chunk::<8>() {
        return u64::from_le_bytes(*w);
    }
    let n = b.len();
    if let (Some(a), Some(z)) = (b.first_chunk::<4>(), b.last_chunk::<4>()) {
        // The two halves overlap in equal bytes.
        let (a, z) = (u32::from_le_bytes(*a), u32::from_le_bytes(*z));
        return u64::from(a) | u64::from(z) << (8 * (n - 4));
    }
    match b {
        [] => 0,
        [a] => u64::from(*a),
        [a, z] => u64::from(u16::from_le_bytes([*a, *z])),
        [a, y, z, ..] => u64::from(u32::from_le_bytes([*a, *y, *z, 0])),
    }
}

/// `a == b`, without a call for the short keys attributes have.
#[inline]
fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() || a.len() > 16 {
        return a == b;
    }
    match (a.last_chunk::<8>(), b.last_chunk::<8>()) {
        (Some(x), Some(y)) => x == y && short_word(a) == short_word(b),
        _ => short_word(a) == short_word(b),
    }
}

#[derive(Default)]
struct Grouper<'a> {
    cols: Vec<KeyValues<'a>>,
    index: HashMap<&'a str, usize, ahash::RandomState>,
    /// `next[0]` is the column of the first key of the previous row and
    /// `next[c + 1]` the column that last followed column `c`. Rows of a log
    /// share few key sets, so this guess is nearly always right.
    next: Vec<usize>,
}

impl<'a> Grouper<'a> {
    fn add(&mut self, map: &'a BTreeMap<String, Value>) {
        let mut at = 0;
        for (k, v) in map {
            let guess = self.next.get(at).copied().unwrap_or(usize::MAX);
            let c = match self.cols.get_mut(guess) {
                Some(col) if same(col.key.as_bytes(), k.as_bytes()) => {
                    col.values.push(v);
                    guess
                }
                _ => self.add_unexpected(at, k, v),
            };
            at = c + 1;
        }
    }

    #[cold]
    fn add_unexpected(&mut self, at: usize, k: &'a str, v: &'a Value) -> usize {
        let new = self.cols.len();
        let c = *self.index.entry(k).or_insert(new);
        if c == new {
            self.cols.push(KeyValues {
                key: k,
                values: Vec::new(),
            });
            self.next.resize(new + 2, usize::MAX);
        }
        self.cols[c].values.push(v);
        self.next[at] = c;
        c
    }

    fn finish(mut self) -> Vec<KeyValues<'a>> {
        self.cols.sort_unstable_by(|a, b| a.key.cmp(b.key));
        self.cols
    }
}

/// Random events for comparing the index builders with their references.
#[cfg(test)]
pub(crate) mod testgen {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use proptest::collection::{btree_map, vec};
    use proptest::option;
    use proptest::prelude::*;
    use stratadb_common::TenantId;
    use stratadb_schema::{Event, Value};

    use crate::RowRef;

    /// Events are slow to generate.
    pub fn config() -> ProptestConfig {
        ProptestConfig::with_cases(64)
    }

    /// Empty, prefixes of each other, around the lengths [`super::same`]
    /// treats differently, and not ASCII.
    pub const KEYS: [&str; 12] = [
        "",
        "k",
        "k\0",
        "ab",
        "user_id",
        "user_ie",
        "trace.id",
        "http.status_code",
        "http.status_codf",
        "http.request.header",
        "http.request.headfr",
        "schl\u{fc}ssel",
    ];

    /// Few distinct strings, any text, case folds that change the byte
    /// length or lead into ASCII, and tails around the 64-byte prefix cut.
    pub fn text() -> impl Strategy<Value = String> {
        prop_oneof![
            "[ab]{0,3}",
            "[a-zA-Z0-9 _:.]{0,40}",
            "[aAkK\u{212a}\u{130}\u{c9}\u{e9}\u{df}\u{65e5}\u{1f600} ]{0,12}",
            any::<String>(),
            "[ab]{0,4}".prop_map(|t| format!("{}{t}", "p".repeat(62))),
        ]
    }

    pub fn value() -> impl Strategy<Value = Value> {
        prop_oneof![
            4 => text().prop_map(Value::String),
            1 => Just(Value::Null),
            1 => any::<bool>().prop_map(Value::Bool),
            2 => (-3i64..3).prop_map(Value::Int),
            1 => any::<i64>().prop_map(Value::Int),
            1 => (u64::MAX - 3..=u64::MAX).prop_map(Value::UInt),
            1 => any::<f64>().prop_map(Value::Float),
            1 => proptest::sample::select(vec![0.0, -0.0, f64::NAN, f64::INFINITY, 1.5])
                .prop_map(Value::Float),
            1 => (-3i64..3).prop_map(Value::Timestamp),
            1 => any::<i64>().prop_map(Value::Timestamp),
            1 => vec(0u8..3, 0..70).prop_map(Value::Bytes),
            1 => Just(Value::List(vec![Value::Int(1)])),
            1 => Just(Value::Map(Default::default())),
        ]
    }

    fn attributes() -> impl Strategy<Value = std::collections::BTreeMap<String, Value>> {
        let few = || btree_map(proptest::sample::select(&KEYS[..]), value(), 0..8);
        let few = few().prop_map(|m| m.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
        // Enough keys to exceed every per-scope limit across the rows.
        let many = (0usize..100, 0usize..400).prop_map(|(a, n)| {
            let key = |i| (format!("k{i:03}"), Value::Int(i as i64 % 7));
            (a..a + n).map(key).collect()
        });
        prop_oneof![15 => few, 1 => many]
    }

    pub fn events() -> impl Strategy<Value = Vec<Event>> {
        let id = || option::of(text());
        let event = (
            (id(), id(), id(), id(), id()),
            option::of(value()),
            (any::<i64>(), -5i64..5),
            attributes(),
            attributes(),
        );
        vec(event, 0..20).prop_map(|rows| {
            let t = TenantId::new("t").unwrap();
            let event = |(ids, body, (at, ingest), attrs, res)| {
                let mut e = Event::new(t.clone(), at, ingest);
                (
                    e.service,
                    e.severity_text,
                    e.trace_id,
                    e.span_id,
                    e.event_id,
                ) = ids;
                e.body = body;
                e.attributes = attrs;
                e.resource_attributes = res;
                e
            };
            rows.into_iter().map(event).collect()
        })
    }

    pub fn rows<'a>(events: &'a [Event]) -> Vec<RowRef<'a>> {
        let row = |(i, event): (usize, &'a Event)| RowRef {
            seq: 1,
            idx: i as u32,
            event: event.into(),
        };
        events.iter().enumerate().map(row).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// `f64` bits, so that NaN equals itself and the zeros differ.
    fn show(v: &Value) -> String {
        match v {
            Value::Float(x) => format!("f{:x}", x.to_bits()),
            v => format!("{v:?}"),
        }
    }

    proptest! {
        #![proptest_config(testgen::config())]

        /// Grouping equals collecting every map into one ordered map.
        #[test]
        fn grouping_matches_an_ordered_map(events in testgen::events()) {
            let rows = testgen::rows(&events);
            let input = IndexInput::new(&rows);
            let mut want: [BTreeMap<&str, Vec<String>>; 2] = Default::default();
            for e in &events {
                for (m, w) in [&e.attributes, &e.resource_attributes].into_iter().zip(&mut want) {
                    for (k, v) in m {
                        w.entry(k).or_default().push(show(v));
                    }
                }
            }
            for (cols, want) in [&input.attributes, &input.resources].into_iter().zip(&want) {
                let got: Vec<(&str, Vec<String>)> = cols
                    .iter()
                    .map(|c| (c.key, c.values.iter().map(|v| show(v)).collect()))
                    .collect();
                let w: Vec<(&str, Vec<String>)> = want.clone().into_iter().collect();
                prop_assert_eq!(&got, &w);
                for k in testgen::KEYS {
                    prop_assert_eq!(values_of(cols, k).len(), want.get(k).map_or(0, Vec::len));
                }
                for max in [0, 1, 3, 1000] {
                    let mut top: Vec<(&str, usize)> = w.iter().map(|(k, v)| (*k, v.len())).collect();
                    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
                    top.truncate(max);
                    top.sort_unstable();
                    let mut got: Vec<(&str, usize)> =
                        most_frequent(cols, max).iter().map(|c| (c.key, c.values.len())).collect();
                    got.sort_unstable();
                    prop_assert_eq!(got, top);
                }
            }
        }

        #[test]
        fn short_words_and_equality(
            a in proptest::collection::vec(0u8..3, 0..24),
            b in proptest::collection::vec(0u8..3, 0..24),
            flip in any::<usize>(),
        ) {
            let mut w = [0u8; 8];
            let n = a.len().min(8);
            w[..n].copy_from_slice(&a[..n]);
            prop_assert_eq!(short_word(&a), u64::from_le_bytes(w));
            prop_assert!(same(&a, &a));
            prop_assert_eq!(same(&a, &b), a == b);
            if !a.is_empty() {
                let mut c = a.clone();
                c[flip % a.len()] ^= 0x80;
                prop_assert!(!same(&a, &c));
            }
        }
    }
}
