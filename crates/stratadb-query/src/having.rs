//! `HAVING` (ADR-0074): a condition on finished groups.
//!
//! The planner replaces every group key, aggregate and select alias in the
//! condition by a leaf that says where the value is ([`Slot`]). What is left
//! runs through the same evaluator as `WHERE`, on a group instead of a row,
//! after the partial results of all sources are merged and before anything
//! is sorted or cut to the `LIMIT`. So the scan, the metadata answers and the
//! partial cache do not know about it: they only see its aggregates among
//! those of the plan.

use std::cell::OnceCell;

use stratadb_common::{Error, Result};
use stratadb_schema::Value;

use crate::args::ArgRef;
use crate::ast::{AggFunc, ColumnRef, Expr, Slot};
use crate::diag::clip;
use crate::eval::Datum;
use crate::exec::{eval_truth, AggState, Leaves};
use crate::expr_index::ExprIndex;
use crate::groups::{decode_keys, GroupTable};
use crate::plan::{check_class, class_of_expr, Class, OutputSource};

/// The aggregates a plan computes, each once. Found by hash: a query can
/// hold thousands.
#[derive(Default)]
pub(crate) struct Aggregates {
    /// [`Expr::Agg`]s.
    calls: Vec<Expr>,
    index: ExprIndex,
}

impl Aggregates {
    /// The index of the aggregate `call`, added when it is new.
    pub(crate) fn find_or_add(&mut self, call: &Expr) -> usize {
        let next = self.calls.len();
        let found = self.index.find_or_add(call, next, |i| &self.calls[i]);
        found.unwrap_or_else(|| {
            self.calls.push(call.clone());
            next
        })
    }

    /// The function and the argument of each.
    pub(crate) fn into_list(self) -> Vec<(AggFunc, Option<Expr>)> {
        let parts = |e| match e {
            Expr::Agg { func, arg } => Some((func, arg.map(|a| *a))),
            _ => None,
        };
        self.calls.into_iter().filter_map(parts).collect()
    }
}

/// What a `HAVING` condition can refer to.
pub(crate) struct Binder<'a> {
    /// Where the value of each select item is.
    pub outputs: &'a [OutputSource],
    pub group_by: &'a [Expr],
    /// Of `group_by`.
    pub group_index: &'a ExprIndex,
    pub aggregates: &'a mut Aggregates,
}

impl Binder<'_> {
    /// Makes every value in `e` that is ready per group a leaf. It works in
    /// place and leaves the rest to other functions, which keeps the stack of
    /// one nesting level small (`tests/deep_queries.rs`).
    pub(crate) fn bind(&mut self, e: &mut Expr) -> Result<()> {
        if let Some(leaf) = self.leaf(e)? {
            *e = leaf;
            return Ok(());
        }
        e.each_operand(&mut |x| self.bind(x))?;
        self.check_types(e)
    }

    /// The leaf for all of `e`, if the value of `e` is ready.
    fn leaf(&mut self, e: &Expr) -> Result<Option<Expr>> {
        let (name, from) = match e {
            Expr::Literal(_) => return Ok(None),
            Expr::Computed {
                name,
                from: Slot::Item(i),
            } => match self.outputs.get(*i) {
                Some(OutputSource::Agg(i)) => (name.clone(), Slot::Agg(*i)),
                Some(OutputSource::Group(i)) => (name.clone(), Slot::Group(*i)),
                _ => return Err(Error::internal("alias of no group key or aggregate")),
            },
            // The largest part that is a group key counts: with
            // `GROUP BY time_bucket(..)` that call is a key, its column is not.
            e => match (self.group_index.find(e, |i| &self.group_by[i]), e) {
                (Some(i), e) => (e.to_string(), Slot::Group(i)),
                (None, Expr::Agg { .. }) => {
                    (e.to_string(), Slot::Agg(self.aggregates.find_or_add(e)))
                }
                (None, Expr::Column(c)) => return Err(Error::invalid_input(must_be_grouped(c))),
                (None, _) => return Ok(None),
            },
        };
        Ok(Some(Expr::Computed { name, from }))
    }

    /// A count compared with text is never true: say so, as for columns.
    fn check_types(&self, e: &Expr) -> Result<()> {
        let check = |x: &Expr, v: &Value| match x {
            Expr::Computed { name, from } => check_class(name, self.class(*from), v),
            _ => Ok(()),
        };
        match e {
            Expr::Cmp(a, _, b) => match (a.as_ref(), b.as_ref()) {
                (x, Expr::Literal(v)) | (Expr::Literal(v), x) => check(x, v),
                _ => Ok(()),
            },
            Expr::InList { expr, list, .. } => list.iter().try_for_each(|v| check(expr, v)),
            // An empty text is comparable with whatever LIKE can match.
            Expr::Like { expr, .. } => check(expr, &Value::String(String::new())),
            _ => Ok(()),
        }
    }

    fn class(&self, from: Slot) -> Class {
        match from {
            Slot::Group(i) => class_of_expr(&self.group_by[i]),
            Slot::Agg(i) => match self.aggregates.calls.get(i) {
                Some(Expr::Agg { func, arg }) => match func {
                    AggFunc::Min | AggFunc::Max => {
                        arg.as_deref().map_or(Class::Dynamic, class_of_expr)
                    }
                    // Every function by name, so that a new one says what it is.
                    AggFunc::Count
                    | AggFunc::Sum
                    | AggFunc::Avg
                    | AggFunc::CountDistinct
                    | AggFunc::ApproxCountDistinct
                    | AggFunc::ApproxQuantile(_) => Class::Number,
                    // A list, which no literal is equal to.
                    AggFunc::ApproxTopK(_) => Class::Dynamic,
                },
                _ => Class::Dynamic,
            },
            Slot::Item(_) => Class::Dynamic,
        }
    }
}

