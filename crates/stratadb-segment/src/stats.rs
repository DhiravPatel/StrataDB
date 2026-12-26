//! Per-segment column statistics (spec STRATA-ARCH-08-007, STRATA-SYS-14-003;
//! ADR-0048). Footer extension tag 4, optional: readers that do not know it
//! ignore it, so segment format versions are unchanged.
//!
//! **What is recorded.** For every top-level field the footer does not
//! already describe (service, severity text, trace/span/event id, body,
//! ingest time) and for up to [`MAX_KEYS`] attribute and resource keys (the
//! most frequent, ties by name), one [`FieldStats`]:
//! - rows with a value, and how many of them are null;
//! - which value types occur;
//! - per type, bounds:
//!   - **numbers:** min/max of the values rounded to `f64`;
//!   - **timestamps:** exact min/max;
//!   - **booleans:** which of `false`/`true` occur;
//!   - **strings and bytes:** the min/max truncated to [`PREFIX`] bytes,
//!     and whether the max was truncated.
//!
//! **Soundness.** The bounds are built so that a predicate is judged
//! impossible only when no row can satisfy it under the query engine's
//! comparison semantics:
//! - **Numbers:** predicates compare integers with floats through `as f64`,
//!   so bounds live in the same rounded space. `v == lit` and `v < lit`
//!   imply the same relation on `f64` (with `<=`), and rounding is monotone.
//! - **Strings and bytes:** truncating to a fixed byte length is monotone in
//!   byte order, so `v >= min` implies `trunc(v) >= trunc(min)`.
//! - **Other types:** a value of another type never satisfies a comparison
//!   with a literal of this one.
//!
//! [`StatsSet::best_key`] gives, for `ORDER BY field [DESC]`, a value that
//! no row of the segment sorts before (the exact ORDER BY order). The
//! rounding and truncation are widened toward the safe side there, or the
//! bound is reported unknown.
//!
//! ```text
//! u8 version (=1) | uvarint rows | uvarint nfields | per field:
//!   u8 kind (1 service, 2 severity_text, 3 trace_id, 4 span_id, 5 event_id,
//!            6 body, 7 ingest_time, 8 attribute, 9 resource attribute)
//!   [bytes key — kinds 8, 9]
//!   uvarint present | uvarint nulls | u8 flags | u8 flags2
//!   [u64 f64-bits min | u64 f64-bits max]   if flags & NUM
//!   [ivarint min | ivarint max]             if flags & TS
//!   [bytes min | bytes max]                 if flags & STR
//!   [bytes min | bytes max]                 if flags2 & BYTES
//! flags:  1 false, 2 true, 4 NaN, 8 list, 16 map, 32 NUM, 64 TS, 128 STR
//! flags2: 1 BYTES, 2 string max exact, 4 bytes max exact
//! ```

use std::cmp::Ordering;
use std::collections::BTreeMap;

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{Error, Result};
use stratadb_schema::Value;

use crate::index_input::{short_word, IndexInput};
use crate::{Extension, RowRef};

pub const EXT_STATS: u16 = 4;
const VERSION: u8 = 1;
/// String and bytes bounds keep this many leading bytes.
pub const PREFIX: usize = 64;
/// Attribute (and, separately, resource) keys with statistics per segment.
pub const MAX_KEYS: usize = 256;

/// A field statistics can describe.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StatField {
    Service,
    SeverityText,
    TraceId,
    SpanId,
    EventId,
    Body,
    IngestTime,
    Attr(String),
    Resource(String),
}

impl StatField {
    /// Name in EXPLAIN and index reports.
    pub fn describe(&self) -> String {
        match self {
            StatField::Service => "stats(service)".into(),
            StatField::SeverityText => "stats(severity_text)".into(),
            StatField::TraceId => "stats(trace_id)".into(),
            StatField::SpanId => "stats(span_id)".into(),
            StatField::EventId => "stats(event_id)".into(),
            StatField::Body => "stats(body)".into(),
            StatField::IngestTime => "stats(ingest_time)".into(),
            StatField::Attr(k) => format!("stats(attributes['{k}'])"),
            StatField::Resource(k) => format!("stats(resource_attributes['{k}'])"),
        }
    }
}

/// A comparison `field OP literal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Statistics of one field over a segment's rows (see the module docs).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FieldStats {
    /// Rows with a value (null included); the others are missing.
    pub present: u64,
    pub nulls: u64,
    pub has_false: bool,
    pub has_true: bool,
    pub has_nan: bool,
    pub has_list: bool,
    pub has_map: bool,
    /// Non-NaN numbers, rounded to `f64`.
    pub num: Option<(f64, f64)>,
    pub ts: Option<(i64, i64)>,
    /// `PREFIX`-byte prefixes of the min and max string; whether the max is
    /// whole.
    pub str: Option<(Vec<u8>, Vec<u8>)>,
    pub str_max_exact: bool,
    pub bytes: Option<(Vec<u8>, Vec<u8>)>,
    pub bytes_max_exact: bool,
}

fn trunc(b: &[u8]) -> &[u8] {
    &b[..b.len().min(PREFIX)]
}

