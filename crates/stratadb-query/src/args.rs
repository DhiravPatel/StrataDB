//! Aggregate arguments read in place (ADR-0051, extended to value
//! aggregates by ADR-0052).
//!
//! [`ArgSrc::get`] returns an [`ArgRef`]: the row's value borrowed from
//! the batch (`&Value`, or `&str` for string columns), or owned when it
//! had to be evaluated. `AggState::update_ref` is the one definition of
//! every aggregate's semantics; the reference path wraps its evaluated
//! value in `ArgRef::Owned`.
//!
//! **What it replaces:** the reference path evaluates an aggregate's
//! argument per row into an owned [`Datum`]. For a string column that is
//! one heap allocation per row, plus the copy, only for `count(x)` to test
//! presence or `approx_count_distinct(x)` to hash it.
//!
//! **What it does:** an [`ArgSrc`] is resolved once per batch, like a group
//! key source, and answers those two questions by reference:
//! - [`ArgSrc::present`]: a present, non-null value (what `count(x)`
//!   counts);
//! - [`ArgSrc::hash`]: the value hash v1 (what `approx_count_distinct(x)`
//!   inserts). On a dictionary-encoded column each dictionary entry is
//!   hashed at most once per batch.
//!
//! **Equivalence:** both answers equal those computed from
//! `eval_expr(e, b, i)`. Sources this module does not read in place
//! (encoded raw attributes, computed expressions, scalars) evaluate exactly
//! that way. `QueryOptions::enable_arg_refs = false` selects the reference
//! path everywhere, and tests compare the two.

use std::collections::BTreeMap;

use stratadb_common::{Error, Result};
use stratadb_schema::column::{ColumnData, ColumnId, Scope, StrColumn};
use stratadb_schema::text::TextColumn;
use stratadb_schema::{Severity, Value};
use stratadb_storage::scan::{str_hash, value_hash};

use crate::ast::{ColumnRef, Expr};
use crate::eval::Datum;
use crate::exec::{eval_expr, Batch};
use crate::kernels::attribute;
use crate::values::CodeCache;

/// One row's argument value, borrowed when the source allows.
#[derive(Debug)]
pub(crate) enum ArgRef<'a> {
    Missing,
    Val(&'a Value),
    /// A string column's value (no `Value` built for it).
    Str(&'a str),
    /// Evaluated (the reference path).
    Owned(Value),
}

impl ArgRef<'_> {
    /// From an evaluated datum.
    pub(crate) fn from_datum(d: Datum) -> Self {
        d.map_or(ArgRef::Missing, ArgRef::Owned)
    }

    /// A present, non-null value.
    pub(crate) fn present(&self) -> bool {
        match self {
            ArgRef::Missing => false,
            ArgRef::Val(v) => !matches!(v, Value::Null),
            ArgRef::Owned(v) => !matches!(v, Value::Null),
            ArgRef::Str(_) => true,
        }
    }

    /// The value, when it is one (a `Str` is not).
    pub(crate) fn value(&self) -> Option<&Value> {
        match self {
            ArgRef::Val(v) => Some(v),
            ArgRef::Owned(v) => Some(v),
            ArgRef::Missing | ArgRef::Str(_) => None,
        }
    }

    /// The string, when this is a string (column value or `Value::String`).
    pub(crate) fn str_value(&self) -> Option<&str> {
        match self {
            ArgRef::Str(s) => Some(s),
            other => match other.value() {
                Some(Value::String(s)) => Some(s),
                _ => None,
            },
        }
    }

    /// The value's type name (as `Value::type_name`).
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            ArgRef::Missing => "missing",
            ArgRef::Str(_) => "string",
            other => other.value().map_or("missing", Value::type_name),
        }
    }

    /// An owned copy (cloned only when borrowed).
    pub(crate) fn into_value(self) -> Datum {
        match self {
            ArgRef::Missing => None,
            ArgRef::Val(v) => Some(v.clone()),
            ArgRef::Str(s) => Some(Value::String(s.to_owned())),
            ArgRef::Owned(v) => Some(v),
        }
    }
}

