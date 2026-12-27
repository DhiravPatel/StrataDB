//! One generator for everything a query can combine, against a model that is
//! only this file: `DISTINCT`, `HAVING`, `BETWEEN`, keys written as
//! expression, alias or position, every aggregate, `ORDER BY`, `LIMIT`; over
//! segments and the memtable; with one worker and several, with the loops over
//! chunks and without, with partial results from the cache, in pages, and with
//! far too little memory, where a query continues on disk (ADR-0066) or says
//! that it cannot. Whatever the way, the rows are those of the model.
//!
//! `STRATADB_MODEL_CASES=n` runs `n` data sets instead of the few of a normal
//! test run, `STRATADB_MODEL_SEED=s` starts at data set `s`.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use stratadb_common::spill::SpillStore;
use stratadb_common::{ErrorKind, Result, TenantId};
use stratadb_query::{
    approx_top_k_capacity, execute, execute_page, identify, Datum, PageRequest, PartialCache,
    PlanKey, QueryOptions, QueryStats, StreamSink, APPROX_DISTINCT_EXACT_MAX,
    APPROX_QUANTILE_EXACT_MAX,
};
use stratadb_schema::{Event, Severity, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

const BASE: i64 = 1_795_170_600_000_000_000;
const MS: i64 = 1_000_000;
const KIB: usize = 1024;

fn tenant() -> TenantId {
    TenantId::new("model").unwrap()
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// True once in `n`.
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

// ---------------------------------------------------------------------------
// Data

/// Columns of a row, in the order of the model's rows.
const COLS: [&str; 10] = [
    "service",
    "severity",
    "severity_number",
    "event_time",
    "body",
    "event_id",
    "attributes['user']",
    "attributes['n']",
    "attributes['f']",
    "attributes['any']",
];
const SEVERITY_NUMBER: usize = 2;
const TIME: usize = 3;
const BODY: usize = 4;
const ID: usize = 5;
const USER: usize = 6;
const N: usize = 7;
const F: usize = 8;
const ANY: usize = 9;

fn event(r: &mut Rng, id: usize, keys: usize) -> Event {
    let mut ev = Event::new(tenant(), BASE + r.below(4000) as i64 * MS, 1);
    ev.event_id = Some(format!("e{id}"));
    ev.service = (!r.one_in(9)).then(|| format!("svc-{}", r.below(5)));
    ev.severity = r.pick(&[Severity::Info, Severity::Error, Severity::Warn]);
    ev.body = Some(Value::String(format!("request {}", r.below(500))));
    let a = &mut ev.attributes;
    if !r.one_in(11) {
        let user = Value::String(format!("user-{}", r.below(keys)));
        a.insert("user".into(), user);
    }
    match r.below(12) {
        0 => {}
        1 => drop(a.insert("n".into(), Value::Null)),
        _ => drop(a.insert("n".into(), Value::Int(r.below(40) as i64 - 20))),
    }
    // Sums of quarters are exact, in whatever order they are added.
    let f = Value::Float((r.below(4000) as f64 - 2000.0) / 4.0);
    a.insert("f".into(), f);
    let any = match r.below(8) {
        0 | 1 => Value::Int(r.below(6) as i64),
        2 => Value::Float(r.below(6) as f64),
        3 => Value::Float(r.below(6) as f64 + 0.5),
        4 => Value::String(format!("s{}", r.below(6))),
        5 => Value::Bool(r.one_in(2)),
        6 => Value::Null,
        _ => return ev,
    };
    a.insert("any".into(), any);
    ev
}

// ---------------------------------------------------------------------------
// The model's values

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        _ => None,
    }
}

