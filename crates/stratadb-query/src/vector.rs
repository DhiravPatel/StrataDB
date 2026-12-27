//! Vectorized `WHERE` evaluation (spec §13.5): selection vectors and typed
//! column kernels.
//!
//! A filter is compiled once per query into a tree of [`Node`]s. Leaves of the
//! form `column OP literal` (and `IN`, `IS [NOT] NULL`, `IS [NOT] MISSING`,
//! `[NOT] [I]LIKE`, bare boolean columns) read the batch's typed columns by
//! reference — no per-row `Value` construction for strings, no literal clones,
//! `LIKE` patterns compiled once, severity predicates answered from a 256-entry
//! table. `AND`/`OR` evaluate their right side only on rows the left side left
//! undecided. Every other shape falls back to the scalar evaluator per row.
//!
//! Semantics are *identical* to the scalar `exec::eval_truth` by construction
//! (same `compare` rules, same three-valued logic); the unit property test
//! below checks row-for-row equality over random expressions and batches, and
//! `QueryOptions::enable_vectorized = false` disables this path.

use std::cmp::Ordering;

use stratadb_common::{Error, Result};
use stratadb_schema::column::{ColumnData, ColumnId, Scope};
use stratadb_schema::text::TextColumn;
use stratadb_schema::{Severity, Value};

use crate::ast::{CmpOp, ColumnRef, Expr};
use crate::eval::{self, LikePattern, Truth};
use crate::exec::{eval_truth, Batch};
use crate::kernels::{self, IntRange};

/// Rows evaluated per call; matches the executor's budget-check interval.
pub(crate) const CHUNK: usize = 1024;

/// A borrowed row value: missing, a string column cell, or any value.
#[derive(Clone, Copy)]
enum VRef<'a> {
    Missing,
    Str(&'a str),
    V(&'a Value),
}

/// Predicate applied to one column value.
#[derive(Debug, Clone)]
enum Pred {
    /// `column OP literal`; `flip` = the literal was on the left.
    Cmp {
        op: CmpOp,
        lit: Value,
        flip: bool,
    },
    In {
        list: Vec<Value>,
        negated: bool,
    },
    IsNull(bool),
    IsMissing(bool),
    Like(Box<LikePattern>, bool),
    /// Bare column used as a condition (`truth_of`).
    Truthy,
}

fn cmp_ref(v: VRef<'_>, lit: &Value) -> Option<Ordering> {
    match v {
        VRef::Missing => None,
        // compare(String, x) is defined only for x = String.
        VRef::Str(s) => match lit {
            Value::String(y) => Some(s.cmp(y.as_str())),
            _ => None,
        },
        VRef::V(x) => eval::compare_ref(Some(x), Some(lit)),
    }
}

fn apply(op: CmpOp, o: Ordering) -> bool {
    match op {
        CmpOp::Eq => o.is_eq(),
        CmpOp::Ne => o.is_ne(),
        CmpOp::Lt => o.is_lt(),
        CmpOp::Le => o.is_le(),
        CmpOp::Gt => o.is_gt(),
        CmpOp::Ge => o.is_ge(),
    }
}

impl Pred {
    fn eval(&self, v: VRef<'_>, buf: &mut Vec<char>) -> Truth {
        match self {
            Pred::Cmp { op, lit, flip } => cmp_ref(v, lit).map(|o| {
                // compare(lit, col) == compare(col, lit).reverse() (symmetric rules).
                apply(*op, if *flip { o.reverse() } else { o })
            }),
            Pred::In { list, negated } => {
                let mut unknown = false;
                let mut found = false;
                for lit in list {
                    match cmp_ref(v, lit) {
                        Some(o) if o.is_eq() => {
                            found = true;
                            break;
                        }
                        Some(_) => {}
                        None => unknown = true,
                    }
                }
                let t = if found {
                    Some(true)
                } else if unknown {
                    None
                } else {
                    Some(false)
                };
                if *negated {
                    eval::not(t)
                } else {
                    t
                }
            }
            Pred::IsNull(negated) => Some(matches!(v, VRef::V(Value::Null)) != *negated),
            Pred::IsMissing(negated) => Some(matches!(v, VRef::Missing) != *negated),
            Pred::Like(p, negated) => match v {
                VRef::Str(s) => Some(p.matches(s, buf) != *negated),
                VRef::V(Value::String(s)) => Some(p.matches(s, buf) != *negated),
                _ => None,
            },
            Pred::Truthy => match v {
                VRef::V(Value::Bool(b)) => Some(*b),
                _ => None,
            },
        }
    }
}

/// Where a leaf reads its value from.
#[derive(Debug, Clone)]
enum Access {
    /// Int column exposed as a timestamp (`true`) or an int (`false`).
    Ints(ColumnId, bool),
    Strs(ColumnId),
    Body,
    Attr(Scope, String),
    Tenant,
}

#[derive(Debug, Clone)]
enum Node {
    Leaf(Access, Pred),
    /// Severity predicate precomputed for every stored code.
    SevTable(Box<[Truth; 256]>),
    /// `a AND b AND ...` (flattened), evaluated in an adaptive order.
    And(Conjunction),
    /// `a OR b OR ...`, evaluated in the written order.
    Or(Vec<Node>),
    Not(Box<Node>),
    /// Scalar fallback.
    Row(Expr),
}

enum Source {
    Ints(ColumnId, bool),
    Sev(bool),
    Other(Access),
}

fn source(e: &Expr) -> Option<Source> {
    let Expr::Column(c) = e else { return None };
    Some(match c {
        ColumnRef::EventTime => Source::Ints(ColumnId::EventTime, true),
        ColumnRef::IngestTime => Source::Ints(ColumnId::IngestTime, true),
        ColumnRef::SchemaVersion => Source::Ints(ColumnId::SchemaVersion, false),
        ColumnRef::Severity => Source::Sev(false),
        ColumnRef::SeverityNumber => Source::Sev(true),
        ColumnRef::Service => Source::Other(Access::Strs(ColumnId::Service)),
        ColumnRef::SeverityText => Source::Other(Access::Strs(ColumnId::SeverityText)),
        ColumnRef::TraceId => Source::Other(Access::Strs(ColumnId::TraceId)),
        ColumnRef::SpanId => Source::Other(Access::Strs(ColumnId::SpanId)),
        ColumnRef::EventId => Source::Other(Access::Strs(ColumnId::EventId)),
        ColumnRef::Body => Source::Other(Access::Body),
        ColumnRef::TenantId => Source::Other(Access::Tenant),
        ColumnRef::Attr(k) | ColumnRef::Field(k, _) => {
            Source::Other(Access::Attr(Scope::Attributes, k.clone()))
        }
        ColumnRef::Resource(k) => Source::Other(Access::Attr(Scope::Resource, k.clone())),
        // Whole maps would need a cloned `Value::Map` per row: scalar path.
        ColumnRef::Attributes | ColumnRef::ResourceAttributes => return None,
    })
}

fn leaf(src: Source, pred: Pred) -> Node {
    match src {
        Source::Ints(id, ts) => Node::Leaf(Access::Ints(id, ts), pred),
        Source::Other(a) => Node::Leaf(a, pred),
        Source::Sev(number) => {
            let mut buf = Vec::new();
            let mut table = Box::new([None; 256]);
            for (code, slot) in table.iter_mut().enumerate() {
                let code = code as u8;
                *slot = if number {
                    pred.eval(VRef::V(&Value::Int(i64::from(code))), &mut buf)
                } else {
                    let s = Severity::from_u8(code).unwrap_or_default();
                    pred.eval(VRef::Str(s.as_str()), &mut buf)
                };
            }
            Node::SevTable(table)
        }
    }
}

/// One conjunct of an [`Conjunction`] with what has been observed of it.
#[derive(Debug, Clone)]
struct Conj {
    node: Node,
    /// Estimated CPU per row evaluated (static until measured, then an
    /// exponential average of measurements).
    ns_per_row: f64,
    evaluated: u64,
    /// Rows it did not reject (true or unknown).
    kept: u64,
    /// Estimated kept fraction before any measurement (ADR-0049).
    prior: Option<f64>,
}

/// A flattened `AND` (spec STRATA-SYS-08-019): conjuncts run in order of
/// increasing `cost / (1 - selectivity)` (selectivity = fraction of rows
/// kept), each on the rows the earlier ones did not reject. The order is
/// recomputed from observed costs and selectivities every
/// [`REORDER_EVERY`] evaluations. Three-valued `AND` is commutative, so the
/// order never changes a result.
#[derive(Debug, Clone)]
struct Conjunction {
    conj: Vec<Conj>,
    order: Vec<usize>,
    evals: u32,
    reorders: u64,
    /// `false`: keep the written order (tests and measurements only).
    adaptive: bool,
}

/// Batches between re-rankings of a conjunction.
const REORDER_EVERY: u32 = 8;

/// Static cost guess (ns/row) before a conjunct has been measured.
fn static_cost(n: &Node) -> f64 {
    match n {
        Node::SevTable(_) => 0.5,
        Node::Leaf(Access::Tenant, _) => 0.2,
        Node::Leaf(Access::Ints(..), _) => 1.0,
        Node::Leaf(Access::Strs(_), Pred::Like(..)) => 8.0,
        Node::Leaf(Access::Strs(_), _) => 2.0,
        Node::Leaf(Access::Attr(..), _) => 6.0,
        Node::Leaf(Access::Body, Pred::Like(..)) => 30.0,
        Node::Leaf(Access::Body, _) => 10.0,
        Node::And(c) => c.conj.iter().map(|x| static_cost(&x.node)).sum(),
        Node::Or(v) => v.iter().map(static_cost).sum(),
        Node::Not(x) => static_cost(x),
        Node::Row(_) => 60.0,
    }
}

impl Conjunction {
    fn new(nodes: Vec<Node>) -> Self {
        let conj: Vec<Conj> = nodes
            .into_iter()
            .map(|node| Conj {
                ns_per_row: static_cost(&node),
                node,
                evaluated: 0,
                kept: 0,
                prior: None,
            })
            .collect();
        let mut c = Self {
            order: (0..conj.len()).collect(),
            conj,
            evals: 0,
            reorders: 0,
            adaptive: true,
        };
        c.rank();
        c
    }

    /// `cost / (1 - kept fraction)`: cheap conjuncts that reject many rows
    /// first. Unmeasured conjuncts assume half their rows are kept.
    fn rank(&mut self) {
        let key = |c: &Conj| {
            let kept = if c.evaluated == 0 {
                c.prior.unwrap_or(0.5)
            } else {
                c.kept as f64 / c.evaluated as f64
            };
            c.ns_per_row / (1.0 - kept).max(1e-3)
        };
        let before = self.order.clone();
        let conj = &self.conj;
        // Stable: ties keep the written order.
        self.order
            .sort_by(|&a, &b| key(&conj[a]).total_cmp(&key(&conj[b])).then(a.cmp(&b)));
        if self.order != before {
            self.reorders += 1;
        }
    }
}

fn flatten_and<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match e {
        Expr::And(v) => v.iter().for_each(|x| flatten_and(x, out)),
        other => out.push(other),
    }
}

