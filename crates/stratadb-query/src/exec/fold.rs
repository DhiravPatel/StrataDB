//! One aggregate over a chunk's rows, with the loop chosen by where the
//! argument comes from instead of once per row.
//!
//! These are shortcuts for the common shapes. What an aggregate does with a
//! value is defined by [`AggState::update_ref`]; anything a shortcut does
//! not recognize goes there.

use stratadb_common::{Error, Result};
use stratadb_schema::Value;
use stratadb_storage::scan::{str_hash, value_hash};

use super::{AggState, Batch, Fold};
use crate::args::{ArgRef, ArgSrc};

/// Heap growth, and the position of the row that failed (as [`Fold::each`]).
type Folded = (usize, Option<(usize, Error)>);

/// Slots of [`Fold::each_new_code`]'s memory.
const RECENT: usize = 256;

impl Fold<'_> {
    /// `count(x)`.
    pub(super) fn count(self, b: &Batch<'_>, src: &ArgSrc<'_>) -> Folded {
        match src {
            ArgSrc::Dict { codes, .. } => self.count_if(|i| codes[i] != 0),
            ArgSrc::Text(t) => self.count_if(|i| t.span(i).is_some()),
            ArgSrc::Values(v) => {
                self.count_if(|i| !matches!(v[i].as_ref(), None | Some(Value::Null)))
            }
            src => self.each(|st, i| {
                if src.present(b, i)? {
                    st.update_count(1);
                }
                Ok(0)
            }),
        }
    }

    #[inline]
    fn count_if(self, present: impl Fn(usize) -> bool) -> Folded {
        self.each(|st, i| {
            st.update_count(u64::from(present(i)));
            Ok(0)
        })
    }

    /// `sum`, `avg`, `min`, `max` and quantiles of attribute values or the
    /// body.
    pub(super) fn values<'v>(self, get: impl Fn(usize) -> Option<&'v Value>) -> Folded {
        self.each(|st, i| match get(i) {
            None => Ok(0),
            Some(v) if st.fold_number(v) => Ok(0),
            Some(v) => st.update_ref(ArgRef::Val(v)),
        })
    }

    /// `min` and `max` of anything else.
    pub(super) fn extreme(self, b: &Batch<'_>, src: &ArgSrc<'_>) -> Folded {
        match src {
            ArgSrc::Dict { codes, .. } => {
                self.each_new_code(codes, |st, i| st.update_ref(src.get(b, i)?))
            }
            ArgSrc::Text(t) => self.each(|st, i| match t.get(i) {
                Some(s) if !st.keeps(s) => st.update_ref(ArgRef::Str(s)),
                _ => Ok(0),
            }),
            src => self.each(|st, i| st.update_ref(src.get(b, i)?)),
        }
    }

    /// `approx_count_distinct(x)`.
    pub(super) fn distinct(self, b: &Batch<'_>, src: &mut ArgSrc<'_>) -> Folded {
        match src {
            ArgSrc::Dict { codes, .. } => {
                let codes = *codes;
                self.each_new_code(codes, |st, i| {
                    Ok(src.hash(b, i)?.map_or(0, |h| st.insert_hash(h)))
                })
            }
            ArgSrc::Text(t) => {
                self.each(|st, i| Ok(t.get(i).map_or(0, |s| st.insert_hash(str_hash(s)))))
            }
            ArgSrc::Values(v) => self.each(|st, i| {
                let h = v[i].as_ref().and_then(value_hash);
                Ok(h.map_or(0, |h| st.insert_hash(h)))
            }),
            src => self.each(|st, i| Ok(src.hash(b, i)?.map_or(0, |h| st.insert_hash(h)))),
        }
    }

    /// `f` for the rows with a value (`codes[i] != 0`), for aggregates that
    /// the same value does not change a second time: a dictionary has few
    /// values, so the last (group, code) pairs are remembered and skipped.
    #[inline]
    fn each_new_code(
        self,
        codes: &[u32],
        mut f: impl FnMut(&mut AggState, usize) -> Result<usize>,
    ) -> Folded {
        let mut recent = [0u64; RECENT];
        let (states, n_aggs) = self.groups.all_states_mut();
        let mut grown = 0;
        for (n, &(i, g)) in self.rows.iter().enumerate() {
            let code = codes[i as usize];
            if code == 0 {
                continue;
            }
            // Never 0, the empty slot, as the code is not.
            let pair = (u64::from(g) << 32) | u64::from(code);
            let slot = (code.wrapping_add(g.wrapping_mul(37)) as usize) % RECENT;
            if recent[slot] == pair {
                continue;
            }
            match f(&mut states[g as usize * n_aggs + self.j], i as usize) {
                Ok(x) => grown += x,
                Err(e) => return (grown, Some((n, e))),
            }
            recent[slot] = pair;
        }
        (grown, None)
    }
}