/// `=`, `<` and so on: `None` is unknown.
fn compared(a: &Datum, b: &Datum) -> Option<Ordering> {
    let (a, b) = (a.as_ref()?, b.as_ref()?);
    if let (Some(x), Some(y)) = (number(a), number(b)) {
        return x.partial_cmp(&y);
    }
    match (a, b) {
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Timestamp(x), Value::Timestamp(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// The order of `ORDER BY`, ascending.
fn order(a: &Datum, b: &Datum) -> Ordering {
    let rank = |d: &Datum| match d {
        Some(Value::Bool(_)) => 0,
        Some(v) if number(v).is_some() => 1,
        Some(Value::Timestamp(_)) => 2,
        Some(Value::String(_)) => 3,
        Some(Value::Null) => 4,
        None => 5,
        other => panic!("not generated: {other:?}"),
    };
    let (x, y) = (rank(a), rank(b));
    x.cmp(&y).then(compared(a, b).unwrap_or(Ordering::Equal))
}

/// What `GROUP BY` tells apart: also `5` and `5.0`, null and missing.
fn identity(row: &[Datum]) -> String {
    format!("{row:?}")
}

/// The different values with their counts, most frequent first, then by value.
fn frequencies(of: &[Datum]) -> Vec<(Value, i64)> {
    let mut vals: Vec<&Datum> = of
        .iter()
        .filter(|d| !matches!(d, None | Some(Value::Null)))
        .collect();
    vals.sort_by(|a, b| order(a, b));
    let mut out: Vec<(Value, i64)> = Vec::new();
    for v in vals.into_iter().flatten() {
        let same = |w: &Value| order(&Some(w.clone()), &Some(v.clone())).is_eq();
        match out.last_mut() {
            Some((w, n)) if same(w) => *n += 1,
            _ => {
                // A number that is an integer is given as one.
                let whole = number(v).filter(|f| f.fract() == 0.0);
                out.push((whole.map_or(v.clone(), |f| Value::Int(f as i64)), 1));
            }
        }
    }
    out.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    out
}

// ---------------------------------------------------------------------------
// Queries

/// A value of one row.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Scalar {
    Col(usize),
    /// `time_bucket` of so many milliseconds.
    Bucket(i64),
}

impl Scalar {
    fn text(self) -> String {
        match self {
            Scalar::Col(c) => COLS[c].to_owned(),
            Scalar::Bucket(ms) => format!("time_bucket(INTERVAL '{ms} ms', event_time)"),
        }
    }

    fn of(self, row: &[Datum]) -> Datum {
        match (self, &row[TIME]) {
            (Scalar::Col(c), _) => row[c].clone(),
            (Scalar::Bucket(ms), Some(Value::Timestamp(t))) => {
                Some(Value::Timestamp(t.div_euclid(ms * MS) * ms * MS))
            }
            (_, other) => panic!("{other:?}"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Agg {
    Rows,
    Count(usize),
    Sum(usize),
    Avg(usize),
    Min(usize),
    Max(usize),
    Distinct(usize),
    ApproxDistinct(usize),
    /// Hundredths.
    Quantile(usize, u32),
    TopK(usize, usize),
}

impl Agg {
    fn text(self) -> String {
        use Agg::*;
        match self {
            Rows => "count(*)".into(),
            Count(c) => format!("count({})", COLS[c]),
            Sum(c) => format!("sum({})", COLS[c]),
            Avg(c) => format!("avg({})", COLS[c]),
            Min(c) => format!("min({})", COLS[c]),
            Max(c) => format!("max({})", COLS[c]),
            Distinct(c) => format!("count(DISTINCT {})", COLS[c]),
            ApproxDistinct(c) => format!("approx_count_distinct({})", COLS[c]),
            Quantile(c, q) => format!("approx_quantile({}, 0.{q:02})", COLS[c]),
            TopK(c, k) => format!("approx_top_k({}, {k})", COLS[c]),
        }
    }

    /// The value over `rows`, or `None` where it is an estimate.
    fn of(self, rows: &[&Vec<Datum>]) -> Option<Datum> {
        use Agg::*;
        let int = |n: usize| Some(Some(Value::Int(n as i64)));
        let vals = |c: usize| -> Vec<Datum> {
            rows.iter()
                .map(|r| r[c].clone())
                .filter(|d| !matches!(d, None | Some(Value::Null)))
                .collect()
        };
        let numbers =
            |c: usize| -> Vec<f64> { vals(c).iter().flatten().filter_map(number).collect() };
        let extreme = |c: usize, keep: Ordering| {
            let vals = vals(c).into_iter();
            let best = vals.reduce(|a, b| if order(&b, &a) == keep { b } else { a });
            Some(best.unwrap_or(Some(Value::Null)))
        };
        match self {
            Rows => int(rows.len()),
            Count(c) => int(vals(c).len()),
            Sum(c) | Avg(c) => {
                let v = numbers(c);
                let sum: f64 = v.iter().sum();
                Some(Some(match self {
                    _ if v.is_empty() => Value::Null,
                    Avg(_) => Value::Float(sum / v.len() as f64),
                    _ if c == F => Value::Float(sum),
                    _ => Value::Int(sum as i64),
                }))
            }
            Min(c) => extreme(c, Ordering::Less),
            Max(c) => extreme(c, Ordering::Greater),
            Distinct(c) => int(frequencies(&vals(c)).len()),
            ApproxDistinct(c) => {
                let n = frequencies(&vals(c)).len();
                int(n).filter(|_| n <= APPROX_DISTINCT_EXACT_MAX)
            }
            Quantile(c, q) => {
                let mut v = numbers(c);
                v.sort_by(f64::total_cmp);
                let at = v.len().checked_sub(1);
                let at = at.map(|last| (f64::from(q) / 100.0 * last as f64) as usize);
                let value = Some(at.map_or(Value::Null, |at| Value::Float(v[at])));
                Some(value).filter(|_| v.len() <= APPROX_QUANTILE_EXACT_MAX)
            }
            TopK(c, k) => {
                let all = frequencies(&vals(c));
                let exact = all.len() <= 1024;
                let entry = |(value, n): (Value, i64)| {
                    let fields = [
                        ("count", Value::Int(n)),
                        ("error", Value::Int(0)),
                        ("value", value),
                    ];
                    Value::Map(fields.map(|(k, v)| (k.to_owned(), v)).into_iter().collect())
                };
                let list = Value::List(all.into_iter().take(k).map(entry).collect());
                Some(Some(list)).filter(|_| exact)
            }
        }
    }

    /// Whether the value is exact for every group, and a single value.
    fn plain(self) -> bool {
        let few = |c| c != USER && c != ID && c != BODY && c != TIME && c != F;
        match self {
            Agg::Quantile(..) | Agg::TopK(..) => false,
            Agg::ApproxDistinct(c) => few(c),
            _ => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Expr {
    Row(Scalar),
    Agg(Agg),
}

impl Expr {
    fn text(self) -> String {
        match self {
            Expr::Row(s) => s.text(),
            Expr::Agg(a) => a.text(),
        }
    }
}

/// A condition on values `E`.
#[derive(Clone, Debug)]
enum Cond<E> {
    /// `=`, `!=`, `<`, `<=`, `>`, `>=`
    Cmp(E, usize, Value),
    Between(E, Value, Value, bool),
    In(E, Vec<Value>, bool),
    Null(E, bool),
    Missing(E, bool),
    And(Vec<Cond<E>>),
    Or(Vec<Cond<E>>),
    Not(Box<Cond<E>>),
}

const OPS: [&str; 6] = ["=", "!=", "<", "<=", ">", ">="];

fn literal(v: &Value) -> String {
    match v {
        Value::Int(i) => i.to_string(),
        Value::Float(f) => format!("{f:?}"),
        Value::Bool(b) => b.to_string().to_uppercase(),
        Value::String(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Timestamp(t) => {
            format!("TIMESTAMP '{}'", stratadb_common::time::format_rfc3339(*t))
        }
        other => panic!("{other:?}"),
    }
}

impl<E: Copy> Cond<E> {
    fn text(&self, name: &dyn Fn(E) -> String) -> String {
        let not = |n: &bool| if *n { "NOT " } else { "" };
        let joined = |v: &Vec<Cond<E>>, word: &str| {
            let parts: Vec<String> = v.iter().map(|c| c.text(name)).collect();
            format!("({})", parts.join(word))
        };
        match self {
            Cond::Cmp(e, op, v) => format!("{} {} {}", name(*e), OPS[*op], literal(v)),
            Cond::Between(e, a, b, n) => {
                let (a, b) = (literal(a), literal(b));
                format!("{} {}BETWEEN {a} AND {b}", name(*e), not(n))
            }
            Cond::In(e, v, n) => {
                let v: Vec<String> = v.iter().map(literal).collect();
                format!("{} {}IN ({})", name(*e), not(n), v.join(", "))
            }
            Cond::Null(e, n) => format!("{} IS {}NULL", name(*e), not(n)),
            Cond::Missing(e, n) => format!("{} IS {}MISSING", name(*e), not(n)),
            Cond::And(v) => joined(v, " AND "),
            Cond::Or(v) => joined(v, " OR "),
            Cond::Not(c) => format!("NOT ({})", c.text(name)),
        }
    }

    /// Kleene logic: `None` is unknown.
    fn holds(&self, of: &dyn Fn(E) -> Datum) -> Option<bool> {
        let cmp = |e: &E, op: usize, v: &Value| {
            let o = compared(&of(*e), &Some(v.clone()))?;
            Some(
                [
                    o.is_eq(),
                    o.is_ne(),
                    o.is_lt(),
                    o.is_le(),
                    o.is_gt(),
                    o.is_ge(),
                ][op],
            )
        };
        let any = |parts: &mut dyn Iterator<Item = Option<bool>>| {
            let parts: Vec<Option<bool>> = parts.collect();
            if parts.contains(&Some(true)) {
                Some(true)
            } else if parts.contains(&None) {
                None
            } else {
                Some(false)
            }
        };
        let flip = |t: Option<bool>, n: bool| t.map(|t| t != n);
        match self {
            Cond::Cmp(e, op, v) => cmp(e, *op, v),
            Cond::Between(e, a, b, n) => {
                let out = [cmp(e, 2, a), cmp(e, 4, b)];
                flip(any(&mut out.into_iter()), !*n)
            }
            Cond::In(e, v, n) => flip(any(&mut v.iter().map(|v| cmp(e, 0, v))), *n),
            Cond::Null(e, n) => Some(matches!(of(*e), Some(Value::Null)) != *n),
            Cond::Missing(e, n) => Some(of(*e).is_none() != *n),
            Cond::Or(v) => any(&mut v.iter().map(|c| c.holds(of))),
            Cond::And(v) => flip(any(&mut v.iter().map(|c| flip(c.holds(of), true))), true),
            Cond::Not(c) => flip(c.holds(of), true),
        }
    }

    fn random(r: &mut Rng, depth: usize, leaf: &mut dyn FnMut(&mut Rng) -> Cond<E>) -> Self {
        let parts = |r: &mut Rng, leaf: &mut dyn FnMut(&mut Rng) -> Cond<E>| {
            (0..2 + r.below(2))
                .map(|_| Cond::random(r, depth - 1, leaf))
                .collect()
        };
        match r.below(10) {
            0 | 1 if depth > 0 => Cond::And(parts(r, leaf)),
            2 | 3 if depth > 0 => Cond::Or(parts(r, leaf)),
            4 if depth > 0 => Cond::Not(Box::new(Cond::random(r, depth - 1, leaf))),
            _ => leaf(r),
        }
    }

    /// A condition on `e`, whose values are like `like`.
    fn on(r: &mut Rng, e: E, like: &mut dyn FnMut(&mut Rng) -> Value) -> Self {
        match r.below(10) {
            0..=3 => Cond::Cmp(e, r.below(6), like(r)),
            4..=6 => Cond::Between(e, like(r), like(r), r.one_in(3)),
            7 => Cond::In(
                e,
                (0..1 + r.below(3)).map(|_| like(r)).collect(),
                r.one_in(3),
            ),
            8 => Cond::Null(e, r.one_in(2)),
            _ => Cond::Missing(e, r.one_in(2)),
        }
    }
}

/// How a key names a select item.
#[derive(Clone, Copy, Debug)]
enum Written {
    Whole,
    Alias,
    Position,
}

#[derive(Debug)]
struct Query {
    distinct: bool,
    select: Vec<Expr>,
    filter: Option<Cond<Scalar>>,
    /// Group keys. Those that are select items can be named by them.
    group: Vec<(Scalar, Written)>,
    /// On select items by alias (`Err`), or keys and aggregates.
    having: Option<Cond<std::result::Result<Expr, usize>>>,
    /// Select items.
    order: Vec<(usize, Written, bool)>,
    limit: Option<usize>,
}

impl Query {
    fn aggregates(&self) -> bool {
        self.distinct
            || !self.group.is_empty()
            || self.select.iter().any(|e| matches!(e, Expr::Agg(_)))
    }

    fn random(r: &mut Rng, keys: usize) -> Query {
        let filter = r.one_in(2).then(|| {
            Cond::random(r, 2, &mut |r| {
                let s = match r.below(8) {
                    0 => Scalar::Bucket(500),
                    _ => Scalar::Col(r.below(COLS.len())),
                };
                Cond::on(r, s, &mut |r| like(r, s, keys))
            })
        });
        let scalar = |r: &mut Rng| match r.below(12) {
            0 => Scalar::Bucket(r.pick(&[10, 250, 1000])),
            1..=4 => Scalar::Col(USER),
            5 => Scalar::Col(ID),
            _ => Scalar::Col(r.below(COLS.len())),
        };
        let mut q = Query {
            distinct: false,
            select: Vec::new(),
            filter,
            group: Vec::new(),
            having: None,
            order: Vec::new(),
            limit: r.one_in(3).then(|| r.pick(&[1, 5, 60, 1500])),
        };
        let written = |r: &mut Rng| r.pick(&[Written::Whole, Written::Alias, Written::Position]);
        match r.below(6) {
            // Rows.
            0 => {
                q.select = (0..1 + r.below(4)).map(|_| Expr::Row(scalar(r))).collect();
            }
            1 => {
                q.distinct = true;
                q.select = (0..1 + r.below(3)).map(|_| Expr::Row(scalar(r))).collect();
            }
            kind => {
                let keys = if kind == 2 { 0 } else { 1 + r.below(3) };
                for _ in 0..keys {
                    let s = scalar(r);
                    // Not every key is selected.
                    if !r.one_in(5) {
                        q.select.push(Expr::Row(s));
                    }
                    q.group.push((s, Written::Whole));
                }
                let aggs = r.below(5) + usize::from(q.select.is_empty());
                q.select.extend((0..aggs).map(|_| Expr::Agg(aggregate(r))));
                for i in (1..q.select.len()).rev() {
                    q.select.swap(i, r.below(i + 1));
                }
                for (s, w) in &mut q.group {
                    if q.select.contains(&Expr::Row(*s)) {
                        *w = written(r);
                    }
                }
                if r.one_in(2) {
                    q.having = Some(having(r, &q));
                }
            }
        }
        for _ in 0..r.below(3) {
            let i = r.below(q.select.len());
            if !matches!(q.select[i], Expr::Agg(a) if !a.plain()) {
                q.order.push((i, written(r), r.one_in(2)));
            }
        }
        q
    }

    fn sql(&self) -> String {
        let written = |i: usize, w: Written| match w {
            Written::Whole => self.select[i].text(),
            Written::Alias => format!("x{i}"),
            Written::Position => (i + 1).to_string(),
        };
        let items: Vec<String> = self
            .select
            .iter()
            .enumerate()
            .map(|(i, e)| format!("{} AS x{i}", e.text()))
            .collect();
        let mut t = String::from("SELECT ");
        if self.distinct {
            t.push_str("DISTINCT ");
        }
        let _ = write!(t, "{} FROM logs", items.join(", "));
        if let Some(f) = &self.filter {
            let _ = write!(t, " WHERE {}", f.text(&|s| s.text()));
        }
        if !self.group.is_empty() {
            let keys: Vec<String> = self
                .group
                .iter()
                .map(|(s, w)| {
                    let item = self.select.iter().position(|e| *e == Expr::Row(*s));
                    item.map_or_else(|| s.text(), |i| written(i, *w))
                })
                .collect();
            let _ = write!(t, " GROUP BY {}", keys.join(", "));
        }
        if let Some(h) = &self.having {
            let name = |e| match e {
                Ok(e) => Expr::text(e),
                Err(i) => format!("x{i}"),
            };
            let _ = write!(t, " HAVING {}", h.text(&name));
        }
        if !self.order.is_empty() {
            let keys: Vec<String> = self
                .order
                .iter()
                .map(|(i, w, desc)| {
                    format!("{}{}", written(*i, *w), if *desc { " DESC" } else { "" })
                })
                .collect();
            let _ = write!(t, " ORDER BY {}", keys.join(", "));
        }
        if let Some(l) = self.limit {
            let _ = write!(t, " LIMIT {l}");
        }
        t
    }

    /// The result over `rows`, which are in the order of a scan, without the
    /// `LIMIT`; `None` for a value that is an estimate.
    fn answer(&self, rows: &[Vec<Datum>]) -> Vec<Vec<Option<Datum>>> {
        let kept = rows.iter().filter(|row| {
            let f = self.filter.as_ref();
            f.is_none_or(|f| f.holds(&|s| s.of(row)) == Some(true))
        });
        let mut out: Vec<Vec<Option<Datum>>> = Vec::new();
        if self.aggregates() {
            let selected = |e: &Expr| match e {
                Expr::Row(s) => Some(*s),
                Expr::Agg(_) => None,
            };
            let keys: Vec<Scalar> = if self.distinct {
                self.select.iter().filter_map(selected).collect()
            } else {
                self.group.iter().map(|(s, _)| *s).collect()
            };
            let mut groups: Vec<Vec<&Vec<Datum>>> = Vec::new();
            let mut index: HashMap<String, usize> = HashMap::new();
            if keys.is_empty() {
                // One group, also without rows.
                groups.push(Vec::new());
                index.insert(identity(&[]), 0);
            }
            for row in kept {
                let key: Vec<Datum> = keys.iter().map(|s| s.of(row)).collect();
                let g = *index.entry(identity(&key)).or_insert_with(|| {
                    groups.push(Vec::new());
                    groups.len() - 1
                });
                groups[g].push(row);
            }
            for g in &groups {
                let value = |e: Expr| match e {
                    Expr::Row(s) => Some(s.of(g[0])),
                    Expr::Agg(a) => a.of(g),
                };
                let exact = |e: std::result::Result<Expr, usize>| {
                    value(e.unwrap_or_else(|i| self.select[i])).expect("an exact value")
                };
                let h = self.having.as_ref();
                if h.is_none_or(|h| h.holds(&exact) == Some(true)) {
                    out.push(self.select.iter().map(|e| value(*e)).collect());
                }
            }
        } else {
            out.extend(kept.map(|row| {
                let value = |e: &Expr| match e {
                    Expr::Row(s) => Some(s.of(row)),
                    Expr::Agg(_) => None,
                };
                self.select.iter().map(value).collect()
            }));
        }
        out.sort_by(|a, b| {
            let keys = self.order.iter();
            keys.map(|(i, _, desc)| {
                let o = order(a[*i].as_ref().unwrap(), b[*i].as_ref().unwrap());
                if *desc {
                    o.reverse()
                } else {
                    o
                }
            })
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal)
        });
        out
    }
}

/// A literal that `s` can be compared with, near its values.
fn like(r: &mut Rng, s: Scalar, keys: usize) -> Value {
    let time = |r: &mut Rng| Value::Timestamp(BASE + r.below(4000) as i64 * MS);
    match s {
        Scalar::Bucket(_) => time(r),
        Scalar::Col(c) => match COLS[c] {
            "service" => Value::String(format!("svc-{}", r.below(6))),
            "severity" => Value::String(r.pick(&["INFO", "WARN", "ERROR", "FATAL"]).into()),
            "severity_number" => Value::Int(r.pick(&[9, 13, 17, 5])),
            "event_time" => time(r),
            "body" => Value::String(format!("request {}", r.below(500))),
            "event_id" => Value::String(format!("e{}", r.below(3000))),
            "attributes['user']" => Value::String(format!("user-{}", r.below(keys))),
            "attributes['n']" => Value::Int(r.below(40) as i64 - 20),
            "attributes['f']" => Value::Float((r.below(4000) as f64 - 2000.0) / 4.0),
            _ => match r.below(5) {
                0 => Value::Int(r.below(6) as i64),
                1 => Value::Float(r.below(6) as f64),
                2 => Value::Bool(r.one_in(2)),
                3 => time(r),
                _ => Value::String(format!("s{}", r.below(6))),
            },
        },
    }
}

fn aggregate(r: &mut Rng) -> Agg {
    let any = |r: &mut Rng| r.below(COLS.len());
    let number = |r: &mut Rng| r.pick(&[N, F, SEVERITY_NUMBER]);
    // Of one type.
    let ordered = |r: &mut Rng| r.below(ANY);
    match r.below(13) {
        0 | 1 => Agg::Rows,
        2 => Agg::Count(any(r)),
        3 => Agg::Sum(number(r)),
        4 => Agg::Avg(number(r)),
        5 => Agg::Min(ordered(r)),
        6 => Agg::Max(ordered(r)),
        7 | 8 => Agg::Distinct(any(r)),
        9 => Agg::ApproxDistinct(any(r)),
        10 => Agg::Quantile(number(r), r.pick(&[0, 25, 50, 99])),
        _ => Agg::TopK(any(r), r.pick(&[1, 3, 300])),
    }
}

fn having(r: &mut Rng, q: &Query) -> Cond<std::result::Result<Expr, usize>> {
    Cond::random(r, 2, &mut |r| {
        let e = match r.below(3) {
            0 => Err(r.below(q.select.len())),
            1 if !q.group.is_empty() => Ok(Expr::Row(q.group[r.below(q.group.len())].0)),
            // Often one that is not selected.
            _ => Ok(Expr::Agg(aggregate(r))),
        };
        let value = e.unwrap_or_else(|i| q.select[i]);
        let c = match value {
            Expr::Agg(a) if !a.plain() => {
                return Cond::Cmp(Ok(Expr::Agg(Agg::Rows)), 5, Value::Int(2))
            }
            Expr::Agg(Agg::Min(c) | Agg::Max(c)) => Some(Scalar::Col(c)),
            Expr::Row(s) => Some(s),
            Expr::Agg(Agg::Avg(_) | Agg::Sum(_)) => Some(Scalar::Col(F)),
            Expr::Agg(_) => None,
        };
        Cond::on(r, e, &mut |r| match c {
            Some(s) => like(r, s, 50),
            None => Value::Int(r.pick(&[0, 1, 2, 3, 10, 200])),
        })
    })
}

// ---------------------------------------------------------------------------
// Running

/// The whole result: what a stream took, then the rest.
fn run(e: &Engine, sql: &str, o: &QueryOptions) -> Result<(Vec<Vec<Datum>>, QueryStats)> {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&sent);
    let o = QueryOptions {
        stream: Some(StreamSink::new(move |block| {
            sink.lock().unwrap().extend(block);
            Ok(())
        })),
        ..o.clone()
    };
    let out = execute(&e.snapshot(&tenant()), sql, &o)?;
    let mut rows = std::mem::take(&mut *sent.lock().unwrap());
    rows.extend(out.rows);
    Ok((rows, out.stats))
}

fn pages(e: &Engine, sql: &str, o: &QueryOptions, page_size: usize) -> Vec<Vec<Datum>> {
    let snap = e.snapshot(&tenant());
    let (mut rows, mut cursor) = (Vec::new(), None);
    loop {
        let req = PageRequest { page_size, cursor };
        let p = execute_page(&snap, sql, o, &req).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(p.output.rows.len() <= page_size);
        rows.extend(p.output.rows);
        cursor = p.next_cursor;
        if cursor.is_none() {
            return rows;
        }
    }
}

fn workers(parallelism: usize) -> QueryOptions {
    QueryOptions {
        parallelism,
        target_ms_per_worker: 0.0, // as many as asked for
        ..QueryOptions::default()
    }
}

/// Every value read, compared and folded row by row.
fn row_by_row() -> QueryOptions {
    QueryOptions {
        enable_vectorized: false,
        enable_dense_groups: false,
        enable_normalized_sort: false,
        enable_topk_bound: false,
        enable_ordered_scan: false,
        enable_metadata_aggregates: false,
        enable_arg_refs: false,
        enable_group_presize: false,
        enable_late_materialization: false,
        enable_text_columns: false,
        enable_pruning: false,
        ..workers(1)
    }
}

#[derive(Default, Debug)]
struct Tally {
    compared: usize,
    spilled: usize,
    refused: usize,
    rows: usize,
}

struct Case<'c> {
    e: &'c Engine,
    sql: String,
    /// The answer without the `LIMIT`, and with it.
    all: Vec<Vec<Option<Datum>>>,
    want: Vec<Vec<Option<Datum>>>,
    /// The rows of the first run, estimates included, and their count.
    first: Vec<Vec<Datum>>,
    held: u64,
}

impl Case<'_> {
    /// `got` is the model's answer; its estimates are those of the first run.
    fn check(&self, got: &[Vec<Datum>], how: &str) {
        let Case {
            sql, want, first, ..
        } = self;
        assert_eq!(got.len(), want.len(), "rows; {how}: {sql}");
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            for (j, (g, w)) in g.iter().zip(w).enumerate() {
                let w = w.as_ref().unwrap_or(&first[i][j]);
                let same = format!("{g:?}") == format!("{w:?}");
                assert!(same, "row {i}, x{j}: {g:?}, not {w:?}; {how}: {sql}");
            }
        }
    }

    /// `got` is an answer too when rows with equal sort keys can stand, and
    /// be cut off, in another order than that of a scan: pages order them by
    /// where they are stored.
    fn check_pages(&self, q: &Query, got: &[Vec<Datum>], how: &str) {
        let Case { sql, all, .. } = self;
        assert_eq!(got.len(), self.want.len(), "rows; {how}: {sql}");
        let mut left: HashMap<String, usize> = HashMap::new();
        for row in all {
            let row: Vec<&Datum> = row.iter().map(|v| v.as_ref().unwrap()).collect();
            *left.entry(format!("{row:?}")).or_default() += 1;
        }
        for (i, (g, w)) in got.iter().zip(&self.want).enumerate() {
            for (j, _, _) in &q.order {
                let (g, w) = (&g[*j], w[*j].as_ref().unwrap());
                let same = order(g, w).is_eq();
                assert!(same, "row {i}, x{j}: {g:?}, not {w:?}; {how}: {sql}");
            }
            let n = left.get_mut(&format!("{g:?}")).filter(|n| **n > 0);
            *n.unwrap_or_else(|| panic!("row {i}: {g:?} once too often; {how}: {sql}")) -= 1;
        }
    }

    /// Runs with `o`. `may_refuse`: the memory may be too little.
    fn run(&self, o: &QueryOptions, may_refuse: bool, how: &str, t: &mut Tally) {
        match run(self.e, &self.sql, o) {
            Ok((rows, stats)) => {
                self.check(&rows, how);
                assert_eq!(stats.distinct_values_held, self.held, "{how}: {}", self.sql);
                t.compared += 1;
                t.spilled += usize::from(stats.spill_bytes > 0);
                assert!(o.spill.is_some() || stats.spill_bytes == 0);
            }
            Err(e) => {
                let limit = e.kind() == ErrorKind::ResourceExhausted && !e.is_retryable();
                assert!(may_refuse && limit, "{how}: {}: {e}", self.sql);
                t.refused += 1;
            }
        }
    }
}

fn setting(name: &str, default: u64) -> u64 {
    let v = std::env::var(name).ok();
    v.map_or(default, |v| v.parse().expect("a number"))
}

#[test]
fn every_query_gives_the_rows_of_the_model() {
    let mut t = Tally::default();
    let mut keys_seen: HashMap<PlanKey, String> = HashMap::new();
    let first = setting("STRATADB_MODEL_SEED", 1);
    for seed in first..first + setting("STRATADB_MODEL_CASES", 24) {
        let mut r = Rng(seed);
        let dir = tempfile::tempdir().unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.wal.durability = Durability::Async;
        let e = Engine::open(o).unwrap();
        // Up to 5 segments, then the memtable; either can be all of it.
        let keys = r.pick(&[1usize, 7, 300, 5000]);
        let (segments, per_part) = (r.below(6), 1 + r.below(900));
        let mut n = 0;
        for part in 0..=segments {
            if part == segments && segments > 0 && r.one_in(4) {
                break;
            }
            let rows = (0..per_part).map(|i| event(&mut r, n + i, keys)).collect();
            n += per_part;
            e.write_batch(&tenant(), rows).unwrap();
            if part < segments {
                e.flush().unwrap();
            }
        }
        let all = format!("SELECT {} FROM logs", COLS.join(", "));
        let rows = run(&e, &all, &row_by_row()).unwrap().0;
        assert_eq!(rows.len(), n);
        t.rows += n;

        for _ in 0..6 {
            let q = Query::random(&mut r, keys);
            let sql = format!("{} -- {seed}\n", q.sql());
            let what = |how: &str| format!("seed {seed}, {how}");
            let (rows1, stats) =
                run(&e, &sql, &workers(1)).unwrap_or_else(|e| panic!("{sql}: {e}"));
            let all = q.answer(&rows);
            let c = Case {
                e: &e,
                want: all[..all.len().min(q.limit.unwrap_or(usize::MAX))].to_vec(),
                all,
                first: rows1,
                held: stats.distinct_values_held,
                sql,
            };
            c.check(&c.first, &what("one worker"));
            // Queries that differ never share a plan (the text after `--` is
            // a comment).
            let text = q.sql();
            if let Some(key) = identify(&c.sql).1 {
                let same = keys_seen.entry(key).or_insert_with(|| text.clone());
                assert_eq!(same.to_lowercase(), text.to_lowercase(), "one key");
            }

            c.run(&workers(4), false, &what("four workers"), &mut t);
            c.run(&row_by_row(), false, &what("row by row"), &mut t);
            let cached = QueryOptions {
                partial_cache: Some(Arc::new(PartialCache::new(64 << 20, None))),
                ..workers(4)
            };
            c.run(&cached, false, &what("partial results stored"), &mut t);
            c.run(&cached, false, &what("partial results used"), &mut t);
            if !q.aggregates() {
                let size = r.pick(&[7, 100, 1000]).max(c.want.len() / 20);
                for n in [1, 4] {
                    let got = pages(&e, &c.sql, &workers(n), size);
                    c.check_pages(&q, &got, &what("in pages"));
                }
            }

            let limit = r.pick(&[160, 250, 400, 700, 1500]) * KIB;
            // One group, one value list or one batch can be too large.
            let held = c.sql.contains("DISTINCT ") || c.sql.contains("top_k");
            let tight = limit < 500 * KIB || held || (q.group.is_empty() && !q.distinct);
            let area = e.spill_area();
            for n in [1, 4] {
                let little = QueryOptions {
                    max_memory_bytes: limit,
                    ..workers(n)
                };
                let how = what(&format!("{n} worker(s), {limit} B"));
                c.run(&little, true, &how, &mut t);
                let store: Arc<dyn SpillStore> = area.query(1 << 40, 1 << 41);
                let spilling = QueryOptions {
                    spill: Some(store),
                    ..little
                };
                let sorted = q.aggregates() || !q.order.is_empty();
                c.run(&spilling, tight || !sorted, &format!("{how}, disk"), &mut t);
                let both = QueryOptions {
                    partial_cache: cached.partial_cache.clone(),
                    ..spilling
                };
                c.run(
                    &both,
                    tight || !sorted,
                    &format!("{how}, disk, cache"),
                    &mut t,
                );
            }
            let s = area.stats();
            assert_eq!((s.bytes_in_use, s.files_open), (0, 0), "{}", c.sql);
        }
    }
    println!("{t:?}");
    if setting("STRATADB_MODEL_CASES", 24) == 24 {
        assert!(t.spilled * 20 > t.compared, "too few spilled: {t:?}");
        assert!(t.refused < t.compared / 2, "too many refused: {t:?}");
    }
    assert_eq!(approx_top_k_capacity_of_300(), 1200);
}

/// The model calls a list exact up to 1024 different values; counters for a
/// large `k` hold more.
fn approx_top_k_capacity_of_300() -> usize {
    stratadb_query::ast::TopKSize::new(300).map_or(0, approx_top_k_capacity)
}