/// The least and greatest of a field's strings (or byte strings), by their
/// [`PREFIX`]-byte prefixes, borrowed from the rows.
#[derive(Default)]
struct Bounds<'a> {
    /// `(min, max)`, whole values.
    range: Option<(&'a [u8], &'a [u8])>,
    /// [`head`] of both.
    heads: (u64, u64),
    /// Every value with the prefix of the max fits it whole.
    max_exact: bool,
}

/// The first eight bytes, zero-padded, as a number: when two differ, they
/// order as the byte strings do.
fn head(b: &[u8]) -> u64 {
    short_word(b).swap_bytes()
}

impl<'a> Bounds<'a> {
    fn add(&mut self, b: &'a [u8]) {
        let h = head(b);
        // Strictly between the bounds (never true before the first value).
        if self.heads.0 < h && h < self.heads.1 {
            return;
        }
        let whole = b.len() <= PREFIX;
        let Some((min, max)) = &mut self.range else {
            self.range = Some((b, b));
            self.heads = (h, h);
            self.max_exact = whole;
            return;
        };
        if h < self.heads.0 || (h == self.heads.0 && trunc(b) < trunc(min)) {
            *min = b;
            self.heads.0 = h;
        }
        if h < self.heads.1 {
            return;
        }
        match trunc(b).cmp(trunc(max)) {
            Ordering::Greater => {
                *max = b;
                self.heads.1 = h;
                self.max_exact = whole;
            }
            // Same prefix: the max is exact only if both are whole.
            Ordering::Equal => self.max_exact &= whole,
            Ordering::Less => {}
        }
    }

    /// The prefixes of the min and the max.
    fn finish(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        self.range
            .map(|(a, b)| (trunc(a).to_vec(), trunc(b).to_vec()))
    }
}

/// Collects the [`FieldStats`] of one field.
#[derive(Default)]
struct FieldBuilder<'a> {
    stats: FieldStats,
    str: Bounds<'a>,
    bytes: Bounds<'a>,
}

impl<'a> FieldBuilder<'a> {
    fn add(&mut self, v: &'a Value) {
        let s = &mut self.stats;
        s.present += 1;
        match v {
            Value::Null => s.nulls += 1,
            Value::Bool(false) => s.has_false = true,
            Value::Bool(true) => s.has_true = true,
            Value::Int(x) => s.add_num(*x as f64),
            Value::UInt(x) => s.add_num(*x as f64),
            Value::Float(x) => s.add_num(*x),
            Value::Timestamp(t) => s.add_ts(*t),
            Value::String(x) => self.str.add(x.as_bytes()),
            Value::Bytes(b) => self.bytes.add(b),
            Value::List(_) => s.has_list = true,
            Value::Map(_) => s.has_map = true,
        }
    }

    fn add_str(&mut self, s: &'a str) {
        self.stats.present += 1;
        self.str.add(s.as_bytes());
    }

    fn finish(self) -> FieldStats {
        FieldStats {
            str: self.str.finish(),
            str_max_exact: self.str.max_exact,
            bytes: self.bytes.finish(),
            bytes_max_exact: self.bytes.max_exact,
            ..self.stats
        }
    }
}

impl FieldStats {
    fn add_num(&mut self, x: f64) {
        if x.is_nan() {
            self.has_nan = true;
            return;
        }
        self.num = Some(self.num.map_or((x, x), |(a, b)| (a.min(x), b.max(x))));
    }

    fn add_ts(&mut self, t: i64) {
        self.ts = Some(self.ts.map_or((t, t), |(a, b)| (a.min(t), b.max(t))));
    }

    /// Whether some row may satisfy `field OP lit` (false only when none
    /// can).
    pub fn may_match(&self, op: Cmp, lit: &Value) -> bool {
        let num = |x: f64| -> bool {
            if x.is_nan() {
                return false; // comparisons with NaN are never true
            }
            match self.num {
                None => false,
                Some((mn, mx)) => match op {
                    Cmp::Eq => mn <= x && x <= mx,
                    Cmp::Lt | Cmp::Le => mn <= x,
                    Cmp::Gt | Cmp::Ge => mx >= x,
                },
            }
        };
        // `max_exact`: the max fits the prefix whole. When `lit` fits whole
        // too, equal prefixes decide strict comparisons: a min whose prefix
        // is `lit` is at least `lit`, and an exact max equal to `lit` is
        // `lit`.
        let prefix = |slot: &Option<(Vec<u8>, Vec<u8>)>, b: &[u8], max_exact: bool| -> bool {
            let l = trunc(b);
            let whole = b.len() <= PREFIX;
            match slot {
                None => false,
                Some((mn, mx)) => {
                    let (mn, mx) = (mn.as_slice(), mx.as_slice());
                    match op {
                        Cmp::Eq => mn <= l && l <= mx,
                        Cmp::Lt => mn < l || (mn == l && !whole),
                        Cmp::Le => mn <= l,
                        Cmp::Gt => mx > l || (mx == l && !(whole && max_exact)),
                        Cmp::Ge => mx >= l,
                    }
                }
            }
        };
        match lit {
            Value::Int(x) => num(*x as f64),
            Value::UInt(x) => num(*x as f64),
            Value::Float(x) => num(*x),
            Value::Timestamp(t) => match self.ts {
                None => false,
                Some((mn, mx)) => match op {
                    Cmp::Eq => mn <= *t && *t <= mx,
                    Cmp::Lt => mn < *t,
                    Cmp::Le => mn <= *t,
                    Cmp::Gt => mx > *t,
                    Cmp::Ge => mx >= *t,
                },
            },
            Value::String(s) => prefix(&self.str, s.as_bytes(), self.str_max_exact),
            Value::Bytes(b) => prefix(&self.bytes, b, self.bytes_max_exact),
            Value::Bool(b) => match op {
                Cmp::Eq if *b => self.has_true,
                Cmp::Eq => self.has_false,
                _ => self.has_true || self.has_false,
            },
            // Lists, maps and null: no pruning.
            Value::List(_) | Value::Map(_) | Value::Null => true,
        }
    }

