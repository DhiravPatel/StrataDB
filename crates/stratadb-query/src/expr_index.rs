//! Finds repeated expressions without comparing every pair.
//!
//! A query of 64 KiB can hold thousands of conditions, output columns or
//! sort keys, and it is planned before admission. The planner therefore
//! looks repetitions up by hash. `==` still decides, so the same expressions
//! are repetitions as when all pairs are compared: `1` and `1.0` differ,
//! `0.0` and `-0.0` do not, and a NaN equals nothing.

use std::hash::{BuildHasher, Hash, Hasher};

use hashbrown::HashTable;
use stratadb_schema::Value;

use crate::ast::{AggFunc, Expr};

/// Lists up to this long are compared one by one: most queries have no longer
/// one, and an expression is then not hashed again on every level it is
/// nested in.
const SHORT: usize = 8;

/// Finds expressions in a list the caller holds. `at` returns the expression
/// at a position.
#[derive(Default)]
pub(crate) struct ExprIndex {
    /// Positions below this one hold all expressions recorded so far.
    len: usize,
    hasher: ahash::RandomState,
    /// Hash and position of the distinct expressions of a list that is not
    /// [`SHORT`]; empty for one that is.
    table: HashTable<(u64, usize)>,
}

impl ExprIndex {
    /// Index the expressions of a complete list.
    pub fn of<'e>(exprs: impl Iterator<Item = &'e Expr>, at: impl Fn(usize) -> &'e Expr) -> Self {
        let mut index = Self::default();
        for (i, e) in exprs.enumerate() {
            index.find_or_add(e, i, &at);
        }
        index
    }

    /// The position of the first expression equal to `e`.
    pub fn find<'e>(&self, e: &Expr, at: impl Fn(usize) -> &'e Expr) -> Option<usize> {
        if self.table.is_empty() {
            (0..self.len).find(|i| same(at(*i), e))
        } else {
            self.find_hashed(self.hash(e), e, at)
        }
    }

    /// The position of the first expression equal to `e`; when there is
    /// none, `e` is recorded at position `next`, the end of the list.
    pub fn find_or_add<'e>(
        &mut self,
        e: &Expr,
        next: usize,
        at: impl Fn(usize) -> &'e Expr,
    ) -> Option<usize> {
        if self.table.is_empty() {
            let found = self.find(e, &at);
            if found.is_none() {
                self.len = next + 1;
                if self.len > SHORT {
                    (0..next).for_each(|i| {
                        self.find_or_add_hashed(at(i), i, &at);
                    });
                    self.find_or_add_hashed(e, next, at);
                }
            }
            return found;
        }
        self.find_or_add_hashed(e, next, at)
    }

    fn find_or_add_hashed<'e>(
        &mut self,
        e: &Expr,
        next: usize,
        at: impl Fn(usize) -> &'e Expr,
    ) -> Option<usize> {
        let hash = self.hash(e);
        let found = self.find_hashed(hash, e, at);
        if found.is_none() {
            self.table.insert_unique(hash, (hash, next), |x| x.0);
        }
        found
    }

    fn find_hashed<'e>(
        &self,
        hash: u64,
        e: &Expr,
        at: impl Fn(usize) -> &'e Expr,
    ) -> Option<usize> {
        self.table
            .find(hash, |&(h, i)| h == hash && same(at(i), e))
            .map(|x| x.1)
    }

    /// Equal expressions have equal hashes.
    fn hash(&self, e: &Expr) -> u64 {
        let mut h = self.hasher.build_hasher();
        e.walk(&mut |x| {
            #[cfg(test)]
            work::add();
            hash_node(x, &mut h);
        });
        h.finish()
    }
}

fn same(a: &Expr, b: &Expr) -> bool {
    #[cfg(test)]
    work::add();
    a == b
}

/// What `e` holds besides the expressions `Expr::walk` visits.
fn hash_node(e: &Expr, h: &mut impl Hasher) {
    std::mem::discriminant(e).hash(h);
    match e {
        Expr::Column(c) => c.hash(h),
        Expr::Literal(v) => hash_value(v, h),
        Expr::Cmp(_, op, _) => std::mem::discriminant(op).hash(h),
        Expr::And(v) | Expr::Or(v) => v.len().hash(h),
        Expr::Not(_) => {}
        Expr::IsNull { negated, .. } | Expr::IsMissing { negated, .. } => negated.hash(h),
        Expr::InList { list, negated, .. } => {
            negated.hash(h);
            list.len().hash(h);
            list.iter().for_each(|v| hash_value(v, h));
        }
        Expr::Like {
            pattern,
            negated,
            case_insensitive,
            ..
        } => (pattern, negated, case_insensitive).hash(h),
        Expr::TimeBucket { width_ns, .. } => width_ns.hash(h),
        Expr::Agg { func, arg } => {
            (std::mem::discriminant(func), arg.is_some()).hash(h);
            match func {
                AggFunc::ApproxQuantile(q) => q.hash(h),
                AggFunc::ApproxTopK(k) => k.hash(h),
                AggFunc::Count
                | AggFunc::Min
                | AggFunc::Max
                | AggFunc::Sum
                | AggFunc::Avg
                | AggFunc::CountDistinct
                | AggFunc::ApproxCountDistinct => {}
            }
        }
        Expr::Computed { name, from } => (name, from).hash(h),
    }
}

