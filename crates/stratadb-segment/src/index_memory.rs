//! How much memory building a segment's index extensions takes, beyond the
//! rows themselves: Bloom filters, trigram filters, statistics and value
//! distributions, with the grouping of attributes they share
//! ([`crate::index_input`]).
//!
//! The estimate is what the caller reserves before it builds (ADR-0030,
//! ADR-0071). It follows the builders' structures: growing vectors hold up to
//! twice their content, and a third copy while they move; hash tables are at
//! most 7/8 and at least 7/16 full, and keep the old table while they grow.
//! It is linear in the rows, so the estimate of a merge is at least that of
//! any part of it. `tests/index_memory.rs` compares it with what the process
//! really allocates.

use crate::bloom::MAX_ITEMS;
use crate::ngram::MAX_GRAMS;
use crate::sketch::MAX_SKETCH_KEYS;
use crate::stats::MAX_KEYS;
use crate::{Footer, KeySet, RowRef, Scope};

/// Bytes per entry of a growing vector and of a growing hash table (one
/// control byte per slot), as multiples of the entry size.
const VEC_GROWTH: u64 = 3;
const TABLE_GROWTH_NUM: u64 = 7;
const TABLE_GROWTH_DEN: u64 = 2;

/// Folded trigrams of printable ASCII text (69 characters, tab, line breaks).
const ASCII_GRAMS: u64 = 72 * 72 * 72;
/// The bitmap of ASCII windows.
const ASCII_BITMAP: u64 = 1 << 18;
/// Most a value distribution or the statistics of one field hold.
const FIELD_MAX: u64 = 36 << 10;
const FIELD_MIN: u64 = 2 << 10;

/// What the memory of the index builders depends on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexLoad {
    pub rows: u64,
    /// Attribute and resource attribute values.
    pub values: u64,
    /// Attribute and resource keys, as far as known.
    pub keys: u64,
    /// Bytes of string bodies.
    pub text_bytes: u64,
    /// The part of `text_bytes` in bodies that are not pure ASCII.
    pub wide_text_bytes: u64,
}

/// Which indexes are built.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexKinds {
    /// Fields with a Bloom filter (0: none are built).
    pub bloom_fields: u64,
    /// Trigram filters on `body` and on this many attributes.
    pub ngram_body: bool,
    pub ngram_attributes: u64,
    /// Column statistics or value distributions.
    pub summaries: bool,
}

impl IndexLoad {
    /// The load of rows in memory.
    pub fn of_rows(rows: &[RowRef<'_>]) -> Self {
        let mut l = IndexLoad {
            rows: rows.len() as u64,
            ..Default::default()
        };
        let (mut attrs, mut res) = (0, 0);
        for r in rows {
            let (a, b) = (r.event.attributes.len(), r.event.resource_attributes.len());
            attrs = attrs.max(a);
            res = res.max(b);
            l.values += (a + b) as u64;
            if let Some(s) = r.event.body.and_then(stratadb_schema::Value::as_str) {
                l.text_bytes += s.len() as u64;
                if !s.is_ascii() {
                    l.wide_text_bytes += s.len() as u64;
                }
            }
        }
        l.keys = (attrs + res) as u64;
        l
    }

    /// The load of a stored segment's rows, from its footer alone: the values
    /// of shredded keys are counted; an entry of a residual map takes at
    /// least 8 bytes in practice (key, type and value).
    pub fn of_footer(f: &Footer) -> Self {
        let raw = |id| f.column(id).map_or(0, |c| c.raw_len);
        let shredded = f.shredded.iter();
        let shredded: u64 = shredded
            .map(|c| f.row_count.saturating_sub(c.missing))
            .sum();
        let maps = raw(crate::ColumnId::Attributes) + raw(crate::ColumnId::ResourceAttributes);
        let keys = |k: &KeySet, scope: Scope| match k {
            KeySet::Exact(s) => s
                .len()
                .max(f.shredded.iter().filter(|c| c.scope == scope).count()),
            KeySet::Overflow => MAX_KEYS,
        };
        IndexLoad {
            rows: f.row_count,
            values: shredded.saturating_add(maps / 8),
            keys: (keys(&f.attribute_keys, Scope::Attributes)
                + keys(&f.resource_keys, Scope::Resource)) as u64,
            text_bytes: raw(crate::ColumnId::Body),
            wide_text_bytes: 0,
        }
    }

    /// The load of both.
    pub fn plus(self, o: IndexLoad) -> Self {
        IndexLoad {
            rows: self.rows.saturating_add(o.rows),
            values: self.values.saturating_add(o.values),
            keys: self.keys.max(o.keys),
            text_bytes: self.text_bytes.saturating_add(o.text_bytes),
            wide_text_bytes: self.wide_text_bytes.saturating_add(o.wide_text_bytes),
        }
    }

    /// Bytes allocated at the peak of building `kinds`. The builders run one
    /// after the other, so only the largest counts, plus what each leaves
    /// behind (the filters, and their encoded form).
    pub fn memory_bytes(&self, kinds: &IndexKinds) -> u64 {
        let table = |n: u64, slot: u64| n * (slot + 1) * TABLE_GROWTH_NUM / TABLE_GROWTH_DEN;
        let vec = |n: u64, item: u64| n * item * VEC_GROWTH;
        // 9.6 bits per item, decoded and (in a growing buffer) encoded.
        let filter = |n: u64| n * 12 / 10 * (1 + VEC_GROWTH);
        if *kinds == IndexKinds::default() {
            return 0;
        }

        let input = vec(self.values, 8);
        let items = self.rows.min(MAX_ITEMS as u64);
        let (mut bloom, mut kept) = (0, 0);
        if kinds.bloom_fields > 0 {
            bloom = table(items, 24) + vec(items, 8);
            kept += filter(items) * kinds.bloom_fields;
        }
        // Every byte of text starts at most one window.
        let mut ngram = 0;
        let mut grams = |ascii: u64, wide: u64| {
            let wide = wide.min(MAX_GRAMS as u64);
            let windows = ascii.min(ASCII_GRAMS) + wide;
            ngram = ngram.max(ASCII_BITMAP + vec(windows, 12) + table(wide, 8));
            kept += filter(windows);
        };
        if kinds.ngram_body {
            let ascii = self.text_bytes.saturating_sub(self.wide_text_bytes);
            grams(ascii, self.wide_text_bytes);
        }
        for _ in 0..kinds.ngram_attributes {
            // Their text is not measured: 16 new windows per row.
            grams(self.rows.saturating_mul(16), 0);
        }
        let mut summaries = 0;
        if kinds.summaries {
            let fields = 6 + self.keys.min(2 * MAX_SKETCH_KEYS as u64);
            let one = FIELD_MIN + self.rows.saturating_mul(96);
            summaries = fields * one.min(FIELD_MAX);
        }
        input + kept + bloom.max(ngram).max(summaries)
    }
}
