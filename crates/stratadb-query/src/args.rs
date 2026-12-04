//! Aggregate arguments read in place (ADR-0051).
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
use stratadb_schema::{Severity, Value};
use stratadb_storage::scan::{str_hash, value_hash};

use crate::ast::{ColumnRef, Expr};
use crate::eval::Datum;
use crate::exec::{eval_expr, Batch};

/// Where one aggregate argument's values come from in a batch.
pub(crate) enum ArgSrc<'b> {
    /// A dictionary-encoded string column (code 0 = missing, `k` =
    /// `dict[k - 1]`), with each code's hash computed on first use.
    Dict {
        dict: &'b [String],
        codes: &'b [u32],
        hashes: Vec<Option<u64>>,
    },
    Strs(&'b StrColumn),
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

impl ArgSrc<'_> {
    /// Heap held by the per-code hash cache (charged to the query while
    /// its batch is processed).
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            ArgSrc::Dict { hashes, .. } => hashes.capacity() * std::mem::size_of::<Option<u64>>(),
            _ => 0,
        }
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
            ArgSrc::Severity(_) => true,
            ArgSrc::Values(v) => countable(v[i].as_ref()),
            ArgSrc::Map(m, k) => countable(m[i].get(*k)),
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
            ArgSrc::Severity(v) => Some(str_hash(
                Severity::from_u8(v[i]).unwrap_or_default().as_str(),
            )),
            ArgSrc::Values(v) => v[i].as_ref().and_then(value_hash),
            ArgSrc::Map(m, k) => m[i].get(*k).and_then(value_hash),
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
                    },
                    None => ArgSrc::Strs(v),
                }),
                _ => Err(Error::internal("expected string column")),
            };
        }
        Ok(match c {
            ColumnRef::Attr(k) | ColumnRef::Resource(k) => {
                let (scope, id) = if matches!(c, ColumnRef::Attr(_)) {
                    (Scope::Attributes, ColumnId::Attributes)
                } else {
                    (Scope::Resource, ColumnId::ResourceAttributes)
                };
                let key = (scope, k.clone());
                if let Some(col) = self.shredded.get(&key) {
                    ArgSrc::Values(col)
                } else if self.raw.contains_key(&key) {
                    // Encoded values: decoding is what evaluation does.
                    ArgSrc::Eval(e)
                } else {
                    match self.col(id)? {
                        ColumnData::Maps(v) => ArgSrc::Map(v, k),
                        _ => return Err(Error::internal("expected map column")),
                    }
                }
            }
            ColumnRef::Body => match self.col(ColumnId::Body)? {
                ColumnData::Values(v) => ArgSrc::Values(v),
                _ => return Err(Error::internal("expected value column")),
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
        let mut shredded = HashMap::new();
        shredded.insert(
            (Scope::Attributes, "s".to_owned()),
            vals.iter().map(|v| value(v.wrapping_add(3))).collect(),
        );
        Batch {
            len: n,
            tenant: t,
            cols,
            shredded,
            raw: HashMap::new(),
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
            let dict: Vec<String> = (0..dict_len).map(|k| format!("d{k}")).collect();
            let codes: Vec<u32> = rows.iter().map(|r| r.0 % (dict_len as u32 + 1)).collect();
            let plain: Vec<Option<String>> = rows
                .iter()
                .map(|r| r.2.then(|| format!("p{}", r.1 % 9)))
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
}