fn hash_value(v: &Value, h: &mut impl Hasher) {
    std::mem::discriminant(v).hash(h);
    match v {
        Value::Null => {}
        Value::Bool(x) => x.hash(h),
        Value::Int(x) | Value::Timestamp(x) => x.hash(h),
        Value::UInt(x) => x.hash(h),
        // `-0.0 + 0.0` is `0.0`: the two are equal.
        Value::Float(x) => (x + 0.0).to_bits().hash(h),
        Value::String(x) => x.hash(h),
        Value::Bytes(x) => x.hash(h),
        Value::List(x) => {
            x.len().hash(h);
            x.iter().for_each(|v| hash_value(v, h));
        }
        Value::Map(x) => {
            x.len().hash(h);
            for (k, v) in x {
                k.hash(h);
                hash_value(v, h);
            }
        }
    }
}

/// Counts the comparisons and the hashed nodes on this thread.
#[cfg(test)]
mod work {
    use std::cell::Cell;

    thread_local!(static COUNT: Cell<u64> = const { Cell::new(0) });

    pub fn add() {
        COUNT.set(COUNT.get() + 1);
    }

    /// What `f` adds.
    pub fn by<T>(f: impl FnOnce() -> T) -> (T, u64) {
        COUNT.set(0);
        let out = f();
        (out, COUNT.get())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;
    use crate::ast::{CmpOp, ColumnRef, Quantile, Slot, Statement, TopKSize};
    use crate::parser::{parse, ParseLimits};
    use crate::plan::{fold, Plan};

    /// Values that are easily taken for one another.
    fn value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (0i64..3).prop_map(Value::Int),
            (0u64..3).prop_map(Value::UInt),
            (0i64..3).prop_map(Value::Timestamp),
            prop::sample::select(vec![0.0, -0.0, 1.0, 2.0, f64::NAN, -f64::NAN])
                .prop_map(Value::Float),
            prop::sample::select(vec!["", "1", "a", "A", "a "]).prop_map(Value::from),
            prop::sample::select(vec![b"".to_vec(), b"1".to_vec()]).prop_map(Value::Bytes),
        ];
        leaf.prop_recursive(2, 6, 2, |v| {
            prop_oneof![
                prop::collection::vec(v.clone(), 0..3).prop_map(Value::List),
                prop::collection::btree_map("[ab]", v, 0..3).prop_map(Value::Map),
            ]
        })
    }

    fn expr() -> impl Strategy<Value = Expr> {
        let column = prop::sample::select(vec![
            ColumnRef::Body,
            ColumnRef::Service,
            ColumnRef::Attr("a".into()),
            ColumnRef::Attr("A".into()),
            ColumnRef::Resource("a".into()),
        ]);
        let leaf = prop_oneof![
            column.prop_map(Expr::Column),
            value().prop_map(Expr::Literal)
        ];
        leaf.prop_recursive(2, 8, 2, |e| {
            let x = || e.clone().prop_map(Box::new);
            let op = prop::sample::select(vec![CmpOp::Eq, CmpOp::Ne, CmpOp::Lt]);
            prop_oneof![
                (x(), op, x()).prop_map(|(a, op, b)| Expr::Cmp(a, op, b)),
                prop::collection::vec(e.clone(), 2..4).prop_map(Expr::And),
                prop::collection::vec(e.clone(), 2..4).prop_map(Expr::Or),
                x().prop_map(Expr::Not),
                (x(), any::<bool>()).prop_map(|(expr, negated)| Expr::IsNull { expr, negated }),
                (x(), any::<bool>()).prop_map(|(expr, negated)| Expr::IsMissing { expr, negated }),
                (x(), prop::collection::vec(value(), 1..3), any::<bool>()).prop_map(
                    |(expr, list, negated)| Expr::InList {
                        expr,
                        list,
                        negated
                    }
                ),
                (x(), "[a%]{0,2}", any::<bool>(), any::<bool>()).prop_map(
                    |(expr, pattern, negated, case_insensitive)| Expr::Like {
                        expr,
                        pattern,
                        negated,
                        case_insensitive
                    }
                ),
                (x(), 1i64..3).prop_map(|(expr, width_ns)| Expr::TimeBucket { width_ns, expr }),
                (prop::option::of(x()), 0u8..6).prop_map(|(arg, f)| Expr::Agg {
                    func: match f {
                        0 => AggFunc::Count,
                        1 => AggFunc::ApproxQuantile(Quantile::new(0.5).unwrap()),
                        2 => AggFunc::ApproxQuantile(Quantile::new(0.9).unwrap()),
                        3 => AggFunc::CountDistinct,
                        4 => AggFunc::ApproxTopK(TopKSize::new(1).unwrap()),
                        _ => AggFunc::ApproxTopK(TopKSize::new(2).unwrap()),
                    },
                    arg,
                }),
                (0usize..2, any::<bool>()).prop_map(|(i, agg)| Expr::Computed {
                    name: "a".into(),
                    from: if agg { Slot::Agg(i) } else { Slot::Group(i) },
                }),
            ]
        })
    }

    proptest! {
        /// The index finds what comparing with every earlier expression
        /// finds, whatever values the expressions hold.
        #[test]
        fn finds_what_comparing_all_pairs_finds(list in prop::collection::vec(expr(), 0..40)) {
            let mut index = ExprIndex::default();
            let mut kept: Vec<&Expr> = Vec::new();
            for e in &list {
                let want = kept.iter().position(|k| *k == e);
                prop_assert_eq!(index.find(e, |i| kept[i]), want);
                prop_assert_eq!(index.find_or_add(e, kept.len(), |i| kept[i]), want);
                if want.is_none() {
                    kept.push(e);
                }
            }
            let whole = ExprIndex::of(list.iter(), |i| &list[i]);
            for e in &list {
                prop_assert_eq!(whole.find(e, |i| &list[i]), list.iter().position(|k| k == e));
            }
        }
    }

    /// Which literals of a chain are repetitions, whether the chain is short
    /// or long enough to be hashed.
    #[test]
    fn numbers_repeat_only_as_the_same_type() {
        let cmp = |v: Value| {
            let c = Box::new(Expr::Column(ColumnRef::Body));
            Expr::Cmp(c, CmpOp::Eq, Box::new(Expr::Literal(v)))
        };
        let numbers = [
            Value::Int(1),
            Value::Float(1.0),
            Value::UInt(1),
            Value::Float(1.0),
            Value::Float(0.0),
            Value::Float(-0.0),
            Value::Float(f64::NAN),
            Value::Float(f64::NAN),
            Value::Int(1),
        ];
        for others in [0, SHORT] {
            let others = (0..others).map(|i| Value::String(i.to_string()));
            let chain: Vec<Expr> = others.clone().chain(numbers.clone()).map(cmp).collect();
            let Expr::Or(kept) = fold(&Expr::Or(chain)) else {
                panic!("folded away")
            };
            // Both NaNs stay; the first of the two zeros does.
            let first = [0, 1, 2, 4, 6, 7].map(|i| numbers[i].clone());
            let text = |e: Expr| format!("{e:?}");
            assert_eq!(
                kept.into_iter().map(text).collect::<Vec<_>>(),
                others.chain(first).map(cmp).map(text).collect::<Vec<_>>()
            );
        }
    }

    /// `n` terms and the first one again, joined by `sep`.
    fn terms(n: usize, sep: &str, term: impl Fn(usize) -> String) -> String {
        let all: Vec<String> = (0..n).chain([0]).map(term).collect();
        all.join(sep)
    }

    /// Queries that hold as many distinct expressions of one kind as fit in
    /// the longest text, and how many they hold.
    fn worst_cases() -> Vec<(&'static str, String, usize)> {
        let w = "SELECT body FROM logs WHERE ";
        let key = |i: usize| format!("attributes['{i:x}']");
        vec![
            (
                "and",
                w.to_owned() + &terms(4400, " AND ", |i| format!("body={i}")),
                4400,
            ),
            (
                "or",
                w.to_owned() + &terms(4400, " OR ", |i| format!("body={i}")),
                4400,
            ),
            (
                // Every level holds the ones below it.
                "nested",
                format!(
                    "{w}{}{}{}",
                    "(".repeat(60),
                    terms(4200, " OR ", |i| format!("body={i}")),
                    ") AND body='a') OR body='b'".repeat(30)
                ),
                4200,
            ),
            (
                "in and not",
                w.to_owned() + &terms(2200, " AND ", |i| format!("NOT body IN ({i}, 'x')")),
                2200,
            ),
            (
                "aggregates",
                format!(
                    "SELECT {} FROM logs",
                    terms(5200, ",", |i| format!("min({i})"))
                ),
                5200,
            ),
            (
                "groups",
                // Numbers alone are positions in the select list.
                format!(
                    "SELECT {} FROM logs GROUP BY {}",
                    terms(5200, ",", |i| i.to_string()),
                    terms(5200, ",", |i| (i + 1).to_string())
                ),
                5200,
            ),
            (
                "sorted outputs",
                format!(
                    "SELECT {} FROM logs ORDER BY {}",
                    terms(1600, ",", key),
                    terms(1600, ",", key)
                ),
                1600,
            ),
            (
                "hidden sort keys",
                format!("SELECT body FROM logs ORDER BY {}", terms(3300, ",", key)),
                3300,
            ),
            (
                "distinct",
                format!(
                    "SELECT DISTINCT {} FROM logs",
                    terms(10_500, ",", |i| i.to_string())
                ),
                10_500,
            ),
            (
                "aggregates of having",
                format!(
                    "SELECT min(0) FROM logs HAVING {}",
                    terms(3700, " AND ", |i| format!("min({i})>1"))
                ),
                3700,
            ),
            (
                "group keys in having",
                format!(
                    "SELECT count(*) FROM logs GROUP BY {} HAVING {}",
                    terms(1400, ",", key),
                    terms(1400, " OR ", |i| key(i) + "=1")
                ),
                1400,
            ),
            (
                "aliases",
                format!(
                    "SELECT {} FROM logs GROUP BY {} HAVING {} ORDER BY {}",
                    terms(1100, ",", |i| format!("{} AS a{i}", key(i))),
                    terms(1100, ",", |i| format!("a{i}")),
                    terms(1100, " OR ", |i| format!("a{i}=1")),
                    terms(1100, ",", |i| format!("a{i}"))
                ),
                1100,
            ),
            (
                // One name of a long key, again and again.
                "one alias",
                format!(
                    "SELECT body IN ({}) AS a FROM logs GROUP BY {} HAVING {}",
                    terms(4000, ",", |i| i.to_string()),
                    terms(6000, ",", |_| "a".to_owned()),
                    terms(3000, " OR ", |i| format!("a={i}"))
                ),
                3000,
            ),
        ]
    }

    /// Planning runs before admission, so no query may make it compare
    /// expressions pair by pair (4400 conditions made 9.7 million
    /// comparisons), nor look at a nested one again on every level: it does
    /// less of both than the text has bytes.
    #[test]
    fn finding_repetitions_in_the_longest_queries_is_linear_work() {
        for (name, sql, n) in worst_cases() {
            let limit = ParseLimits::default().max_query_bytes;
            let bytes = sql.len();
            assert!(bytes <= limit, "{name}: {bytes} bytes");
            assert!(bytes > limit * 3 / 4, "{name}: only {bytes} bytes");
            let stmt: Statement = parse(&sql, &ParseLimits::default()).unwrap();
            let (plan, work) = work::by(|| Plan::new(stmt).unwrap());
            assert!(work > n as u64, "{name}: {work}, not looked up here");
            assert!(work < bytes as u64, "{name}: {work} for {bytes} bytes");
            // The term that is there twice is kept once (in GROUP BY, only
            // for DISTINCT and names of select items).
            let mut longest = plan.aggregates.len().max(plan.order.len());
            if name != "groups" && name != "group keys in having" {
                longest = longest.max(plan.group_by.len());
            }
            plan.filter.iter().chain(&plan.having).for_each(|f| {
                f.walk(&mut |e| {
                    if let Expr::And(v) | Expr::Or(v) = e {
                        longest = longest.max(v.len());
                    }
                });
            });
            if name != "groups" {
                assert_eq!(longest, n, "{name}");
            }
        }
    }

    /// Repeated sort keys go: they decide nothing, and a query could make
    /// `EXPLAIN` print a long output name thousands of times.
    #[test]
    fn a_repeated_sort_key_is_dropped() {
        let order = |q: &str| {
            let stmt = parse(q, &ParseLimits::default()).unwrap();
            Plan::new(stmt).unwrap().order
        };
        assert_eq!(
            order("SELECT body AS b, service FROM logs ORDER BY 2, b DESC, trace_id, body, 2 DESC, trace_id DESC, span_id"),
            order("SELECT body AS b, service FROM logs ORDER BY 2, b DESC, trace_id, span_id")
        );
    }

    #[test]
    fn maps_hash_by_content() {
        let map = |v: i64| {
            Expr::Literal(Value::Map(BTreeMap::from([(
                "k".to_owned(),
                Value::Int(v),
            )])))
        };
        let index = ExprIndex::default();
        assert_eq!(index.hash(&map(1)), index.hash(&map(1)));
        assert_ne!(index.hash(&map(1)), index.hash(&map(2)));
    }
}
