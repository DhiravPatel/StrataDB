//! Loops over a chunk of typed column values, for filters.
//!
//! A filter's first conjunct sees every row of a chunk, so its rows are one
//! run and the column can be read as a slice: no index per row and no bounds
//! checks, which lets the compiler use vector instructions. Scattered rows
//! are read by index. Both give the same answers.

use std::collections::BTreeMap;
use std::ops::Range;

use stratadb_schema::Value;

use crate::ast::CmpOp;
use crate::eval::Truth;

/// Entries a B-tree node holds: a map up to this size is one node.
const ONE_NODE: usize = 11;

/// `m.get(key)`. In a small map the keys are told apart by their length
/// first: most are ruled out without reading their text, which lies
/// somewhere else in memory.
#[inline]
pub(crate) fn attribute<'m>(m: &'m BTreeMap<String, Value>, key: &str) -> Option<&'m Value> {
    if m.len() > ONE_NODE {
        return m.get(key);
    }
    m.iter()
        .find(|(k, _)| k.as_str() == key)
        .map(|(_, value)| value)
}

/// The rows as one range when they are consecutive (`rows` is ascending).
#[inline]
fn run_of(rows: &[usize]) -> Option<Range<usize>> {
    let (first, last) = (*rows.first()?, *rows.last()?);
    (last - first + 1 == rows.len()).then_some(first..last + 1)
}

/// `out[i - base] = f(v[i])` for each of `rows` (ascending).
#[inline]
pub(crate) fn map_rows<T: Copy>(
    v: &[T],
    rows: &[usize],
    base: usize,
    out: &mut [Truth],
    f: impl Fn(T) -> Truth,
) {
    if let Some(run) = run_of(rows) {
        let at = run.start - base..run.end - base;
        if let (Some(v), Some(out)) = (v.get(run), out.get_mut(at)) {
            for (o, x) in out.iter_mut().zip(v) {
                *o = f(*x);
            }
            return;
        }
    }
    for &i in rows {
        out[i - base] = f(v[i]);
    }
}

/// `column OP literal` over integers as one range test: true exactly for
/// the values with `(lo <= v && v <= hi) == inside`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IntRange {
    lo: i64,
    hi: i64,
    inside: bool,
}

impl IntRange {
    /// `v op x`, or `x op v` when `flip`.
    pub(crate) fn new(op: CmpOp, x: i64, flip: bool) -> Self {
        let (op, inside) = match (op, flip) {
            (CmpOp::Ne, _) => (CmpOp::Eq, false),
            (CmpOp::Lt, true) => (CmpOp::Gt, true),
            (CmpOp::Le, true) => (CmpOp::Ge, true),
            (CmpOp::Gt, true) => (CmpOp::Lt, true),
            (CmpOp::Ge, true) => (CmpOp::Le, true),
            (op, _) => (op, true),
        };
        const NONE: (i64, i64) = (1, 0);
        let (lo, hi) = match op {
            CmpOp::Eq | CmpOp::Ne => (x, x),
            CmpOp::Lt => x.checked_sub(1).map_or(NONE, |hi| (i64::MIN, hi)),
            CmpOp::Le => (i64::MIN, x),
            CmpOp::Gt => x.checked_add(1).map_or(NONE, |lo| (lo, i64::MAX)),
            CmpOp::Ge => (x, i64::MAX),
        };
        Self { lo, hi, inside }
    }