    /// A key no row sorts before under `ORDER BY field` (`descending`: the
    /// reversed order). `None` when unknown; `Some(None)` is "missing".
    fn best_key(&self, rows: u64, descending: bool) -> Option<Option<Value>> {
        if !descending {
            if self.has_false || self.has_true {
                return Some(Some(Value::Bool(!self.has_false)));
            }
            if let Some((mn, _)) = self.num {
                // Rounding may have moved an integer up by half an ulp.
                return Some(Some(Value::Float(mn.next_down())));
            }
            if self.has_nan {
                return Some(Some(Value::Float(f64::NAN)));
            }
            if let Some((mn, _)) = self.ts {
                return Some(Some(Value::Timestamp(mn)));
            }
            if let Some((mn, _)) = &self.str {
                // A prefix of the min is no greater than it; cut at a
                // character boundary to be a valid string.
                let ok = match std::str::from_utf8(mn) {
                    Ok(s) => s.len(),
                    Err(e) => e.valid_up_to(),
                };
                return Some(Some(Value::String(
                    String::from_utf8_lossy(&mn[..ok]).into_owned(),
                )));
            }
            if let Some((mn, _)) = &self.bytes {
                return Some(Some(Value::Bytes(mn.clone())));
            }
            if self.has_list || self.has_map {
                return None;
            }
            if self.nulls > 0 {
                return Some(Some(Value::Null));
            }
            return (self.present < rows).then_some(None);
        }
        if self.present < rows {
            return Some(None); // missing sorts first descending
        }
        if self.nulls > 0 {
            return Some(Some(Value::Null));
        }
        if self.has_list || self.has_map {
            return None;
        }
        if let Some((_, mx)) = &self.bytes {
            return self.bytes_max_exact.then(|| Some(Value::Bytes(mx.clone())));
        }
        if let Some((_, mx)) = &self.str {
            return if self.str_max_exact {
                std::str::from_utf8(mx)
                    .ok()
                    .map(|s| Some(Value::String(s.to_owned())))
            } else {
                None
            };
        }
        if let Some((_, mx)) = self.ts {
            return Some(Some(Value::Timestamp(mx)));
        }
        if self.has_nan {
            return Some(Some(Value::Float(f64::NAN)));
        }
        if let Some((_, mx)) = self.num {
            return Some(Some(Value::Float(mx.next_up())));
        }
        if self.has_false || self.has_true {
            return Some(Some(Value::Bool(self.has_true)));
        }
        None
    }
}

/// A segment's column statistics.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatsSet {
    pub rows: u64,
    pub fields: BTreeMap<StatField, FieldStats>,
}