/// ORDER BY's total order ([`crate::eval::sort_cmp`]) between a borrowed
/// value and an owned one: the top-k bound test reads each row's sort keys
/// in place and copies them only for rows that are kept (ADR-0054).
pub(crate) fn sort_cmp(a: &ArgRef<'_>, b: &Datum) -> std::cmp::Ordering {
    match a {
        ArgRef::Str(s) => crate::eval::sort_cmp_str(s, b.as_ref()),
        ArgRef::Missing => crate::eval::sort_cmp_vals(None, b.as_ref()),
        ArgRef::Val(v) => crate::eval::sort_cmp_vals(Some(v), b.as_ref()),
        ArgRef::Owned(v) => crate::eval::sort_cmp_vals(Some(v), b.as_ref()),
    }
}

/// `eval::compare_ref` over borrowed arguments: a `Str` compares only
/// with strings (as `Value::String` does), everything else as values.
pub(crate) fn compare(a: &ArgRef<'_>, b: &ArgRef<'_>) -> Option<std::cmp::Ordering> {
    if matches!(a, ArgRef::Str(_)) || matches!(b, ArgRef::Str(_)) {
        return match (a.str_value(), b.str_value()) {
            (Some(x), Some(y)) => Some(x.cmp(y)),
            _ => None,
        };
    }
    crate::eval::compare_ref(a.value(), b.value())
}