pub(crate) fn must_be_grouped(what: impl std::fmt::Display) -> String {
    let what = clip(what);
    format!("`{what}` must appear in GROUP BY or be inside an aggregate")
}

/// One finished group.
struct Group<'g> {
    keys: Vec<Datum>,
    states: &'g [AggState],
    /// The value of each aggregate, made when it is first asked for: that can
    /// cost far more than a comparison (`approx_top_k` builds a list), and a
    /// condition can name one aggregate a thousand times.
    values: Vec<OnceCell<Datum>>,
}

impl Leaves for Group<'_> {
    fn column<'s>(&'s self, c: &'s ColumnRef, _: usize) -> Result<ArgRef<'s>> {
        Err(Error::internal(format!("column {c} read from a group")))
    }

    fn computed(&self, from: Slot) -> Result<ArgRef<'_>> {
        let value = match from {
            Slot::Group(i) => &self.keys[i],
            Slot::Agg(i) => self.values[i].get_or_init(|| self.states[i].finish()),
            Slot::Item(_) => return Err(Error::internal("unplanned HAVING")),
        };
        Ok(value.as_ref().map_or(ArgRef::Missing, ArgRef::Val))
    }
}

/// Groups looked at between two calls of `check`.
const CHECK_EVERY: usize = 64;

/// The groups for which `having` is true, in their order. `check` stops a
/// query that is cancelled or out of time.
pub(crate) fn kept(
    having: &Expr,
    groups: &GroupTable<AggState>,
    n_keys: usize,
    mut check: impl FnMut() -> Result<()>,
) -> Result<Vec<usize>> {
    let mut reads_keys = false;
    having.walk(&mut |e| {
        reads_keys |= matches!(
            e,
            Expr::Computed {
                from: Slot::Group(_),
                ..
            }
        )
    });
    let mut kept = Vec::new();
    let mut values = Vec::new();
    for g in 0..groups.len() {
        if g % CHECK_EVERY == 0 {
            check()?;
        }
        let (key, states) = groups.group(g);
        let keys = if reads_keys {
            decode_keys(key, n_keys)?
        } else {
            Vec::new()
        };
        values.clear();
        values.resize_with(states.len(), OnceCell::new);
        let group = Group {
            keys,
            states,
            values,
        };
        if eval_truth(having, &group, 0)? == Some(true) {
            kept.push(g);
        }
        values = group.values;
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::group_key_bytes;
    use stratadb_common::codec::Encoder;

    #[test]
    fn checks_between_groups_and_stops_when_told() {
        let mut groups: GroupTable<AggState> = GroupTable::new(1);
        for i in 0..1000i64 {
            let key = group_key_bytes(&Some(Value::Int(i)));
            let mut e = Encoder::new();
            e.put_u32(key.len() as u32);
            e.put_raw(&key);
            let kb = e.into_inner();
            groups.insert(groups.hash(&kb), &kb, [AggState::Count(i as u64 % 10)]);
        }
        let of = |from, op, n| {
            let name = String::new();
            let value = Box::new(Expr::Computed { name, from });
            Expr::Cmp(value, op, Box::new(Expr::Literal(Value::Int(n))))
        };
        use crate::ast::CmpOp;
        let mut checks = 0;
        let e = Expr::and(
            of(Slot::Agg(0), CmpOp::Eq, 3),
            of(Slot::Group(0), CmpOp::Lt, 25),
        );
        let got = kept(&e, &groups, 1, || {
            checks += 1;
            Ok(())
        });
        assert_eq!(got.unwrap(), [3, 13, 23]);
        assert_eq!(checks, 1000usize.div_ceil(CHECK_EVERY));
        let mut left = 3;
        let got = kept(&e, &groups, 1, || {
            left -= 1;
            match left {
                0 => Err(Error::internal("stop")),
                _ => Ok(()),
            }
        });
        assert!(got.is_err());
    }
}