impl StatsSet {
    /// Statistics of `rows`. Deterministic: equal rows give equal bytes.
    pub fn build(rows: &[RowRef<'_>]) -> Self {
        Self::from_input(&IndexInput::new(rows))
    }

    /// As [`StatsSet::build`], from rows that are already grouped by key.
    pub fn from_input(input: &IndexInput<'_>) -> Self {
        let mut service = FieldBuilder::default();
        let mut severity_text = FieldBuilder::default();
        let mut trace_id = FieldBuilder::default();
        let mut span_id = FieldBuilder::default();
        let mut event_id = FieldBuilder::default();
        let mut body = FieldBuilder::default();
        let mut ingest_time = FieldBuilder::default();
        for r in input.rows {
            let e = r.event;
            for (b, v) in [
                (&mut service, e.service),
                (&mut severity_text, e.severity_text),
                (&mut trace_id, e.trace_id),
                (&mut span_id, e.span_id),
                (&mut event_id, e.event_id),
            ] {
                if let Some(v) = v {
                    b.add_str(v);
                }
            }
            if let Some(b) = e.body {
                body.add(b);
            }
            ingest_time.stats.present += 1;
            ingest_time.stats.add_ts(e.ingest_time);
        }
        let mut fields: BTreeMap<StatField, FieldStats> = [
            (StatField::Service, service),
            (StatField::SeverityText, severity_text),
            (StatField::TraceId, trace_id),
            (StatField::SpanId, span_id),
            (StatField::EventId, event_id),
            (StatField::Body, body),
            (StatField::IngestTime, ingest_time),
        ]
        .into_iter()
        .map(|(f, b)| (f, b.finish()))
        .collect();
        for (f, vals) in input.frequent_keys(MAX_KEYS) {
            let mut b = FieldBuilder::default();
            for v in vals {
                b.add(v);
            }
            fields.insert(f, b.finish());
        }
        StatsSet {
            rows: input.rows.len() as u64,
            fields,
        }
    }

    pub fn get(&self, f: &StatField) -> Option<&FieldStats> {
        self.fields.get(f)
    }

    /// Whether some row may satisfy `f OP lit`. True for fields without
    /// statistics.
    pub fn may_match(&self, f: &StatField, op: Cmp, lit: &Value) -> bool {
        self.fields.get(f).is_none_or(|s| s.may_match(op, lit))
    }

    /// A key no row sorts before under `ORDER BY f [DESC]` (see
    /// [`FieldStats`]); `None` when unknown, `Some(None)` = missing. A key
    /// absent from the statistics while the scope has room is missing in
    /// every row.
    pub fn best_key(&self, f: &StatField, descending: bool) -> Option<Option<Value>> {
        match self.fields.get(f) {
            Some(s) => s.best_key(self.rows, descending),
            None => None,
        }
    }

    /// Fields whose statistics rule out a value stored in `rows` (queries
    /// could skip matching rows). Must be empty; checked by `strata index
    /// check`.
    pub fn false_negatives(&self, rows: &[RowRef<'_>]) -> Vec<String> {
        let mut bad = std::collections::BTreeSet::new();
        let mut check = |f: StatField, v: &Value| {
            let nan = matches!(v, Value::Float(x) if x.is_nan());
            if !nan && !self.may_match(&f, Cmp::Eq, v) {
                bad.insert(f.describe());
            }
        };
        for r in rows {
            let e = r.event;
            for (f, v) in [
                (StatField::Service, &e.service),
                (StatField::SeverityText, &e.severity_text),
                (StatField::TraceId, &e.trace_id),
                (StatField::SpanId, &e.span_id),
                (StatField::EventId, &e.event_id),
            ] {
                if let Some(v) = v {
                    check(f, &Value::from(*v));
                }
            }
            if let Some(b) = &e.body {
                check(StatField::Body, b);
            }
            check(StatField::IngestTime, &Value::Timestamp(e.ingest_time));
            for (k, v) in e.attributes {
                check(StatField::Attr(k.clone()), v);
            }
            for (k, v) in e.resource_attributes {
                check(StatField::Resource(k.clone()), v);
            }
        }
        bad.into_iter().collect()
    }

    pub fn size_bytes(&self) -> usize {
        self.fields
            .iter()
            .map(|(f, s)| {
                let key = match f {
                    StatField::Attr(k) | StatField::Resource(k) => k.len(),
                    _ => 0,
                };
                64 + key
                    + s.str.as_ref().map_or(0, |(a, b)| a.len() + b.len())
                    + s.bytes.as_ref().map_or(0, |(a, b)| a.len() + b.len())
            })
            .sum()
    }

    pub fn to_extension(&self) -> Extension {
        let mut e = Encoder::new();
        e.put_u8(VERSION);
        e.put_uvarint(self.rows);
        e.put_uvarint(self.fields.len() as u64);
        for (f, s) in &self.fields {
            match f {
                StatField::Service => e.put_u8(1),
                StatField::SeverityText => e.put_u8(2),
                StatField::TraceId => e.put_u8(3),
                StatField::SpanId => e.put_u8(4),
                StatField::EventId => e.put_u8(5),
                StatField::Body => e.put_u8(6),
                StatField::IngestTime => e.put_u8(7),
                StatField::Attr(k) => {
                    e.put_u8(8);
                    e.put_bytes(k.as_bytes());
                }
                StatField::Resource(k) => {
                    e.put_u8(9);
                    e.put_bytes(k.as_bytes());
                }
            }
            e.put_uvarint(s.present);
            e.put_uvarint(s.nulls);
            let flags = u8::from(s.has_false)
                | u8::from(s.has_true) << 1
                | u8::from(s.has_nan) << 2
                | u8::from(s.has_list) << 3
                | u8::from(s.has_map) << 4
                | u8::from(s.num.is_some()) << 5
                | u8::from(s.ts.is_some()) << 6
                | u8::from(s.str.is_some()) << 7;
            let flags2 = u8::from(s.bytes.is_some())
                | u8::from(s.str_max_exact) << 1
                | u8::from(s.bytes_max_exact) << 2;
            e.put_u8(flags);
            e.put_u8(flags2);
            if let Some((a, b)) = s.num {
                e.put_u64(a.to_bits());
                e.put_u64(b.to_bits());
            }
            if let Some((a, b)) = s.ts {
                e.put_ivarint(a);
                e.put_ivarint(b);
            }
            for (a, b) in [&s.str, &s.bytes].into_iter().flatten() {
                e.put_bytes(a);
                e.put_bytes(b);
            }
        }
        Extension {
            tag: EXT_STATS,
            required: false,
            data: e.into_inner(),
        }
    }

    /// Decode and validate. Errors mean the extension is unusable (queries
    /// then simply do not use it); they never affect reading rows.
    pub fn decode(data: &[u8]) -> Result<Self> {
        let bad = |what: &str| Error::corruption("column statistics extension", what.to_owned());
        let mut d = Decoder::new(data, "column statistics extension");
        if d.get_u8()? != VERSION {
            return Err(Error::unsupported("unknown column statistics version"));
        }
        let rows = d.get_uvarint()?;
        let n = d.get_len(16 + 2 * MAX_KEYS, 5)?;
        let mut fields = BTreeMap::new();
        for _ in 0..n {
            let f = match d.get_u8()? {
                1 => StatField::Service,
                2 => StatField::SeverityText,
                3 => StatField::TraceId,
                4 => StatField::SpanId,
                5 => StatField::EventId,
                6 => StatField::Body,
                7 => StatField::IngestTime,
                8 => StatField::Attr(d.get_string(1024)?),
                9 => StatField::Resource(d.get_string(1024)?),
                _ => return Err(bad("unknown field kind")),
            };
            let present = d.get_uvarint()?;
            let nulls = d.get_uvarint()?;
            if nulls > present || present > rows {
                return Err(bad("counts exceed the rows"));
            }
            let (flags, flags2) = (d.get_u8()?, d.get_u8()?);
            if flags2 & !0b111 != 0 {
                return Err(bad("unknown flags"));
            }
            let mut s = FieldStats {
                present,
                nulls,
                has_false: flags & 1 != 0,
                has_true: flags & 2 != 0,
                has_nan: flags & 4 != 0,
                has_list: flags & 8 != 0,
                has_map: flags & 16 != 0,
                str_max_exact: flags2 & 2 != 0,
                bytes_max_exact: flags2 & 4 != 0,
                ..FieldStats::default()
            };
            if flags & 32 != 0 {
                let (a, b) = (f64::from_bits(d.get_u64()?), f64::from_bits(d.get_u64()?));
                if a.is_nan() || b.is_nan() || a > b {
                    return Err(bad("invalid number bounds"));
                }
                s.num = Some((a, b));
            }
            if flags & 64 != 0 {
                let (a, b) = (d.get_ivarint()?, d.get_ivarint()?);
                if a > b {
                    return Err(bad("invalid timestamp bounds"));
                }
                s.ts = Some((a, b));
            }
            for (on, slot) in [
                (flags & 128 != 0, &mut s.str),
                (flags2 & 1 != 0, &mut s.bytes),
            ] {
                if on {
                    let a = d.get_bytes(PREFIX)?.to_vec();
                    let b = d.get_bytes(PREFIX)?.to_vec();
                    if a > b {
                        return Err(bad("invalid prefix bounds"));
                    }
                    *slot = Some((a, b));
                }
            }
            if fields.insert(f, s).is_some() {
                return Err(bad("duplicate field"));
            }
        }
        d.expect_end()?;
        Ok(StatsSet { rows, fields })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

    use super::*;
    use crate::index_input::testgen;
    use proptest::prelude::*;
    use stratadb_common::TenantId;
    use stratadb_schema::Event;

    fn rows_of(values: &[Option<Value>]) -> Vec<Event> {
        let t = TenantId::new("t").unwrap();
        values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let mut e = Event::new(t.clone(), i as i64, 1);
                if let Some(v) = v {
                    e.attributes.insert("k".into(), v.clone());
                }
                e
            })
            .collect()
    }

    fn stats(evs: &[Event]) -> StatsSet {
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

    /// The query engine's predicate comparison (`eval::compare`), restated:
    /// numbers through `as f64` across types, exact within integers; other
    /// types only with their own kind.
    fn engine_cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
        use Value::*;
        let f = |v: &Value| match v {
            Int(x) => Some(*x as f64),
            UInt(x) => Some(*x as f64),
            Float(x) => Some(*x),
            _ => None,
        };
        match (a, b) {
            (Int(x), Int(y)) => Some(x.cmp(y)),
            (UInt(x), UInt(y)) => Some(x.cmp(y)),
            (Int(x), UInt(y)) => Some(i128::from(*x).cmp(&i128::from(*y))),
            (UInt(x), Int(y)) => Some(i128::from(*x).cmp(&i128::from(*y))),
            _ if f(a).is_some() && f(b).is_some() => f(a)?.partial_cmp(&f(b)?),
            (String(x), String(y)) => Some(x.cmp(y)),
            (Bytes(x), Bytes(y)) => Some(x.cmp(y)),
            (Bool(x), Bool(y)) => Some(x.cmp(y)),
            (Timestamp(x), Timestamp(y)) => Some(x.cmp(y)),
            _ => None,
        }
    }

    fn holds(v: &Value, op: Cmp, lit: &Value) -> bool {
        use std::cmp::Ordering::*;
        matches!(
            (op, engine_cmp(v, lit)),
            (Cmp::Eq, Some(Equal))
                | (Cmp::Lt, Some(Less))
                | (Cmp::Le, Some(Less | Equal))
                | (Cmp::Gt, Some(Greater))
                | (Cmp::Ge, Some(Greater | Equal))
        )
    }

    fn value() -> impl Strategy<Value = Value> {
        let big = 1i64 << 53;
        prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (-5i64..5).prop_map(Value::Int),
            (0i64..6).prop_map(move |d| Value::Int(big - 3 + d)),
            any::<i64>().prop_map(Value::Int),
            (0u64..4).prop_map(|d| Value::UInt(u64::MAX - d)),
            prop_oneof![
                Just(0.0),
                Just(-0.0),
                Just(f64::NAN),
                Just(f64::INFINITY),
                Just(f64::NEG_INFINITY),
                Just(big as f64),
                Just(1.5),
                any::<f64>(),
            ]
            .prop_map(Value::Float),
            any::<i64>().prop_map(Value::Timestamp),
            (-3i64..3).prop_map(Value::Timestamp),
            "[a\u{e9}\u{0}]{0,70}".prop_map(Value::String),
            // Around the prefix cut: a shared 62-byte stem and short tails,
            // so values and literals often share their first 64 bytes.
            "[ab]{0,4}".prop_map(|t| Value::String(format!("{}{t}", "p".repeat(PREFIX - 2)))),
            proptest::collection::vec(0u8..2, 0..4).prop_map(|t| {
                let mut b = vec![7u8; PREFIX - 2];
                b.extend(t);
                Value::Bytes(b)
            }),
            proptest::collection::vec(0u8..3, 0..70).prop_map(Value::Bytes),
            Just(Value::List(vec![])),
        ]
    }