/// Compile a filter expression.
fn compile(e: &Expr) -> Node {
    let fallback = || Node::Row(e.clone());
    match e {
        Expr::And(..) => {
            let mut parts = Vec::new();
            flatten_and(e, &mut parts);
            Node::And(Conjunction::new(parts.into_iter().map(compile).collect()))
        }
        Expr::Or(v) => Node::Or(v.iter().map(compile).collect()),
        Expr::Not(x) => Node::Not(Box::new(compile(x))),
        Expr::Cmp(l, op, r) => match (source(l), &**l, source(r), &**r) {
            (Some(s), _, None, Expr::Literal(v)) => leaf(
                s,
                Pred::Cmp {
                    op: *op,
                    lit: v.clone(),
                    flip: false,
                },
            ),
            (None, Expr::Literal(v), Some(s), _) => leaf(
                s,
                Pred::Cmp {
                    op: *op,
                    lit: v.clone(),
                    flip: true,
                },
            ),
            _ => fallback(),
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => match source(expr) {
            Some(s) => leaf(
                s,
                Pred::In {
                    list: list.clone(),
                    negated: *negated,
                },
            ),
            None => fallback(),
        },
        Expr::IsNull { expr, negated } => match source(expr) {
            Some(s) => leaf(s, Pred::IsNull(*negated)),
            None => fallback(),
        },
        Expr::IsMissing { expr, negated } => match source(expr) {
            Some(s) => leaf(s, Pred::IsMissing(*negated)),
            None => fallback(),
        },
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => match source(expr) {
            Some(s) => leaf(
                s,
                Pred::Like(
                    Box::new(LikePattern::new(pattern, *case_insensitive)),
                    *negated,
                ),
            ),
            None => fallback(),
        },
        Expr::Column(_) => match source(e) {
            Some(s) => leaf(s, Pred::Truthy),
            None => fallback(),
        },
        _ => fallback(),
    }
}

fn not_loaded(id: ColumnId) -> Error {
    Error::internal(format!("column {id:?} not loaded or of unexpected type"))
}

impl Node {
    /// Evaluate for the absolute row indices `rows`, writing `out[row - base]`.
    fn eval(
        &mut self,
        b: &Batch<'_>,
        rows: &[usize],
        base: usize,
        out: &mut [Truth],
        buf: &mut Vec<char>,
    ) -> Result<()> {
        match self {
            Node::Leaf(access, pred) => leaf_eval(access, pred, b, rows, base, out, buf)?,
            Node::SevTable(t) => {
                let Ok(ColumnData::U8s(v)) = b.col(ColumnId::Severity) else {
                    return Err(not_loaded(ColumnId::Severity));
                };
                kernels::map_rows(v, rows, base, out, |c| t[usize::from(c)]);
            }
            Node::And(c) => {
                // The rows not rejected so far, and a conjunct's truth of
                // them. The first conjunct decides `out` itself.
                let mut rest: Vec<usize> = Vec::new();
                let mut tmp: Vec<Truth> = Vec::new();
                if c.order.is_empty() {
                    rows.iter().for_each(|i| out[*i - base] = Some(true));
                }
                for k in 0..c.order.len() {
                    let left = if k == 0 { rows.len() } else { rest.len() };
                    if left == 0 {
                        break;
                    }
                    let cj = &mut c.conj[c.order[k]];
                    let t = std::time::Instant::now();
                    if k == 0 {
                        cj.node.eval(b, rows, base, out, buf)?;
                    } else {
                        tmp.resize(out.len(), None);
                        cj.node.eval(b, &rest, base, &mut tmp, buf)?;
                    }
                    let ns = t.elapsed().as_nanos() as f64 / left as f64;
                    cj.ns_per_row = if cj.evaluated == 0 {
                        ns
                    } else {
                        0.75 * cj.ns_per_row + 0.25 * ns
                    };
                    cj.evaluated += left as u64;
                    // Rows rejected here are decided (false); the rest go on.
                    if k == 0 {
                        kernels::not_rejected(rows, base, out, &mut rest);
                    } else {
                        rest.retain(|&i| {
                            let t = eval::and(out[i - base], tmp[i - base]);
                            out[i - base] = t;
                            t != Some(false)
                        });
                    }
                    cj.kept += rest.len() as u64;
                }
                c.evals += 1;
                if c.adaptive && c.evals.is_multiple_of(REORDER_EVERY) {
                    c.rank();
                }
            }
            Node::Or(v) => {
                let Some((first, others)) = v.split_first_mut() else {
                    return Err(Error::internal("OR without operands"));
                };
                first.eval(b, rows, base, out, buf)?;
                let mut rest: Vec<usize> = rows.to_vec();
                let mut tmp = vec![None; out.len()];
                for x in others {
                    // An operand matters only where the ones before it did
                    // not decide.
                    rest.retain(|&i| out[i - base] != Some(true));
                    if rest.is_empty() {
                        break;
                    }
                    x.eval(b, &rest, base, &mut tmp, buf)?;
                    for &i in &rest {
                        out[i - base] = eval::or(out[i - base], tmp[i - base]);
                    }
                }
            }
            Node::Not(x) => {
                x.eval(b, rows, base, out, buf)?;
                for &i in rows {
                    out[i - base] = eval::not(out[i - base]);
                }
            }
            Node::Row(e) => {
                for &i in rows {
                    out[i - base] = eval_truth(e, b, i)?;
                }
            }
        }
        Ok(())
    }
}

fn leaf_eval(
    access: &Access,
    pred: &Pred,
    b: &Batch<'_>,
    rows: &[usize],
    base: usize,
    out: &mut [Truth],
    buf: &mut Vec<char>,
) -> Result<()> {
    match access {
        Access::Ints(id, ts) => {
            let Ok(ColumnData::Ints(v)) = b.col(*id) else {
                return Err(not_loaded(*id));
            };
            if let Pred::Cmp { op, lit, flip } = pred {
                if let Some(range) = IntRange::of(*op, lit, *flip, *ts) {
                    kernels::map_rows(v, rows, base, out, |x| Some(range.test(x)));
                    return Ok(());
                }
            }
            for &i in rows {
                let val = if *ts {
                    Value::Timestamp(v[i])
                } else {
                    Value::Int(v[i])
                };
                out[i - base] = pred.eval(VRef::V(&val), buf);
            }
        }
        Access::Strs(id) => {
            if let Some(t) = b.text.cols.get(*id) {
                text_eval(pred, t, rows, base, out, buf);
                return Ok(());
            }
            let Ok(ColumnData::Strs(v)) = b.col(*id) else {
                return Err(not_loaded(*id));
            };
            match v.dict() {
                // Dictionary-encoded and not larger than the rows asked
                // for: evaluate the predicate once per distinct value (and
                // once for missing), then look it up per row by code.
                Some((dict, codes)) if dict.len() <= rows.len() => {
                    let mut table = Vec::with_capacity(dict.len() + 1);
                    table.push(pred.eval(VRef::Missing, buf));
                    for s in dict {
                        table.push(pred.eval(VRef::Str(s), buf));
                    }
                    kernels::map_rows(codes, rows, base, out, |c| table[c as usize]);
                }
                // No missing rows (null_count 0, no bitmap): no presence
                // checks (spec STRATA-SYS-08-011), chosen once per batch.
                _ if v.null_count() == 0 => {
                    for &i in rows {
                        out[i - base] = pred.eval(VRef::Str(v.get_present(i)), buf);
                    }
                }
                _ => {
                    for &i in rows {
                        let r = v.get(i).map_or(VRef::Missing, VRef::Str);
                        out[i - base] = pred.eval(r, buf);
                    }
                }
            }
        }
        Access::Body => {
            if let Some(t) = b.text.cols.get(ColumnId::Body) {
                text_eval(pred, t, rows, base, out, buf);
                return Ok(());
            }
            let Ok(ColumnData::Values(v)) = b.col(ColumnId::Body) else {
                return Err(not_loaded(ColumnId::Body));
            };
            for &i in rows {
                let r = v[i].as_ref().map_or(VRef::Missing, VRef::V);
                out[i - base] = pred.eval(r, buf);
            }
        }
        Access::Tenant => {
            let t = pred.eval(VRef::Str(b.tenant.as_str()), buf);
            for &i in rows {
                out[i - base] = t;
            }
        }
        Access::Attr(scope, key) => {
            if let Some(t) = b.text.keys.get(*scope, key) {
                text_eval(pred, t, rows, base, out, buf);
            } else if let Some(col) = b.shredded.get(*scope, key) {
                for &i in rows {
                    let r = col[i].as_ref().map_or(VRef::Missing, VRef::V);
                    out[i - base] = pred.eval(r, buf);
                }
            } else {
                let id = match scope {
                    Scope::Attributes => ColumnId::Attributes,
                    Scope::Resource => ColumnId::ResourceAttributes,
                };
                let Ok(ColumnData::Maps(v)) = b.col(id) else {
                    return Err(not_loaded(id));
                };
                for &i in rows {
                    let r = kernels::attribute(&v[i], key).map_or(VRef::Missing, VRef::V);
                    out[i - base] = pred.eval(r, buf);
                }
            }
        }
    }
    Ok(())
}

/// `pred` over text read in place.
fn text_eval(
    pred: &Pred,
    t: &TextColumn,
    rows: &[usize],
    base: usize,
    out: &mut [Truth],
    buf: &mut Vec<char>,
) {
    match pred {
        Pred::Cmp {
            op: op @ (CmpOp::Eq | CmpOp::Ne),
            lit: Value::String(lit),
            ..
        } => {
            let text = t.text().as_bytes();
            let eq = matches!(op, CmpOp::Eq);
            for &i in rows {
                out[i - base] = t.span(i).map(|r| (text[r] == *lit.as_bytes()) == eq);
            }
        }
        Pred::Like(p, negated) if p.contained().is_some() => {
            search_eval(p, *negated, t, rows, base, out, buf);
        }
        _ => {
            for &i in rows {
                let r = t.get(i).map_or(VRef::Missing, VRef::Str);
                out[i - base] = pred.eval(r, buf);
            }
        }
    }
}

/// Text searched at a time by [`search_eval`] (which copies it for `ILIKE`).
const SEARCH_BYTES: usize = 32 << 10;

/// `[NOT] [I]LIKE '%literal%'` over text in place: the rows lie side by side,
/// so the literal is searched for in many at once. A match that is not
/// inside one row (it crosses a boundary, or is in between) does not count.
fn search_eval(
    p: &LikePattern,
    negated: bool,
    t: &TextColumn,
    rows: &[usize],
    base: usize,
    out: &mut [Truth],
    buf: &mut Vec<char>,
) {
    let text = t.text();
    let mut lower: Vec<u8> = Vec::new();
    let mut at = 0;
    while at < rows.len() {
        // The next rows within `SEARCH_BYTES`, not matching until found.
        let (first, mut end) = (at, at);
        let mut range: Option<std::ops::Range<usize>> = None;
        while let Some(&i) = rows.get(end) {
            out[i - base] = match t.span(i) {
                Some(s) => {
                    let start = range.as_ref().map_or(s.start, |r| r.start);
                    if end > first && s.end - start > SEARCH_BYTES {
                        break;
                    }
                    range = Some(start..s.end);
                    Some(negated)
                }
                None => None,
            };
            end += 1;
        }
        at = end;
        let Some(range) = range else { continue };
        let group = &rows[first..end];
        // Unselected rows are searched too: not worth it for a few rows
        // among many.
        let sparse = 2 * group.len() < rows[end - 1] - rows[first];
        let found = !sparse && range.len() <= SEARCH_BYTES && {
            let hay = &text.as_bytes()[range.clone()];
            match p.contained() {
                Some((f, false)) => {
                    mark(f, hay, range.start, t, group, |i| {
                        out[i - base] = Some(!negated);
                    });
                    true
                }
                Some((f, true)) if hay.is_ascii() => {
                    lower.clear();
                    lower.extend_from_slice(hay);
                    lower.make_ascii_lowercase();
                    mark(f, &lower, range.start, t, group, |i| {
                        out[i - base] = Some(!negated);
                    });
                    true
                }
                _ => false,
            }
        };
        if !found {
            for &i in group {
                out[i - base] = t.get(i).map(|s| p.matches(s, buf) != negated);
            }
        }
    }
}

/// Calls `hit` for each of `rows` whose span of `t` contains what `f` looks
/// for; `hay` is `t`'s text from `start` on, up to the last row's end.
fn mark(
    f: &memchr::memmem::Finder<'_>,
    hay: &[u8],
    start: usize,
    t: &TextColumn,
    rows: &[usize],
    mut hit: impl FnMut(usize),
) {
    let mut spans = rows.iter().filter_map(|i| t.span(*i).map(|s| (*i, s)));
    let Some((mut row, mut span)) = spans.next() else {
        return;
    };
    let mut from = 0;
    while let Some(off) = hay.get(from..).and_then(|h| f.find(h)) {
        let pos = start + from + off;
        while span.end <= pos {
            let Some(next) = spans.next() else { return };
            (row, span) = next;
        }
        from = if span.start <= pos && pos + f.needle().len() <= span.end {
            hit(row);
            span.end - start
        } else {
            pos + 1 - start
        };
    }
}

/// A compiled filter.
#[derive(Debug, Clone)]
pub(crate) struct Filter {
    root: Node,
}

impl Filter {
    pub(crate) fn new(e: &Expr) -> Self {
        Self { root: compile(e) }
    }

    /// Seed the top-level conjunction's initial order with estimated kept
    /// fractions, one per conjunct in written order (ADR-0049). Ignored
    /// unless the filter is a conjunction of exactly that many parts; does
    /// not count as an adaptive reorder.
    pub(crate) fn set_priors(&mut self, kept: &[f64]) {
        if let Node::And(c) = &mut self.root {
            if c.conj.len() == kept.len() && c.adaptive {
                for (x, &k) in c.conj.iter_mut().zip(kept) {
                    x.prior = k.is_finite().then_some(k.clamp(0.0, 1.0));
                }
                let before = c.reorders;
                c.rank();
                c.reorders = before;
            }
        }
    }

    /// The top-level conjunction's current evaluation order (tests).
    #[cfg(test)]
    pub(crate) fn order(&self) -> Vec<usize> {
        match &self.root {
            Node::And(c) => c.order.clone(),
            _ => vec![0],
        }
    }

    /// Times a conjunction's order changed (adaptive ordering).
    pub(crate) fn reorders(&self) -> u64 {
        fn count(n: &Node) -> u64 {
            match n {
                Node::And(c) => c.reorders + c.conj.iter().map(|x| count(&x.node)).sum::<u64>(),
                Node::Or(v) => v.iter().map(count).sum(),
                Node::Not(x) => count(x),
                _ => 0,
            }
        }
        count(&self.root)
    }

    /// Truth of the filter for rows `start..end` of `b`.
    pub(crate) fn eval(&mut self, b: &Batch<'_>, start: usize, end: usize) -> Result<Vec<Truth>> {
        let rows: Vec<usize> = (start..end).collect();
        self.eval_rows(b, &rows, start, end - start)
    }

    /// Truth of the filter for `rows` of `b` (ascending, within
    /// `base..base + len`), indexed from `base`.
    pub(crate) fn eval_rows(
        &mut self,
        b: &Batch<'_>,
        rows: &[usize],
        base: usize,
        len: usize,
    ) -> Result<Vec<Truth>> {
        let mut out = vec![None; len];
        self.root.eval(b, rows, base, &mut out, &mut Vec::new())?;
        Ok(out)
    }

    /// The filter with every conjunction pinned to its written order
    /// (measurements of the adaptive order).
    #[cfg(test)]
    fn fixed_order(mut self) -> Self {
        if let Node::And(c) = &mut self.root {
            c.adaptive = false;
            c.order = (0..c.conj.len()).collect();
        }
        self
    }

    /// Number of scalar-fallback nodes.
    #[cfg(test)]
    fn fallbacks(&self) -> usize {
        fn count(n: &Node) -> usize {
            match n {
                Node::Row(_) => 1,
                Node::And(c) => c.conj.iter().map(|x| count(&x.node)).sum(),
                Node::Or(v) => v.iter().map(count).sum(),
                Node::Not(x) => count(x),
                Node::Leaf(..) | Node::SevTable(_) => 0,
            }
        }
        count(&self.root)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::collections::{BTreeMap, HashMap};

    use proptest::prelude::*;
    use stratadb_common::TenantId;

    use super::*;
    use crate::eval::Datum;

    fn arb_value() -> impl Strategy<Value = Value> {
        prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (-3i64..3).prop_map(Value::Int),
            (0u64..3).prop_map(Value::UInt),
            prop::sample::select(vec![-1.5f64, 0.0, 2.0, f64::NAN]).prop_map(Value::Float),
            prop::sample::select(vec!["", "a", "ab", "ERROR", "%x", "Ab", "b"])
                .prop_map(|s| Value::String(s.to_owned())),
            (-2i64..2).prop_map(Value::Timestamp),
            prop::collection::vec(0u8..2, 0..2).prop_map(Value::Bytes),
            prop::collection::vec((-1i64..2).prop_map(Value::Int), 0..2).prop_map(Value::List),
        ]
    }

    fn arb_datum() -> impl Strategy<Value = Datum> {
        prop_oneof![1 => Just(None), 5 => arb_value().prop_map(Some)]
    }

    fn arb_opt_str() -> impl Strategy<Value = Option<String>> {
        prop::option::of(
            prop::sample::select(vec!["", "a", "ab", "api", "ERROR", "%x"]).prop_map(str::to_owned),
        )
    }

    fn arb_map() -> impl Strategy<Value = BTreeMap<String, Value>> {
        prop::collection::btree_map(
            prop::sample::select(vec!["a", "b", "r"]).prop_map(str::to_owned),
            arb_value(),
            0..3,
        )
    }

    #[derive(Debug, Clone)]
    struct Rows {
        ints: Vec<(i64, i64, i64)>,
        sev: Vec<u8>,
        strs: Vec<[Option<String>; 5]>,
        body: Vec<Datum>,
        attrs: Vec<BTreeMap<String, Value>>,
        res: Vec<BTreeMap<String, Value>>,
        shredded: Option<Vec<Datum>>,
    }

    fn arb_rows() -> impl Strategy<Value = Rows> {
        (1usize..40).prop_flat_map(|n| {
            let five = (
                arb_opt_str(),
                arb_opt_str(),
                arb_opt_str(),
                arb_opt_str(),
                arb_opt_str(),
            )
                .prop_map(|(a, b, c, d, e)| [a, b, c, d, e]);
            (
                prop::collection::vec((-2i64..2, -2i64..2, 0i64..3), n),
                prop::collection::vec(
                    prop_oneof![3 => prop::sample::select(vec![0u8, 1, 9, 13, 17, 21]), 1 => any::<u8>()],
                    n,
                ),
                prop::collection::vec(five, n),
                prop::collection::vec(arb_datum(), n),
                prop::collection::vec(arb_map(), n),
                prop::collection::vec(arb_map(), n),
                prop::option::of(prop::collection::vec(arb_datum(), n)),
            )
                .prop_map(|(ints, sev, strs, body, attrs, res, shredded)| Rows {
                    ints,
                    sev,
                    strs,
                    body,
                    attrs,
                    res,
                    shredded,
                })
        })
    }

    fn batch<'a>(r: &Rows, t: &'a TenantId) -> Batch<'a> {
        let mut cols = HashMap::new();
        cols.insert(
            ColumnId::EventTime,
            ColumnData::Ints(std::sync::Arc::new(r.ints.iter().map(|x| x.0).collect())),
        );
        cols.insert(
            ColumnId::IngestTime,
            ColumnData::Ints(std::sync::Arc::new(r.ints.iter().map(|x| x.1).collect())),
        );
        cols.insert(
            ColumnId::SchemaVersion,
            ColumnData::Ints(std::sync::Arc::new(r.ints.iter().map(|x| x.2).collect())),
        );
        cols.insert(
            ColumnId::Severity,
            ColumnData::U8s(std::sync::Arc::new(r.sev.clone())),
        );
        for (j, id) in [
            ColumnId::Service,
            ColumnId::SeverityText,
            ColumnId::TraceId,
            ColumnId::SpanId,
            ColumnId::EventId,
        ]
        .into_iter()
        .enumerate()
        {
            let vals: Vec<Option<String>> = r.strs.iter().map(|s| s[j].clone()).collect();
            // Both representations: plain for even columns, dictionary for
            // odd ones (the dictionary fast path must agree with scalar).
            let col = if j % 2 == 0 {
                stratadb_schema::column::StrColumn::from_options(vals).unwrap()
            } else {
                let mut dict: Vec<String> = Vec::new();
                let codes = vals
                    .iter()
                    .map(|v| match v {
                        None => 0,
                        Some(s) => match dict.iter().position(|d| d == s) {
                            Some(k) => k as u32 + 1,
                            None => {
                                dict.push(s.clone());
                                dict.len() as u32
                            }
                        },
                    })
                    .collect();
                stratadb_schema::column::StrColumn::from_dict(dict, codes).unwrap()
            };
            cols.insert(id, ColumnData::Strs(col));
        }
        cols.insert(
            ColumnId::Body,
            ColumnData::Values(std::sync::Arc::new(r.body.clone())),
        );
        cols.insert(
            ColumnId::Attributes,
            ColumnData::Maps(std::sync::Arc::new(r.attrs.clone())),
        );
        cols.insert(
            ColumnId::ResourceAttributes,
            ColumnData::Maps(std::sync::Arc::new(r.res.clone())),
        );
        let mut shredded = crate::exec::ByScope::default();
        if let Some(s) = &r.shredded {
            shredded.insert(Scope::Attributes, "s".to_owned(), s.clone());
        }
        Batch {
            len: r.ints.len(),
            tenant: t,
            cols: cols.into_iter().collect(),
            shredded,
            raw: Default::default(),
            text: Default::default(),
        }
    }

    fn arb_col() -> impl Strategy<Value = Expr> {
        prop::sample::select(vec![
            ColumnRef::EventTime,
            ColumnRef::IngestTime,
            ColumnRef::SchemaVersion,
            ColumnRef::Severity,
            ColumnRef::SeverityNumber,
            ColumnRef::Service,
            ColumnRef::SeverityText,
            ColumnRef::TraceId,
            ColumnRef::SpanId,
            ColumnRef::EventId,
            ColumnRef::Body,
            ColumnRef::TenantId,
            ColumnRef::Attr("a".into()),
            ColumnRef::Attr("s".into()),
            ColumnRef::Attr("zz".into()),
            ColumnRef::Resource("r".into()),
            ColumnRef::Attributes,
            ColumnRef::ResourceAttributes,
        ])
        .prop_map(Expr::Column)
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

    fn lit(v: Value) -> Box<Expr> {
        Box::new(Expr::Literal(v))
    }

    fn arb_leaf() -> impl Strategy<Value = Expr> {
        // Severity names/numbers as literals exercise the 256-entry table.
        let sev_lit = prop_oneof![
            prop::sample::select(vec!["ERROR", "INFO", "UNSPECIFIED", "error"])
                .prop_map(|s| Value::String(s.to_owned())),
            (0i64..30).prop_map(Value::Int),
        ];
        let any_lit = prop_oneof![3 => arb_value(), 1 => sev_lit];
        prop_oneof![
            (arb_col(), arb_op(), any_lit.clone()).prop_map(|(c, op, v)| Expr::Cmp(
                Box::new(c),
                op,
                lit(v)
            )),
            (any_lit.clone(), arb_op(), arb_col()).prop_map(|(v, op, c)| Expr::Cmp(
                lit(v),
                op,
                Box::new(c)
            )),
            (arb_col(), arb_op(), arb_col()).prop_map(|(a, op, b)| Expr::Cmp(
                Box::new(a),
                op,
                Box::new(b)
            )),
            (
                arb_col(),
                prop::collection::vec(any_lit, 0..4),
                any::<bool>()
            )
                .prop_map(|(c, list, negated)| Expr::InList {
                    expr: Box::new(c),
                    list,
                    negated
                }),
            (arb_col(), any::<bool>()).prop_map(|(c, negated)| Expr::IsNull {
                expr: Box::new(c),
                negated
            }),
            (arb_col(), any::<bool>()).prop_map(|(c, negated)| Expr::IsMissing {
                expr: Box::new(c),
                negated
            }),
            (
                arb_col(),
                prop::sample::select(vec![
                    "%", "a%", "%b", "%a%", "a_", "", "_%", "\\%x", "%A%", "E%R"
                ]),
                any::<bool>(),
                any::<bool>()
            )
                .prop_map(|(c, p, negated, ci)| Expr::Like {
                    expr: Box::new(c),
                    pattern: p.to_owned(),
                    negated,
                    case_insensitive: ci
                }),
            arb_col(),
            any::<bool>().prop_map(|b| Expr::Literal(Value::Bool(b))),
            (arb_col(), arb_op(), (-2i64..2).prop_map(Value::Timestamp)).prop_map(|(c, op, v)| {
                Expr::Cmp(
                    Box::new(Expr::TimeBucket {
                        width_ns: 2,
                        expr: Box::new(c),
                    }),
                    op,
                    lit(v),
                )
            }),
        ]
    }

    fn arb_expr() -> impl Strategy<Value = Expr> {
        arb_leaf().prop_recursive(4, 24, 2, |inner| {
            prop_oneof![
                (inner.clone(), inner.clone()).prop_map(|(a, b)| Expr::and(a, b)),
                (inner.clone(), inner.clone()).prop_map(|(a, b)| Expr::or(a, b)),
                inner.prop_map(|a| Expr::Not(Box::new(a))),
            ]
        })
    }

    /// Filters with literal-only parts (folded at plan time) mixed in.
    fn arb_foldable() -> impl Strategy<Value = Expr> {
        let lit_leaf = prop_oneof![
            prop_oneof![
                Just(Value::Bool(true)),
                Just(Value::Bool(false)),
                Just(Value::Null),
                Just(Value::Int(1))
            ]
            .prop_map(Expr::Literal),
            (arb_value(), arb_op(), arb_value()).prop_map(|(a, op, b)| Expr::Cmp(
                lit(a),
                op,
                lit(b)
            )),
            (
                arb_value(),
                prop::collection::vec(arb_value(), 0..3),
                any::<bool>()
            )
                .prop_map(|(v, list, negated)| Expr::InList {
                    expr: lit(v),
                    list,
                    negated
                }),
            (arb_value(), any::<bool>()).prop_map(|(v, negated)| Expr::IsNull {
                expr: lit(v),
                negated
            }),
            (arb_value(), any::<bool>()).prop_map(|(v, negated)| Expr::IsMissing {
                expr: lit(v),
                negated
            }),
            ("[ab%_]{0,4}", any::<bool>(), any::<bool>()).prop_map(|(pat, negated, ci)| {
                Expr::Like {
                    expr: lit(Value::String("ab".into())),
                    pattern: pat,
                    negated,
                    case_insensitive: ci,
                }
            }),
        ];
        let leaf = prop_oneof![2 => arb_leaf(), 1 => lit_leaf];
        leaf.prop_recursive(4, 24, 2, |inner| {
            prop_oneof![
                (inner.clone(), inner.clone()).prop_map(|(a, b)| Expr::and(a, b)),
                (inner.clone(), inner.clone()).prop_map(|(a, b)| Expr::or(a, b)),
                inner.clone().prop_map(|a| Expr::Not(Box::new(a))),
                inner.prop_map(|a| Expr::and(a.clone(), a)),
            ]
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// Constant folding and duplicate elimination never change a row's
        /// truth (spec STRATA-SYS-08-018).
        #[test]
        fn folding_preserves_truth(rows in arb_rows(), e in arb_foldable()) {
            let t = TenantId::new("ab").unwrap();
            let b = batch(&rows, &t);
            let folded = crate::plan::fold(&e);
            for i in 0..b.len {
                let want = eval_truth(&e, &b, i).unwrap();
                prop_assert_eq!(eval_truth(&folded, &b, i).unwrap(), want, "row {} of {:?} -> {:?}", i, e, folded);
            }
        }

        /// The vectorized evaluator agrees with the scalar one on every row,
        /// for whole batches and for chunks starting mid-batch.
        #[test]
        fn vectorized_equals_scalar(rows in arb_rows(), e in arb_expr(), start in 0usize..40) {
            let t = TenantId::new("ab").unwrap();
            let b = batch(&rows, &t);
            let mut f = Filter::new(&e);
            let start = start.min(b.len);
            // Repeated evaluation crosses several re-rankings of every
            // conjunction (adaptive order must never change a result).
            for round in 0..(3 * REORDER_EVERY) {
                let from = if round % 2 == 0 { start } else { 0 };
                let got = f.eval(&b, from, b.len).unwrap();
                for i in from..b.len {
                    let want = eval_truth(&e, &b, i).unwrap();
                    prop_assert_eq!(got[i - from], want, "row {} of {:?} (round {})", i, e, round);
                }
            }
        }
    }

    /// Filter cost of an expensive predicate written before a selective
    /// one, adaptive vs written order. Run with `cargo test --release -p
    /// stratadb-query vector::tests::conjunction_order_cost -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "timing measurement"]
    fn conjunction_order_cost() {
        let t = TenantId::new("ab").unwrap();
        let n = 1024;
        let mut cols = HashMap::new();
        let mut sev = vec![Severity::Info.as_u8(); n];
        for i in (0..n).step_by(100) {
            sev[i] = Severity::Fatal.as_u8();
        }
        cols.insert(
            ColumnId::Severity,
            ColumnData::U8s(std::sync::Arc::new(sev)),
        );
        let body: Vec<Datum> = (0..n)
            .map(|i| {
                Some(Value::String(format!(
                    "request {i} served by node-{} in {} ms ok",
                    i % 97,
                    i % 13
                )))
            })
            .collect();
        cols.insert(
            ColumnId::Body,
            ColumnData::Values(std::sync::Arc::new(body)),
        );
        let b = Batch {
            len: n,
            tenant: &t,
            cols: cols.into_iter().collect(),
            shredded: Default::default(),
            raw: Default::default(),
            text: Default::default(),
        };
        let e = Expr::and(
            Expr::Like {
                expr: Box::new(Expr::Column(ColumnRef::Body)),
                pattern: "%TIMEOUT%".into(),
                negated: true,
                case_insensitive: true,
            },
            Expr::Cmp(
                Box::new(Expr::Column(ColumnRef::Severity)),
                CmpOp::Eq,
                lit(Value::String("FATAL".into())),
            ),
        );
        for (name, mut f) in [
            ("adaptive", Filter::new(&e)),
            ("written order", Filter::new(&e).fixed_order()),
        ] {
            let reps = 2000;
            let t0 = std::time::Instant::now();
            let mut kept = 0;
            for _ in 0..reps {
                kept += f
                    .eval(&b, 0, n)
                    .unwrap()
                    .iter()
                    .filter(|x| **x == Some(true))
                    .count();
            }
            let ns = t0.elapsed().as_nanos() as f64 / (reps * n) as f64;
            println!("{name:14} {ns:6.2} ns/row ({kept} kept)");
        }
    }

    #[test]
    fn conjunctions_learn_to_run_cheap_selective_predicates_first() {
        // 1,000 rows: one FATAL row, every body long. Written order puts the
        // expensive, unselective LIKE first.
        let t = TenantId::new("ab").unwrap();
        let n = 1000;
        let mut cols = HashMap::new();
        let mut sev = vec![Severity::Info.as_u8(); n];
        sev[7] = Severity::Fatal.as_u8();
        cols.insert(
            ColumnId::Severity,
            ColumnData::U8s(std::sync::Arc::new(sev)),
        );
        let body: Vec<Datum> = (0..n)
            .map(|i| {
                Some(Value::String(format!(
                    "{} request {i} ok",
                    "padding ".repeat(20)
                )))
            })
            .collect();
        cols.insert(
            ColumnId::Body,
            ColumnData::Values(std::sync::Arc::new(body)),
        );
        let b = Batch {
            len: n,
            tenant: &t,
            cols: cols.into_iter().collect(),
            shredded: Default::default(),
            raw: Default::default(),
            text: Default::default(),
        };
        let e = Expr::and(
            Expr::Like {
                expr: Box::new(Expr::Column(ColumnRef::Body)),
                pattern: "%ok%".into(),
                negated: false,
                case_insensitive: true,
            },
            Expr::Cmp(
                Box::new(Expr::Column(ColumnRef::Severity)),
                CmpOp::Eq,
                lit(Value::String("FATAL".into())),
            ),
        );
        let mut f = Filter::new(&e);
        // The static estimate already prefers the severity table.
        let Node::And(c) = &f.root else {
            panic!("not a conjunction")
        };
        assert_eq!(c.order, vec![1, 0]);
        for _ in 0..(2 * REORDER_EVERY) {
            let got = f.eval(&b, 0, n).unwrap();
            assert_eq!(got.iter().filter(|x| **x == Some(true)).count(), 1);
        }
        let Node::And(c) = &f.root else {
            panic!("not a conjunction")
        };
        assert_eq!(c.order, vec![1, 0], "measured order keeps severity first");
        // The LIKE ran only on the one row severity kept, every time.
        assert_eq!(c.conj[0].evaluated, u64::from(2 * REORDER_EVERY));
        assert_eq!(c.conj[1].evaluated, u64::from(2 * REORDER_EVERY) * n as u64);

        // A misleading static estimate is corrected by measurement: the
        // severity table is the cheapest guess, but `severity != 'FATAL'`
        // rejects nothing here, while `event_time = 7` keeps one row.
        let mut cols = HashMap::new();
        cols.insert(
            ColumnId::Severity,
            ColumnData::U8s(std::sync::Arc::new(vec![Severity::Info.as_u8(); n])),
        );
        let mut times = vec![5i64; n];
        times[3] = 7;
        cols.insert(
            ColumnId::EventTime,
            ColumnData::Ints(std::sync::Arc::new(times)),
        );
        let b = Batch {
            len: n,
            tenant: &t,
            cols: cols.into_iter().collect(),
            shredded: Default::default(),
            raw: Default::default(),
            text: Default::default(),
        };
        let e = Expr::and(
            Expr::Cmp(
                Box::new(Expr::Column(ColumnRef::Severity)),
                CmpOp::Ne,
                lit(Value::String("FATAL".into())),
            ),
            Expr::Cmp(
                Box::new(Expr::Column(ColumnRef::EventTime)),
                CmpOp::Eq,
                lit(Value::Timestamp(7)),
            ),
        );
        let mut f = Filter::new(&e);
        let Node::And(c) = &f.root else {
            panic!("not a conjunction")
        };
        assert_eq!(c.order, vec![0, 1], "static guess: severity first");
        for _ in 0..(2 * REORDER_EVERY) {
            let got = f.eval(&b, 0, n).unwrap();
            assert_eq!(got.iter().filter(|x| **x == Some(true)).count(), 1);
        }
        let Node::And(c) = &f.root else {
            panic!("not a conjunction")
        };
        assert!(c.reorders >= 1);
        assert_eq!(f.reorders(), c.reorders);
        assert_eq!(c.order[0], 1, "the selective conjunct runs first: {c:?}");

        // Estimated priors (ADR-0049) fix the same misleading guess before
        // anything is measured, without counting as an adaptive reorder;
        // measurement then still has the last word.
        let mut f = Filter::new(&e);
        assert_eq!(f.order(), vec![0, 1]);
        f.set_priors(&[1.0, 1.0 / n as f64]);
        assert_eq!(f.order(), vec![1, 0]);
        assert_eq!(f.reorders(), 0);
        f.set_priors(&[0.5]); // wrong arity: ignored
        assert_eq!(f.order(), vec![1, 0]);
        for _ in 0..(2 * REORDER_EVERY) {
            let got = f.eval(&b, 0, n).unwrap();
            assert_eq!(got.iter().filter(|x| **x == Some(true)).count(), 1);
        }
        assert_eq!(f.order(), vec![1, 0]);
        let Node::And(c) = &f.root else {
            panic!("not a conjunction")
        };
        assert_eq!(
            c.conj[0].evaluated,
            u64::from(2 * REORDER_EVERY),
            "the unselective conjunct only ever saw the rows the first kept"
        );
        // Written order (measurements) ignores priors.
        let mut fixed = Filter::new(&e).fixed_order();
        fixed.set_priors(&[1.0, 0.0]);
        assert_eq!(fixed.order(), vec![0, 1]);
    }

    fn arb_group_expr() -> impl Strategy<Value = Expr> {
        prop_oneof![
            4 => arb_col(),
            1 => arb_col().prop_map(|c| Expr::TimeBucket { width_ns: 2, expr: Box::new(c) }),
            1 => arb_leaf(),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1000))]

        /// The borrowed group-key encoder is byte-identical to encoding the
        /// evaluated (owned) datum, so grouping semantics are unchanged.
        #[test]
        fn group_key_into_equals_group_key_bytes(rows in arb_rows(), e in arb_group_expr()) {
            let t = TenantId::new("ab").unwrap();
            let b = batch(&rows, &t);
            for i in 0..b.len {
                let mut enc = stratadb_common::codec::Encoder::new();
                b.group_key_into(&e, i, &mut enc).unwrap();
                let want = eval::group_key_bytes(&crate::exec::eval_expr(&e, &b, i).unwrap());
                prop_assert_eq!(enc.into_inner(), want, "row {} of {:?}", i, e);
            }
        }
    }

    #[test]
    fn common_shapes_compile_without_fallback() {
        let col = |c| Box::new(Expr::Column(c));
        let e = Expr::and(
            Expr::Cmp(col(ColumnRef::Service), CmpOp::Eq, lit(Value::from("api"))),
            Expr::or(
                Expr::Cmp(
                    lit(Value::from("ERROR")),
                    CmpOp::Eq,
                    col(ColumnRef::Severity),
                ),
                Expr::Like {
                    expr: col(ColumnRef::Body),
                    pattern: "%TIMEOUT%".into(),
                    negated: false,
                    case_insensitive: true,
                },
            ),
        );
        assert_eq!(Filter::new(&e).fallbacks(), 0);
        let whole_map = Expr::IsNull {
            expr: col(ColumnRef::Attributes),
            negated: false,
        };
        assert_eq!(Filter::new(&whole_map).fallbacks(), 1);
    }

    /// A text column as storage reads one, value headers between the rows.
    fn text_column(rows: &[Option<String>]) -> TextColumn {
        let mut e = stratadb_common::codec::Encoder::new();
        for s in rows {
            e.put_u8(u8::from(s.is_some()));
            if let Some(s) = s {
                stratadb_schema::codec::encode_string_value(&mut e, s);
            }
        }
        TextColumn::from_opt_values(e.into_inner(), rows.len(), None)
            .unwrap()
            .unwrap()
    }

    /// Every predicate over `rows` of a text column against evaluating it
    /// on each string.
    fn check_text(strings: &[Option<String>], rows: &[usize], preds: &[Pred]) {
        let t = text_column(strings);
        for pred in preds {
            let mut got = vec![None; strings.len()];
            text_eval(pred, &t, rows, 0, &mut got, &mut Vec::new());
            for &i in rows {
                let v = strings[i].as_deref().map_or(VRef::Missing, VRef::Str);
                let want = pred.eval(v, &mut Vec::new());
                assert_eq!(got[i], want, "{pred:?} row {i} of {strings:?}");
            }
        }
    }

    fn likes(pattern: &str) -> impl Iterator<Item = Pred> + '_ {
        [(false, false), (false, true), (true, false), (true, true)]
            .into_iter()
            .map(move |(fold, negated)| {
                Pred::Like(Box::new(LikePattern::new(pattern, fold)), negated)
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1500))]

        /// Searching many rows at once finds what searching each does:
        /// literals that also occur across rows, in value headers (tag and
        /// length bytes) and in rows that are not asked for.
        #[test]
        fn text_predicates_equal_per_row_evaluation(
            strings in prop::collection::vec(prop::option::weighted(0.85, prop_oneof![
                6 => "[aAb\u{1}\u{2}\u{6}]{0,6}",
                1 => "[ab\u{e9}\u{c9}]{0,4}",
                1 => "[a-c]{126,131}",
            ]), 1..40),
            mask in prop::collection::vec(any::<bool>(), 40),
            all in any::<bool>(),
            literal in prop_oneof![
                4 => "[aAb\u{1}\u{2}\u{6}]{1,3}",
                1 => "[a\u{e9}\u{c9}]{1,2}",
                1 => Just(String::new()),
            ],
        ) {
            let rows: Vec<usize> = (0..strings.len()).filter(|i| all || mask[*i]).collect();
            let mut preds: Vec<Pred> = ["%{}%", "{}%", "%{}", "{}", "%{}_%"]
                .iter()
                .flat_map(|p| likes(&p.replace("{}", &literal)).collect::<Vec<_>>())
                .collect();
            for op in [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Ge] {
                for flip in [false, true] {
                    preds.push(Pred::Cmp { op, lit: Value::String(literal.clone()), flip });
                }
            }
            check_text(&strings, &rows, &preds);
        }
    }

    #[test]
    fn long_and_scattered_rows_are_searched_like_short_ones() {
        // Rows longer than what is searched at once, among short ones.
        let mut strings: Vec<Option<String>> = Vec::new();
        for i in 0..600usize {
            strings.push(match i % 97 {
                0 => None,
                5 => Some(format!("{}Needle", "x".repeat(SEARCH_BYTES + i))),
                6 => Some("y".repeat(SEARCH_BYTES + i)),
                _ => Some(format!(
                    "{}{}",
                    "z".repeat(i),
                    if i.is_multiple_of(7) { "nEEDle" } else { "" }
                )),
            });
        }
        let preds: Vec<Pred> = likes("%needle%").chain(likes("%Needle%")).collect();
        let all: Vec<usize> = (0..strings.len()).collect();
        check_text(&strings, &all, &preds);
        let some: Vec<usize> = all
            .iter()
            .copied()
            .filter(|i| i.is_multiple_of(5))
            .collect();
        check_text(&strings, &some, &preds);
        check_text(&strings, &[], &preds);
    }
}