impl AggState {
    /// A `min` or `max` of strings that `s` does not change.
    #[inline]
    fn keeps(&self, s: &str) -> bool {
        match self {
            AggState::Min(Some(Value::String(cur))) => cur.as_str() <= s,
            AggState::Max(Some(Value::String(cur))) => cur.as_str() >= s,
            _ => false,
        }
    }

    /// Fold a number in where that takes no more than arithmetic, exactly as
    /// [`AggState::update_ref`] does. False, with nothing changed, for
    /// everything else: other types, a type's first value, NaN in `min` and
    /// `max` (an error).
    #[inline(always)]
    fn fold_number(&mut self, v: &Value) -> bool {
        match (self, v) {
            (
                AggState::Sum {
                    float,
                    saw_float,
                    any,
                    ..
                },
                Value::Float(x),
            ) => {
                *float += x;
                *saw_float = true;
                *any = true;
                true
            }
            (AggState::Sum { int, any, .. }, Value::Int(x)) => {
                *int += i128::from(*x);
                *any = true;
                true
            }
            (AggState::Avg { sum, n }, Value::Float(x)) => {
                *sum += x;
                *n += 1;
                true
            }
            (AggState::Avg { sum, n }, Value::Int(x)) => {
                *sum += *x as f64;
                *n += 1;
                true
            }
            (AggState::Min(Some(Value::Float(cur))), Value::Float(x)) => {
                if x < cur {
                    *cur = *x;
                    return true;
                }
                x >= cur
            }
            (AggState::Max(Some(Value::Float(cur))), Value::Float(x)) => {
                if x > cur {
                    *cur = *x;
                    return true;
                }
                x <= cur
            }
            (AggState::Min(Some(Value::Int(cur))), Value::Int(x)) => {
                *cur = (*cur).min(*x);
                true
            }
            (AggState::Max(Some(Value::Int(cur))), Value::Int(x)) => {
                *cur = (*cur).max(*x);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use proptest::prelude::*;

    use super::*;
    use crate::ast::AggFunc;

    fn arb_value() -> impl Strategy<Value = Value> {
        let edge = vec![
            0.0,
            -0.0,
            1.5,
            -1.5,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        prop_oneof![
            6 => prop::sample::select(edge).prop_map(Value::Float),
            2 => any::<f64>().prop_map(Value::Float),
            4 => (-3i64..3).prop_map(Value::Int),
            1 => prop::sample::select(vec![i64::MIN, i64::MAX]).prop_map(Value::Int),
            1 => any::<u64>().prop_map(Value::UInt),
            1 => Just(Value::Null),
            1 => Just(Value::from("s")),
            1 => (-3i64..3).prop_map(Value::Timestamp),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// `keeps` holds only when folding the string in changes nothing.
        #[test]
        fn kept_extremes_do_not_change(
            max in any::<bool>(),
            values in prop::collection::vec("[ab]{0,3}", 0..8),
        ) {
            let mut st = AggState::new(if max { AggFunc::Max } else { AggFunc::Min });
            for v in &values {
                let (before, kept) = (format!("{st:?}"), st.keeps(v));
                st.update_ref(ArgRef::Str(v)).unwrap();
                prop_assert_eq!(kept, before == format!("{st:?}"));
            }
            let mut number = AggState::new(AggFunc::Min);
            number.update_ref(ArgRef::Val(&Value::Int(1))).unwrap();
            prop_assert!(!number.keeps("a"), "an error, not a kept value");
        }

        /// A number folded in by the shortcut leaves the state (bit for bit)
        /// that the definition leaves; one it refuses changes nothing.
        #[test]
        fn shortcuts_equal_the_definition(
            f in prop::sample::select(vec![AggFunc::Sum, AggFunc::Avg, AggFunc::Min, AggFunc::Max]),
            values in prop::collection::vec(arb_value(), 0..12),
        ) {
            let (mut quick, mut slow) = (AggState::new(f), AggState::new(f));
            for v in &values {
                let before = format!("{quick:?}");
                if quick.fold_number(v) {
                    slow.update_ref(ArgRef::Val(v)).unwrap();
                } else {
                    prop_assert_eq!(&before, &format!("{quick:?}"));
                    let (a, b) = (quick.update_ref(ArgRef::Val(v)), slow.update_ref(ArgRef::Val(v)));
                    prop_assert_eq!(a.is_ok(), b.is_ok());
                }
                prop_assert_eq!(format!("{quick:?}"), format!("{slow:?}"));
            }
        }
    }
}