    fn op() -> impl Strategy<Value = Cmp> {
        prop_oneof![
            Just(Cmp::Eq),
            Just(Cmp::Lt),
            Just(Cmp::Le),
            Just(Cmp::Gt),
            Just(Cmp::Ge)
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]

        /// Never "impossible" when some row satisfies the predicate.
        #[test]
        fn pruning_is_sound(
            vals in proptest::collection::vec(proptest::option::of(value()), 1..12),
            op in op(),
            lit in value(),
        ) {
            let evs = rows_of(&vals);
            let s = stats(&evs);
            let any = vals.iter().flatten().any(|v| holds(v, op, &lit));
            if any {
                prop_assert!(s.may_match(&StatField::Attr("k".into()), op, &lit), "{:?} {:?} {:?}", vals, op, lit);
            }
        }

        /// No row sorts before the best key (exact ORDER BY order, missing
        /// last ascending and first descending).
        #[test]
        fn best_key_bounds_every_row(
            vals in proptest::collection::vec(proptest::option::of(value()), 1..12),
            desc in any::<bool>(),
        ) {
            let evs = rows_of(&vals);
            let s = stats(&evs);
            if let Some(best) = s.best_key(&StatField::Attr("k".into()), desc) {
                for v in &vals {
                    let o = sort_cmp(v, &best);
                    let o = if desc { o.reverse() } else { o };
                    prop_assert!(o != std::cmp::Ordering::Less, "{:?} before {:?} (desc {})", v, best, desc);
                }
            }
        }

        #[test]
        fn encoding_round_trips(
            vals in proptest::collection::vec(proptest::option::of(value()), 1..12),
        ) {
            let evs = rows_of(&vals);
            let s = stats(&evs);
            let back = StatsSet::decode(&s.to_extension().data).unwrap();
            // NaN-free: bounds never hold NaN, so equality is exact.
            prop_assert_eq!(back, s);
        }
    }