/// Where one aggregate argument's values come from in a batch.
pub(crate) enum ArgSrc<'b> {
    /// A dictionary-encoded string column (code 0 = missing, `k` =
    /// `dict[k - 1]`), with each code's hash computed on first use.
    Dict {
        dict: &'b [String],
        codes: &'b [u32],
        hashes: Vec<Option<u64>>,
        /// For aggregates that hold values ([`ArgSrc::with_code_cache`]).
        seen: CodeCache,
    },
    Strs(&'b StrColumn),
    /// A string column or attribute key held as text.
    Text(&'b TextColumn),
    /// Severity codes; the value is the severity's name.
    Severity(&'b [u8]),
    Values(&'b [Datum]),
    Map(&'b [BTreeMap<String, Value>], &'b str),
    /// Evaluated per row (the reference path).
    Eval(&'b Expr),
}

fn countable(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null))
}

impl<'b> ArgSrc<'b> {
    /// Row `i`'s value, borrowed from the batch where possible.
    pub(crate) fn get(&self, b: &Batch<'_>, i: usize) -> Result<ArgRef<'b>> {
        Ok(match self {
            ArgSrc::Dict { dict, codes, .. } => match codes[i] {
                0 => ArgRef::Missing,
                c => ArgRef::Str(
                    dict.get(c as usize - 1)
                        .ok_or_else(|| Error::internal("dictionary code out of range"))?,
                ),
            },
            ArgSrc::Strs(v) => v.get(i).map_or(ArgRef::Missing, ArgRef::Str),
            ArgSrc::Text(v) => v.get(i).map_or(ArgRef::Missing, ArgRef::Str),
            ArgSrc::Severity(v) => {
                ArgRef::Str(Severity::from_u8(v[i]).unwrap_or_default().as_str())
            }
            ArgSrc::Values(v) => v[i].as_ref().map_or(ArgRef::Missing, ArgRef::Val),
            ArgSrc::Map(m, k) => attribute(&m[i], k).map_or(ArgRef::Missing, ArgRef::Val),
            ArgSrc::Eval(e) => ArgRef::from_datum(eval_expr(e, b, i)?),
        })
    }

    /// Heap held by the per-code caches (charged to the query while
    /// its batch is processed).
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            ArgSrc::Dict { hashes, seen, .. } => {
                hashes.capacity() * std::mem::size_of::<Option<u64>>() + seen.heap_bytes()
            }
            _ => 0,
        }
    }

    /// Remember what was done with each code of a dictionary: for the
    /// aggregates that hold the values themselves (`crate::values`).
    pub(crate) fn with_code_cache(mut self) -> Self {
        if let ArgSrc::Dict { dict, seen, .. } = &mut self {
            *seen = CodeCache::new(dict.len());
        }
        self
    }

    /// Read in place (not evaluated per row).
    pub(crate) fn in_place(&self) -> bool {
        !matches!(self, ArgSrc::Eval(_))
    }

    /// Row `i` holds a present, non-null value.
    pub(crate) fn present(&self, b: &Batch<'_>, i: usize) -> Result<bool> {
        Ok(match self {
            ArgSrc::Dict { codes, .. } => codes[i] != 0,
            ArgSrc::Strs(v) => v.get(i).is_some(),
            ArgSrc::Text(v) => v.get(i).is_some(),
            ArgSrc::Severity(_) => true,
            ArgSrc::Values(v) => countable(v[i].as_ref()),
            ArgSrc::Map(m, k) => countable(attribute(&m[i], k)),
            ArgSrc::Eval(e) => countable(eval_expr(e, b, i)?.as_ref()),
        })
    }

    /// Row `i`'s value hash v1; `None` for missing, null, NaN, lists and
    /// maps (values no `=` matches).
    pub(crate) fn hash(&mut self, b: &Batch<'_>, i: usize) -> Result<Option<u64>> {
        Ok(match self {
            ArgSrc::Dict {
                dict,
                codes,
                hashes,
                ..
            } => {
                let c = codes[i] as usize;
                if c == 0 {
                    return Ok(None);
                }
                match hashes.get(c).copied().flatten() {
                    Some(h) => Some(h),
                    None => {
                        let s = dict
                            .get(c - 1)
                            .ok_or_else(|| Error::internal("dictionary code out of range"))?;
                        let h = str_hash(s);
                        if let Some(slot) = hashes.get_mut(c) {
                            *slot = Some(h);
                        }
                        Some(h)
                    }
                }
            }
            ArgSrc::Strs(v) => v.get(i).map(str_hash),
            ArgSrc::Text(v) => v.get(i).map(str_hash),
            ArgSrc::Severity(v) => Some(str_hash(
                Severity::from_u8(v[i]).unwrap_or_default().as_str(),
            )),
            ArgSrc::Values(v) => v[i].as_ref().and_then(value_hash),
            ArgSrc::Map(m, k) => attribute(&m[i], k).and_then(value_hash),
            ArgSrc::Eval(e) => eval_expr(e, b, i)?.as_ref().and_then(value_hash),
        })
    }
}

impl<'a> Batch<'a> {
    /// Resolve where the values of aggregate argument `e` come from.
    /// `hashing`: values will be hashed, so cache a dictionary's hashes per
    /// code (presence tests need no cache).
    pub(crate) fn arg_source<'b>(&'b self, e: &'b Expr, hashing: bool) -> Result<ArgSrc<'b>> {
        let Expr::Column(c) = e else {
            return Ok(ArgSrc::Eval(e));
        };
        let str_col = match c {
            ColumnRef::Service => Some(ColumnId::Service),
            ColumnRef::SeverityText => Some(ColumnId::SeverityText),
            ColumnRef::TraceId => Some(ColumnId::TraceId),
            ColumnRef::SpanId => Some(ColumnId::SpanId),
            ColumnRef::EventId => Some(ColumnId::EventId),
            _ => None,
        };
        if let Some(id) = str_col {
            if let Some(t) = self.text.cols.get(id) {
                return Ok(ArgSrc::Text(t));
            }
            return match self.col(id)? {
                ColumnData::Strs(v) => Ok(match v.dict() {
                    Some((dict, codes)) => ArgSrc::Dict {
                        dict,
                        codes,
                        hashes: if hashing {
                            vec![None; dict.len() + 1]
                        } else {
                            Vec::new()
                        },
                        seen: CodeCache::default(),
                    },
                    None => ArgSrc::Strs(v),
                }),
                _ => Err(Error::internal("expected string column")),
            };
        }
        Ok(match c {
            ColumnRef::Attr(k) | ColumnRef::Resource(k) | ColumnRef::Field(k, _) => {
                let (scope, id) = if !matches!(c, ColumnRef::Resource(_)) {
                    (Scope::Attributes, ColumnId::Attributes)
                } else {
                    (Scope::Resource, ColumnId::ResourceAttributes)
                };
                if let Some(t) = self.text.keys.get(scope, k) {
                    ArgSrc::Text(t)
                } else if let Some(col) = self.shredded.get(scope, k) {
                    ArgSrc::Values(col)
                } else if self.raw.get(scope, k).is_some() {
                    // Encoded values: decoding is what evaluation does.
                    ArgSrc::Eval(e)
                } else {
                    match self.col(id)? {
                        ColumnData::Maps(v) => ArgSrc::Map(v, k),
                        _ => return Err(Error::internal("expected map column")),
                    }
                }
            }
            ColumnRef::Body => match self.text.cols.get(ColumnId::Body) {
                Some(t) => ArgSrc::Text(t),
                None => match self.col(ColumnId::Body)? {
                    ColumnData::Values(v) => ArgSrc::Values(v),
                    _ => return Err(Error::internal("expected value column")),
                },
            },
            ColumnRef::Severity => match self.col(ColumnId::Severity)? {
                ColumnData::U8s(v) => ArgSrc::Severity(v),
                _ => return Err(Error::internal("expected severity column")),
            },
            // Scalars (no heap) and whole maps: evaluate.
            _ => ArgSrc::Eval(e),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use std::collections::HashMap;
    use std::sync::Arc;

    use proptest::prelude::*;
    use stratadb_common::TenantId;

    use super::*;

    fn value(k: u8) -> Option<Value> {
        Some(match k % 10 {
            0 => return None,
            1 => Value::Null,
            2 => Value::Int(i64::from(k % 4)),
            3 => Value::Float(f64::from(k % 4)),
            4 => Value::Float(f64::NAN),
            5 => Value::Bool(k.is_multiple_of(2)),
            6 => Value::List(Vec::new()),
            7 => Value::Timestamp(i64::from(k)),
            _ => Value::String(format!("v{}", k % 5)),
        })
    }

    fn batch(
        t: &TenantId,
        dict: Vec<String>,
        codes: Vec<u32>,
        plain: Vec<Option<String>>,
        vals: Vec<u8>,
    ) -> Batch<'_> {
        let n = codes.len();
        let mut cols = HashMap::new();
        cols.insert(
            ColumnId::Service,
            ColumnData::Strs(StrColumn::from_dict(dict, codes).unwrap()),
        );
        cols.insert(
            ColumnId::TraceId,
            ColumnData::Strs(StrColumn::from_options(plain).unwrap()),
        );
        cols.insert(
            ColumnId::Severity,
            ColumnData::U8s(Arc::new(vals.iter().map(|v| v.wrapping_mul(3)).collect())),
        );
        cols.insert(
            ColumnId::Body,
            ColumnData::Values(Arc::new(vals.iter().map(|v| value(*v)).collect())),
        );
        cols.insert(
            ColumnId::Attributes,
            ColumnData::Maps(Arc::new(
                vals.iter()
                    .map(|v| {
                        value(v.wrapping_mul(7))
                            .map(|x| ("a".to_owned(), x))
                            .into_iter()
                            .collect()
                    })
                    .collect(),
            )),
        );
        let mut shredded = crate::exec::ByScope::default();
        shredded.insert(
            Scope::Attributes,
            "s".to_owned(),
            vals.iter().map(|v| value(v.wrapping_add(3))).collect(),
        );
        Batch {
            len: n,
            tenant: t,
            cols: cols.into_iter().collect(),
            shredded,
            raw: Default::default(),
            text: Default::default(),
        }
    }

    proptest! {
        /// Every source answers exactly what evaluating the row gives.
        #[test]
        fn sources_equal_evaluation(
            dict_len in 0usize..6,
            rows in proptest::collection::vec((any::<u32>(), any::<u8>(), any::<bool>()), 1..80),
        ) {
            let t = TenantId::new("t").unwrap();
            // Entry 0 is the empty string: present, not missing.
            let dict: Vec<String> = (0..dict_len)
                .map(|k| if k == 0 { String::new() } else { format!("d{k}") })
                .collect();
            let codes: Vec<u32> = rows.iter().map(|r| r.0 % (dict_len as u32 + 1)).collect();
            let plain: Vec<Option<String>> = rows
                .iter()
                .map(|r| r.2.then(|| if r.1 % 9 == 0 { String::new() } else { format!("p{}", r.1 % 9) }))
                .collect();
            let vals: Vec<u8> = rows.iter().map(|r| r.1).collect();
            let b = batch(&t, dict, codes, plain, vals);
            let exprs = [
                Expr::Column(ColumnRef::Service),
                Expr::Column(ColumnRef::TraceId),
                Expr::Column(ColumnRef::Severity),
                Expr::Column(ColumnRef::Body),
                Expr::Column(ColumnRef::Attr("a".into())),
                Expr::Column(ColumnRef::Attr("s".into())),
                Expr::Column(ColumnRef::Attr("none".into())),
            ];
            for e in &exprs {
                let mut src = b.arg_source(e, true).unwrap();
                let plain_src = b.arg_source(e, false).unwrap();
                // Twice over the rows: the second pass reads cached hashes.
                for i in (0..b.len).chain(0..b.len) {
                    let d = eval_expr(e, &b, i).unwrap();
                    let want_present = !matches!(d, None | Some(Value::Null));
                    let want_hash = d.as_ref().and_then(value_hash);
                    prop_assert_eq!(src.present(&b, i).unwrap(), want_present, "{:?} row {}", e, i);
                    prop_assert_eq!(plain_src.present(&b, i).unwrap(), want_present);
                    prop_assert_eq!(src.hash(&b, i).unwrap(), want_hash, "{:?} row {}", e, i);
                    let got = src.get(&b, i).unwrap();
                    prop_assert_eq!(got.present(), want_present);
                    prop_assert_eq!(got.type_name(), d.as_ref().map_or("missing", Value::type_name));
                    // `{:?}` so NaN equals NaN.
                    prop_assert_eq!(format!("{:?}", got.into_value()), format!("{d:?}"));
                }
            }
        }
    }

    #[test]
    fn dictionary_hashes_are_cached_and_charged() {
        let t = TenantId::new("t").unwrap();
        let dict: Vec<String> = (0..100).map(|k| format!("d{k}")).collect();
        let b = batch(&t, dict, vec![1, 2, 1, 0], vec![None; 4], vec![0; 4]);
        let e = Expr::Column(ColumnRef::Service);
        let mut src = b.arg_source(&e, true).unwrap();
        assert_eq!(src.heap_bytes(), 101 * std::mem::size_of::<Option<u64>>());
        for i in 0..4 {
            src.hash(&b, i).unwrap();
        }
        let ArgSrc::Dict { hashes, .. } = &src else {
            panic!("expected a dictionary source");
        };
        // Only the codes seen were hashed; missing (0) never is.
        assert_eq!(hashes.iter().filter(|h| h.is_some()).count(), 2);
        assert_eq!(hashes[1], Some(str_hash("d0")));
        // Presence tests need no cache.
        assert_eq!(b.arg_source(&e, false).unwrap().heap_bytes(), 0);
    }

    /// Values for the order test: every sort rank, ties within a rank,
    /// numbers that only exact comparison orders (`2^53 + 1` against
    /// `2^53`), NaN, empty and case-differing strings, lists and maps.
    fn sort_value(k: u8) -> Option<Value> {
        const BIG: i64 = 1 << 53;
        Some(match k % 24 {
            0 => return None,
            1 => Value::Null,
            2 => Value::Int(BIG + 1),
            3 => Value::Float(BIG as f64),
            4 => Value::UInt(BIG as u64),
            5 => Value::Int(-1),
            6 => Value::Float(-0.5),
            7 => Value::Float(f64::NAN),
            8 => Value::Bool(false),
            9 => Value::Bool(true),
            10 => Value::Timestamp(-3),
            11 => Value::Timestamp(7),
            12 => Value::String(String::new()),
            13 => Value::String("B".into()),
            14 => Value::String("a".into()),
            15 => Value::String("ab".into()),
            16 => Value::Bytes(vec![1]),
            17 => Value::Bytes(Vec::new()),
            18 => Value::List(vec![Value::Int(1)]),
            19 => Value::List(Vec::new()),
            20 => Value::Map(BTreeMap::from([("k".to_owned(), Value::Int(1))])),
            21 => Value::Map(BTreeMap::new()),
            22 => Value::UInt(u64::MAX),
            _ => Value::Float(f64::INFINITY),
        })
    }

    /// Every borrowed form of `d` that an evaluation can produce.
    fn forms(d: &Option<Value>) -> Vec<ArgRef<'_>> {
        match d {
            None => vec![ArgRef::Missing],
            Some(v) => {
                let mut f = vec![ArgRef::Val(v), ArgRef::Owned(v.clone())];
                if let Value::String(s) = v {
                    f.push(ArgRef::Str(s));
                }
                f
            }
        }
    }

    #[test]
    fn borrowed_sort_order_equals_sort_cmp() {
        // Exhaustive over the value table: every pair, every form.
        let vals: Vec<Option<Value>> = (0..24).map(sort_value).collect();
        let mut pairs = 0;
        for a in &vals {
            for b in &vals {
                let want = crate::eval::sort_cmp(a, b);
                for f in forms(a) {
                    assert_eq!(sort_cmp(&f, b), want, "{a:?} vs {b:?} as {f:?}");
                    pairs += 1;
                }
            }
        }
        assert!(pairs > 24 * 24 * 2);
    }
}