    /// The test `v op lit` over an integer column whose values are
    /// timestamps (`ts`) or integers, when `lit` is of that type. Other
    /// literals follow the general comparison rules.
    pub(crate) fn of(op: CmpOp, lit: &Value, flip: bool, ts: bool) -> Option<Self> {
        match (lit, ts) {
            (Value::Timestamp(x), true) | (Value::Int(x), false) => Some(Self::new(op, *x, flip)),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn test(self, v: i64) -> bool {
        ((v >= self.lo) & (v <= self.hi)) == self.inside
    }
}

/// Append the rows `start + j` with `truth[j]` true to `sel`.
pub(crate) fn push_true(truth: &[Truth], start: usize, sel: &mut Vec<u32>) {
    let n = count_true(truth);
    if n == truth.len() {
        sel.extend(start as u32..(start + n) as u32);
    } else if n > 0 {
        sel.reserve(n);
        sel.extend(
            truth
                .iter()
                .enumerate()
                .filter(|(_, t)| **t == Some(true))
                .map(|(j, _)| (start + j) as u32),
        );
    }
}

/// How many of `truth` are true.
#[inline]
pub(crate) fn count_true(truth: &[Truth]) -> usize {
    truth
        .iter()
        .map(|t| usize::from(*t == Some(true)))
        .sum::<usize>()
}

/// The rows of `rows` whose truth in `out` is not false (they go on to the
/// next conjunct), replacing the contents of `rest`.
pub(crate) fn not_rejected(rows: &[usize], base: usize, out: &[Truth], rest: &mut Vec<usize>) {
    rest.clear();
    if let Some(run) = run_of(rows) {
        if let Some(out) = out.get(run.start - base..run.end - base) {
            let left = out.iter().map(|t| usize::from(*t != Some(false))).sum();
            if left == rows.len() {
                rest.extend(run);
            } else if left > 0 {
                rest.reserve(left);
                rest.extend(
                    out.iter()
                        .enumerate()
                        .filter(|(_, t)| **t != Some(false))
                        .map(|(j, _)| run.start + j),
                );
            }
            return;
        }
    }
    rest.extend(rows.iter().filter(|i| out[**i - base] != Some(false)));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use proptest::prelude::*;

    use super::*;
    use crate::eval;

    fn arb_int() -> impl Strategy<Value = i64> {
        prop_oneof![
            4 => -3i64..3,
            1 => prop::sample::select(vec![i64::MIN, i64::MIN + 1, i64::MAX - 1, i64::MAX]),
            1 => any::<i64>(),
        ]
    }

    fn arb_op() -> impl Strategy<Value = CmpOp> {
        prop::sample::select(vec![
            CmpOp::Eq,
            CmpOp::Ne,
            CmpOp::Lt,
            CmpOp::Le,
            CmpOp::Gt,
            CmpOp::Ge,
        ])
    }

    fn arb_truths() -> impl Strategy<Value = Vec<Truth>> {
        let t = prop::sample::select(vec![None, Some(true), Some(false)]);
        prop_oneof![
            4 => prop::collection::vec(t, 0..80),
            1 => (0usize..80).prop_map(|n| vec![Some(true); n]),
            1 => (0usize..80).prop_map(|n| vec![Some(false); n]),
        ]
    }

    fn rows_of(mask: &[bool], n: usize, base: usize) -> Vec<usize> {
        (0..n)
            .filter(|i| mask.get(*i).copied().unwrap_or(true))
            .map(|i| base + i)
            .collect()
    }

    proptest! {
        #[test]
        fn attribute_equals_get(
            m in prop::collection::btree_map("[ab]{0,4}", 0i64..9, 0..16),
            key in "[ab]{0,4}",
        ) {
            let m: BTreeMap<String, Value> =
                m.into_iter().map(|(k, v)| (k, Value::Int(v))).collect();
            prop_assert_eq!(attribute(&m, &key), m.get(&key));
        }

        /// The range test is the scalar comparison, for every operator, side
        /// and value, the ends of `i64` included.
        #[test]
        fn range_test_equals_comparison(
            v in arb_int(), x in arb_int(), op in arb_op(), flip in any::<bool>(), ts in any::<bool>(),
        ) {
            let value = |n| if ts { Value::Timestamp(n) } else { Value::Int(n) };
            let (a, b) = if flip { (x, v) } else { (v, x) };
            let ord = eval::compare_ref(Some(&value(a)), Some(&value(b))).unwrap();
            let want = match op {
                CmpOp::Eq => ord.is_eq(),
                CmpOp::Ne => ord.is_ne(),
                CmpOp::Lt => ord.is_lt(),
                CmpOp::Le => ord.is_le(),
                CmpOp::Gt => ord.is_gt(),
                CmpOp::Ge => ord.is_ge(),
            };
            prop_assert_eq!(IntRange::of(op, &value(x), flip, ts).unwrap().test(v), want);
            // Another type's literal is left to the general rules.
            prop_assert_eq!(IntRange::of(op, &value(x), flip, !ts), None);
        }

        /// A run read as a slice and scattered rows read by index both write
        /// exactly the rows asked for.
        #[test]
        fn rows_and_runs_agree(
            v in prop::collection::vec(-3i64..3, 1..80),
            mask in prop_oneof![Just(Vec::new()), prop::collection::vec(any::<bool>(), 80)],
            base in 0usize..5,
        ) {
            let mut column = vec![9; base];
            column.extend(&v);
            let rows = rows_of(&mask, v.len(), base);
            let mut got = vec![None; v.len()];
            map_rows(&column, &rows, base, &mut got, |x| Some(x > 0));
            for (j, x) in v.iter().enumerate() {
                let want = rows.contains(&(base + j)).then_some(*x > 0);
                prop_assert_eq!(got[j], want);
            }
        }

        #[test]
        fn selections_equal_filtering(
            truth in arb_truths(),
            mask in prop_oneof![Just(Vec::new()), prop::collection::vec(any::<bool>(), 80)],
            base in 0usize..5,
        ) {
            let mut sel = vec![7];
            push_true(&truth, base, &mut sel);
            let mut want = vec![7u32];
            want.extend((0..truth.len()).filter(|j| truth[*j] == Some(true)).map(|j| (base + j) as u32));
            prop_assert_eq!(count_true(&truth), want.len() - 1);
            prop_assert_eq!(sel, want);

            let rows = rows_of(&mask, truth.len(), base);
            let mut rest = vec![99];
            not_rejected(&rows, base, &truth, &mut rest);
            let want: Vec<usize> =
                rows.into_iter().filter(|i| truth[*i - base] != Some(false)).collect();
            prop_assert_eq!(rest, want);
        }
    }
}