    /// The ORDER BY order (`eval::sort_cmp`), restated: type rank, exact
    /// numbers, NaN after numbers, null then missing last.
    fn sort_cmp(a: &Option<Value>, b: &Option<Value>) -> std::cmp::Ordering {
        use std::cmp::Ordering::*;
        use Value::*;
        let rank = |v: &Value| match v {
            Bool(_) => 0,
            Int(_) | UInt(_) | Float(_) => 1,
            Timestamp(_) => 2,
            String(_) => 3,
            Bytes(_) => 4,
            List(_) => 5,
            Map(_) => 6,
            Null => 7,
        };
        let (x, y) = match (a, b) {
            (None, None) => return Equal,
            (None, _) => return Greater,
            (_, None) => return Less,
            (Some(x), Some(y)) => (x, y),
        };
        if rank(x) != rank(y) {
            return rank(x).cmp(&rank(y));
        }
        let exact = |v: &Value| -> Option<(bool, i128, f64)> {
            match v {
                Int(i) => Some((false, i128::from(*i), 0.0)),
                UInt(u) => Some((false, i128::from(*u), 0.0)),
                Float(f) => Some((true, 0, *f)),
                _ => None,
            }
        };
        match (exact(x), exact(y)) {
            (Some(p), Some(q)) => {
                let as_cmp = |(fa, ia, xa): (bool, i128, f64), (fb, ib, xb): (bool, i128, f64)| {
                    let nan = |f: bool, x: f64| f && x.is_nan();
                    match (nan(fa, xa), nan(fb, xb)) {
                        (true, true) => return Equal,
                        (true, false) => return Greater,
                        (false, true) => return Less,
                        _ => {}
                    }
                    match (fa, fb) {
                        (false, false) => ia.cmp(&ib),
                        (true, true) => xa.partial_cmp(&xb).unwrap_or(Equal),
                        (false, true) => int_float(ia, xb),
                        (true, false) => int_float(ib, xa).reverse(),
                    }
                };
                as_cmp(p, q)
            }
            _ => match (x, y) {
                (Timestamp(p), Timestamp(q)) => p.cmp(q),
                (String(p), String(q)) => p.cmp(q),
                (Bytes(p), Bytes(q)) => p.cmp(q),
                (Bool(p), Bool(q)) => p.cmp(q),
                _ => Equal,
            },
        }
    }

    fn int_float(i: i128, f: f64) -> std::cmp::Ordering {
        let t = f.trunc();
        match i.cmp(&(t as i128)) {
            std::cmp::Ordering::Equal => 0.0f64
                .partial_cmp(&(f - t))
                .unwrap_or(std::cmp::Ordering::Equal),
            o => o,
        }
    }

    /// Every one- and two-row segment (both insertion orders) of values
    /// around the prefix cut, against every literal of the set, every
    /// operator and both sort directions: pruning never rules out a
    /// satisfiable predicate and the best key bounds every row.
    #[test]
    fn prefix_boundary_cases_exhaustively() {
        let stem = "p".repeat(PREFIX - 2);
        let tails = ["", "a", "ab", "aba", "abab", "abb", "b", "ba", "bb"];
        let mut set: Vec<Value> = tails
            .iter()
            .map(|t| Value::String(format!("{stem}{t}")))
            .collect();
        set.extend(tails.iter().map(|t| {
            let mut b = vec![b'p'; PREFIX - 2];
            b.extend(t.bytes());
            Value::Bytes(b)
        }));
        set.push(Value::String("o".into()));
        set.push(Value::String("q".into()));
        let ops = [Cmp::Eq, Cmp::Lt, Cmp::Le, Cmp::Gt, Cmp::Ge];
        let mut cases: Vec<Vec<Value>> = set.iter().map(|v| vec![v.clone()]).collect();
        for a in &set {
            for b in &set {
                cases.push(vec![a.clone(), b.clone()]);
            }
        }
        for rows in &cases {
            let vals: Vec<Option<Value>> = rows.iter().cloned().map(Some).collect();
            let evs = rows_of(&vals);
            let s = stats(&evs);
            let f = StatField::Attr("k".into());
            for lit in &set {
                for op in ops {
                    if rows.iter().any(|v| holds(v, op, lit)) {
                        assert!(s.may_match(&f, op, lit), "{rows:?} {op:?} {lit:?}");
                    }
                }
            }
            for desc in [false, true] {
                if let Some(best) = s.best_key(&f, desc) {
                    for v in &vals {
                        let o = sort_cmp(v, &best);
                        let o = if desc { o.reverse() } else { o };
                        assert!(
                            o != std::cmp::Ordering::Less,
                            "{v:?} before {best:?} desc {desc}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn top_level_fields_and_key_limit() {
        let t = TenantId::new("t").unwrap();
        let evs: Vec<Event> = (0..300)
            .map(|i| {
                let mut e = Event::new(t.clone(), i, 1_000 + i);
                e.service = Some(format!("svc-{}", i % 3));
                e.body = Some(Value::String("x".repeat(100)));
                // 300 keys, key i present in 300 - i rows.
                for k in 0..=i {
                    e.attributes.insert(format!("k{k:03}"), Value::Int(k));
                }
                e
            })
            .collect();
        let s = stats(&evs);
        let svc = s.get(&StatField::Service).unwrap();
        assert_eq!(svc.present, 300);
        assert_eq!(svc.str, Some((b"svc-0".to_vec(), b"svc-2".to_vec())));
        assert!(svc.str_max_exact);
        let body = s.get(&StatField::Body).unwrap();
        assert_eq!(body.str.as_ref().unwrap().0.len(), PREFIX);
        assert!(!body.str_max_exact);
        assert_eq!(
            s.get(&StatField::IngestTime).unwrap().ts,
            Some((1_000, 1_299))
        );
        let keys = s
            .fields
            .keys()
            .filter(|f| matches!(f, StatField::Attr(_)))
            .count();
        assert_eq!(keys, MAX_KEYS, "most frequent keys kept");
        assert!(s.get(&StatField::Attr("k000".into())).is_some());
        assert!(s.get(&StatField::Attr("k299".into())).is_none());
        // Pruning on service.
        let lit = |x: &str| Value::String(x.into());
        assert!(!s.may_match(&StatField::Service, Cmp::Eq, &lit("svc-9")));
        assert!(s.may_match(&StatField::Service, Cmp::Eq, &lit("svc-1")));
        assert!(!s.may_match(&StatField::Service, Cmp::Lt, &lit("svc-0")));
        assert!(s.may_match(&StatField::Service, Cmp::Le, &lit("svc-0")));
        assert!(!s.may_match(&StatField::Service, Cmp::Gt, &lit("svc-2")));
        assert!(s.may_match(&StatField::Service, Cmp::Ge, &lit("svc-2")));
        // A truncated max: a longer value with the same prefix may exist.
        let long = "x".repeat(PREFIX);
        assert!(s.may_match(&StatField::Body, Cmp::Gt, &lit(&long)));
        assert!(!s.may_match(&StatField::Body, Cmp::Lt, &lit(&long)));
        // No statistics for a field: never pruned.
        assert!(s.may_match(&StatField::Attr("nope".into()), Cmp::Eq, &lit("a")));
    }

    #[test]
    fn corrupt_extensions_are_rejected() {
        let t = TenantId::new("t").unwrap();
        let evs = vec![Event::new(t, 1, 1)];
        let good = stats(&evs).to_extension().data;
        assert!(StatsSet::decode(&good).is_ok());
        for cut in 0..good.len() {
            assert!(
                StatsSet::decode(&good[..cut]).is_err(),
                "truncated at {cut}"
            );
        }
        let mut v = good.clone();
        v[0] = 9;
        assert!(StatsSet::decode(&v).is_err(), "unknown version");
        let mut extra = good;
        extra.push(0);
        assert!(StatsSet::decode(&extra).is_err(), "trailing bytes");
    }

    /// The builder this module had before it read an [`IndexInput`].
    fn reference(rows: &[RowRef<'_>]) -> StatsSet {
        let mut fields: BTreeMap<StatField, FieldStats> = BTreeMap::new();
        let mut attrs: BTreeMap<&str, FieldStats> = BTreeMap::new();
        let mut res: BTreeMap<&str, FieldStats> = BTreeMap::new();
        for f in [
            StatField::Service,
            StatField::SeverityText,
            StatField::TraceId,
            StatField::SpanId,
            StatField::EventId,
            StatField::Body,
            StatField::IngestTime,
        ] {
            fields.insert(f, FieldStats::default());
        }
        let mut add = |f: StatField, v: &Value| {
            if let Some(s) = fields.get_mut(&f) {
                s.add(v);
            }
        };
        for r in rows {
            let e = r.event;
            let s = |x: Option<&str>| x.map(Value::from);
            for (f, v) in [
                (StatField::Service, s(e.service)),
                (StatField::SeverityText, s(e.severity_text)),
                (StatField::TraceId, s(e.trace_id)),
                (StatField::SpanId, s(e.span_id)),
                (StatField::EventId, s(e.event_id)),
            ] {
                if let Some(v) = v {
                    add(f, &v);
                }
            }
            if let Some(b) = &e.body {
                add(StatField::Body, b);
            }
            add(StatField::IngestTime, &Value::Timestamp(e.ingest_time));
            for (k, v) in e.attributes {
                attrs.entry(k.as_str()).or_default().add(v);
            }
            for (k, v) in e.resource_attributes {
                res.entry(k.as_str()).or_default().add(v);
            }
        }
        for (scope, keys) in [(true, attrs), (false, res)] {
            let mut keys: Vec<(&str, FieldStats)> = keys.into_iter().collect();
            if keys.len() > MAX_KEYS {
                // The most frequent keys; ties by name (deterministic).
                keys.sort_by(|a, b| b.1.present.cmp(&a.1.present).then(a.0.cmp(b.0)));
                keys.truncate(MAX_KEYS);
            }
            for (k, st) in keys {
                let f = if scope {
                    StatField::Attr(k.to_owned())
                } else {
                    StatField::Resource(k.to_owned())
                };
                fields.insert(f, st);
            }
        }
        StatsSet {
            rows: rows.len() as u64,
            fields,
        }
    }

    /// The reference's fold of one value.
    trait ReferenceAdd {
        fn add(&mut self, v: &Value);
    }

    impl ReferenceAdd for FieldStats {
        fn add(&mut self, v: &Value) {
            self.present += 1;
            match v {
                Value::Null => self.nulls += 1,
                Value::Bool(false) => self.has_false = true,
                Value::Bool(true) => self.has_true = true,
                Value::Int(x) => self.add_num(*x as f64),
                Value::UInt(x) => self.add_num(*x as f64),
                Value::Float(x) => self.add_num(*x),
                Value::Timestamp(t) => {
                    self.ts = Some(self.ts.map_or((*t, *t), |(a, b)| (a.min(*t), b.max(*t))));
                }
                Value::String(s) => {
                    let exact = add_bytes(&mut self.str, s.as_bytes());
                    if let Some(e) = exact {
                        self.str_max_exact = e;
                    }
                }
                Value::Bytes(b) => {
                    let exact = add_bytes(&mut self.bytes, b);
                    if let Some(e) = exact {
                        self.bytes_max_exact = e;
                    }
                }
                Value::List(_) => self.has_list = true,
                Value::Map(_) => self.has_map = true,
            }
        }
    }

    /// Fold `b` into the prefix bounds; `Some(exact)` when `b` became the
    /// new max (whether it fits the prefix whole).
    fn add_bytes(slot: &mut Option<(Vec<u8>, Vec<u8>)>, b: &[u8]) -> Option<bool> {
        let t = trunc(b);
        match slot {
            None => {
                *slot = Some((t.to_vec(), t.to_vec()));
                Some(b.len() <= PREFIX)
            }
            Some((mn, mx)) => {
                if t < mn.as_slice() {
                    *mn = t.to_vec();
                }
                match t.cmp(mx.as_slice()) {
                    Ordering::Greater => {
                        *mx = t.to_vec();
                        Some(b.len() <= PREFIX)
                    }
                    // Same prefix: the max is exact only if both are whole.
                    Ordering::Equal if b.len() > PREFIX => Some(false),
                    _ => None,
                }
            }
        }
    }

    proptest! {
        #![proptest_config(testgen::config())]

        #[test]
        fn build_matches_the_reference(events in testgen::events()) {
            let rows = testgen::rows(&events);
            let new = StatsSet::build(&rows).to_extension().data;
            prop_assert_eq!(new, reference(&rows).to_extension().data);
        }

        /// Strings around the prefix cut and the eight-byte heads, where
        /// bounds tie most often.
        #[test]
        fn bounds_match_the_reference(
            vals in proptest::collection::vec(
                (0usize..70, proptest::collection::vec(0u8..3, 0..4)),
                1..12,
            ),
        ) {
            let vals: Vec<Option<Value>> = vals
                .into_iter()
                .map(|(stem, tail)| {
                    let mut b = vec![1u8; stem];
                    b.extend(tail);
                    Some(Value::Bytes(b))
                })
                .collect();
            let events = rows_of(&vals);
            let rows = testgen::rows(&events);
            let new = StatsSet::build(&rows).to_extension().data;
            prop_assert_eq!(new, reference(&rows).to_extension().data);
        }
    }
}
