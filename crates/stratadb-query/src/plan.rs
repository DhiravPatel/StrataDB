//! Semantic analysis and logical planning (spec §13.3, §13.4).
//!
//! Responsibilities: expand `SELECT *`, validate aggregate/grouping rules,
//! statically reject comparisons between canonical columns and literals of the
//! wrong type (no silent coercion), resolve ORDER BY keys, compute the set of
//! segment columns to read (projection pruning), and extract *sound* segment
//! pruning predicates from top-level conjuncts of `WHERE`.

use std::collections::{BTreeSet, HashMap};

use stratadb_common::{Error, Result};
use stratadb_schema::column::ColumnId;
use stratadb_schema::{Severity, Value};
/// Per-source pruning predicates, defined by storage (spec STRATA-ARCH-01-003):
/// the planner states them, storage evaluates them against its statistics
/// and indexes.
pub use stratadb_storage::scan::Pruning;
use stratadb_storage::scan::{IndexField, StatCmp, StatField};

use crate::ast::*;
use crate::diag::clip;
use crate::expr_index::ExprIndex;
use crate::having::{must_be_grouped, Aggregates, Binder};
use crate::systable::ColumnType;

#[derive(Debug, Clone, PartialEq)]
pub enum SortSource {
    /// Index into the output columns.
    Output(usize),
    /// Expression evaluated per source row (non-aggregate queries only).
    Hidden(Expr),
}

#[derive(Debug, Clone, PartialEq)]
pub enum OutputSource {
    /// Evaluate per row (non-aggregate query).
    Row(Expr),
    /// Index into `Plan::group_by`.
    Group(usize),
    /// Index into `Plan::aggregates`.
    Agg(usize),
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub explain: ExplainMode,
    /// The table to read.
    pub table: Table,
    pub output_names: Vec<String>,
    pub outputs: Vec<OutputSource>,
    pub filter: Option<Expr>,
    pub aggregate: bool,
    pub group_by: Vec<Expr>,
    /// Of the select list and of `HAVING`.
    pub aggregates: Vec<(AggFunc, Option<Expr>)>,
    /// `HAVING`: only groups for which it is true are results.
    pub having: Option<Expr>,
    pub order: Vec<(SortSource, bool)>,
    pub limit: Option<u64>,
    pub columns: BTreeSet<ColumnId>,
    pub pruning: Pruning,
    /// Attribute keys referenced individually (`attributes['k']`), and whether
    /// the whole map is referenced (`attributes`, `SELECT *`). Same for resource.
    pub attr_keys: BTreeSet<String>,
    pub whole_attributes: bool,
    pub resource_keys: BTreeSet<String>,
    pub whole_resource: bool,
    /// Attribute (resp. resource) keys referenced only as whole `GROUP BY`
    /// keys (`GROUP BY attributes['k']` and nowhere else, except as that
    /// group's output column): scans need only their encoded bytes, so they
    /// may be returned undecoded (`ColumnRequest::raw_attr_keys`).
    pub raw_group_attr_keys: BTreeSet<String>,
    pub raw_group_resource_keys: BTreeSet<String>,
}

pub(crate) fn column_id(c: &ColumnRef) -> Option<ColumnId> {
    Some(match c {
        ColumnRef::EventTime => ColumnId::EventTime,
        ColumnRef::IngestTime => ColumnId::IngestTime,
        ColumnRef::Service => ColumnId::Service,
        ColumnRef::Severity | ColumnRef::SeverityNumber => ColumnId::Severity,
        ColumnRef::SeverityText => ColumnId::SeverityText,
        ColumnRef::Body => ColumnId::Body,
        ColumnRef::TraceId => ColumnId::TraceId,
        ColumnRef::SpanId => ColumnId::SpanId,
        ColumnRef::EventId => ColumnId::EventId,
        ColumnRef::SchemaVersion => ColumnId::SchemaVersion,
        ColumnRef::Attributes | ColumnRef::Attr(_) | ColumnRef::Field(..) => ColumnId::Attributes,
        ColumnRef::ResourceAttributes | ColumnRef::Resource(_) => ColumnId::ResourceAttributes,
        ColumnRef::TenantId => return None,
    })
}

/// Expected literal class for a canonical column, used for static type checks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Class {
    Timestamp,
    Text,
    Number,
    Bool,
    Dynamic,
}

fn class_of(c: &ColumnRef) -> Class {
    match c {
        ColumnRef::EventTime | ColumnRef::IngestTime => Class::Timestamp,
        ColumnRef::Service
        | ColumnRef::Severity
        | ColumnRef::SeverityText
        | ColumnRef::TraceId
        | ColumnRef::SpanId
        | ColumnRef::EventId
        | ColumnRef::TenantId => Class::Text,
        ColumnRef::SeverityNumber | ColumnRef::SchemaVersion => Class::Number,
        ColumnRef::Field(_, ty) => match ty {
            ColumnType::Timestamp => Class::Timestamp,
            ColumnType::String => Class::Text,
            ColumnType::Int | ColumnType::Float => Class::Number,
            ColumnType::Bool => Class::Bool,
            ColumnType::Value | ColumnType::Map => Class::Dynamic,
        },
        _ => Class::Dynamic,
    }
}

pub(crate) fn class_of_expr(e: &Expr) -> Class {
    match e {
        Expr::Column(c) => class_of(c),
        Expr::TimeBucket { .. } => Class::Timestamp,
        _ => Class::Dynamic,
    }
}

fn check_literal(col: &ColumnRef, lit: &Value) -> Result<()> {
    check_class(col, class_of(col), lit)
}

/// Whether `what`, of this class, can be compared with `lit`.
pub(crate) fn check_class(what: impl std::fmt::Display, class: Class, lit: &Value) -> Result<()> {
    let ok = matches!(
        (class, lit),
        (_, Value::Null)
            | (Class::Dynamic, _)
            | (Class::Timestamp, Value::Timestamp(_))
            | (Class::Text, Value::String(_))
            | (Class::Bool, Value::Bool(_))
            | (
                Class::Number,
                Value::Int(_) | Value::UInt(_) | Value::Float(_)
            )
    );
    if ok {
        return Ok(());
    }
    let hint = match class {
        Class::Timestamp => " (use TIMESTAMP '2026-01-01T00:00:00Z')",
        _ => "",
    };
    Err(Error::invalid_input(format!(
        "type mismatch: `{}` cannot be compared with {}{hint}",
        clip(what),
        lit.type_name()
    )))
}

/// Largest product of the lengths of a constant text and its `LIKE` pattern.
/// Matching the two can take as many steps, and planning does it to fold the
/// condition, before admission: one 64 KiB query could take 500 million.
const MAX_CONSTANT_LIKE: usize = 1 << 20;

fn type_check(e: &Expr) -> Result<()> {
    let mut err = None;
    e.walk(&mut |x| {
        if err.is_some() {
            return;
        }
        let r = match x {
            Expr::Cmp(a, _, b) => match (a.as_ref(), b.as_ref()) {
                (Expr::Column(c), Expr::Literal(v)) | (Expr::Literal(v), Expr::Column(c)) => {
                    check_literal(c, v)
                }
                _ => Ok(()),
            },
            Expr::InList { expr, list, .. } => match expr.as_ref() {
                Expr::Column(c) => list.iter().try_for_each(|v| check_literal(c, v)),
                _ => Ok(()),
            },
            Expr::Like { expr, pattern, .. } => match expr.as_ref() {
                Expr::Literal(Value::String(s))
                    if s.len().saturating_mul(pattern.len()) > MAX_CONSTANT_LIKE =>
                {
                    Err(Error::invalid_input(format!(
                        "LIKE between a constant of {} bytes and a pattern of {} bytes is too much work to plan; the product may be at most {MAX_CONSTANT_LIKE}",
                        s.len(),
                        pattern.len()
                    )))
                }
                Expr::Column(c) if !matches!(class_of(c), Class::Text | Class::Dynamic) => {
                    let c = clip(c);
                    Err(Error::invalid_input(format!(
                        "LIKE requires a text column, `{c}` is not"
                    )))
                }
                _ => Ok(()),
            },
            _ => Ok(()),
        };
        if let Err(e) = r {
            err = Some(e);
        }
    });
    err.map_or(Ok(()), Err)
}

fn conjuncts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::And(v) => v.iter().for_each(|x| conjuncts(x, out)),
        other => out.push(other),
    }
}

/// A filter split into its top-level `event_time` bounds and the other
/// conjuncts (per-source partial caching, spec STRATA-ARCH-09-002): for a
/// source whose time range lies inside the bounds, every time conjunct is
/// true for every row, so the filter there equals the residual alone
/// (`TRUE AND x = x`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimeSplit {
    /// Inclusive bounds implied by the time conjuncts (`None`: unbounded).
    pub lo: Option<i64>,
    pub hi: Option<i64>,
    /// Every top-level conjunct that is not an `event_time` comparison with
    /// a timestamp literal, in filter order.
    pub residual: Vec<Expr>,
}

impl TimeSplit {
    pub fn of(filter: Option<&Expr>) -> TimeSplit {
        let mut out = TimeSplit::default();
        let Some(f) = filter else {
            return out;
        };
        let mut cs = Vec::new();
        conjuncts(f, &mut cs);
        for c in cs {
            let bound = match c {
                Expr::Cmp(a, op, b) => match (a.as_ref(), b.as_ref()) {
                    (Expr::Column(ColumnRef::EventTime), Expr::Literal(Value::Timestamp(t))) => {
                        time_bound(*op, *t)
                    }
                    (Expr::Literal(Value::Timestamp(t)), Expr::Column(ColumnRef::EventTime)) => {
                        time_bound(op.flip(), *t)
                    }
                    _ => None,
                },
                _ => None,
            };
            match bound {
                Some((lo, hi)) => {
                    if let Some(lo) = lo {
                        out.lo = Some(out.lo.map_or(lo, |x| x.max(lo)));
                    }
                    if let Some(hi) = hi {
                        out.hi = Some(out.hi.map_or(hi, |x| x.min(hi)));
                    }
                }
                None => out.residual.push(c.clone()),
            }
        }
        out
    }

    /// Whether every row of a source with this inclusive time range passes
    /// every time conjunct.
    pub fn covers(&self, (min, max): (i64, i64)) -> bool {
        self.lo.is_none_or(|lo| min >= lo) && self.hi.is_none_or(|hi| max <= hi)
    }
}

/// Inclusive bounds of `event_time OP t`; `None` for forms that are not a
/// single interval (`!=`) or overflow.
fn time_bound(op: CmpOp, t: i64) -> Option<(Option<i64>, Option<i64>)> {
    Some(match op {
        CmpOp::Eq => (Some(t), Some(t)),
        CmpOp::Ge => (Some(t), None),
        CmpOp::Gt => (Some(t.checked_add(1)?), None),
        CmpOp::Le => (None, Some(t)),
        CmpOp::Lt => (None, Some(t.checked_sub(1)?)),
        CmpOp::Ne => return None,
    })
}

fn require_key(c: &ColumnRef, p: &mut Pruning) {
    match c {
        ColumnRef::Attr(k) => {
            p.required_attrs.insert(k.clone());
        }
        ColumnRef::Resource(k) => {
            p.required_resource.insert(k.clone());
        }
        _ => {}
    }
}

/// The storage field an equality predicate on `c` names (string-valued
/// identifier and attribute columns).
fn equals_field(c: &ColumnRef) -> Option<IndexField> {
    Some(match c {
        ColumnRef::TraceId => IndexField::TraceId,
        ColumnRef::SpanId => IndexField::SpanId,
        ColumnRef::EventId => IndexField::EventId,
        ColumnRef::Attr(k) => IndexField::Attr(k.clone()),
        ColumnRef::Resource(k) => IndexField::Resource(k.clone()),
        _ => return None,
    })
}

/// The column statistics field of a column (ADR-0048); `event_time` and
/// `severity` are covered by the footer itself.
pub(crate) fn stat_field(c: &ColumnRef) -> Option<StatField> {
    Some(match c {
        ColumnRef::Service => StatField::Service,
        ColumnRef::SeverityText => StatField::SeverityText,
        ColumnRef::TraceId => StatField::TraceId,
        ColumnRef::SpanId => StatField::SpanId,
        ColumnRef::EventId => StatField::EventId,
        ColumnRef::Body => StatField::Body,
        ColumnRef::IngestTime => StatField::IngestTime,
        ColumnRef::Attr(k) => StatField::Attr(k.clone()),
        ColumnRef::Resource(k) => StatField::Resource(k.clone()),
        _ => return None,
    })
}

fn stat_cmp(op: CmpOp) -> Option<StatCmp> {
    Some(match op {
        CmpOp::Eq => StatCmp::Eq,
        CmpOp::Lt => StatCmp::Lt,
        CmpOp::Le => StatCmp::Le,
        CmpOp::Gt => StatCmp::Gt,
        CmpOp::Ge => StatCmp::Ge,
        CmpOp::Ne => return None,
    })
}

fn severity_code(v: &Value) -> Option<u8> {
    // Unknown severity text can never match; u8::MAX is not a valid code.
    v.as_str()
        .map(|s| Severity::parse(s).map_or(u8::MAX, Severity::as_u8))
}

fn intersect_sev(p: &mut Pruning, set: BTreeSet<u8>) {
    p.severities = Some(match p.severities.take() {
        Some(prev) => prev.intersection(&set).copied().collect(),
        None => set,
    });
}

/// Derive pruning predicates. Only top-level conjuncts are used, and only
/// forms whose truth implies the pruning condition (soundness).
/// A filter that metadata can evaluate exactly: only `event_time`
/// comparisons with timestamp literals and `severity = 'NAME'` /
/// `severity IN (...)` with canonical names, joined by `AND`. A source whose
/// time range lies inside `[time_lo, time_hi]` then matches exactly the rows
/// of the listed severities (STRATA-SYS-09-006/007).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaFilter {
    /// Inclusive bounds.
    pub time_lo: Option<i64>,
    pub time_hi: Option<i64>,
    /// `None`: every severity.
    pub severities: Option<BTreeSet<u8>>,
}

impl MetaFilter {
    /// `None` when any part of `filter` is not of the supported forms.
    pub fn of(filter: Option<&Expr>) -> Option<Self> {
        let mut m = MetaFilter::default();
        let Some(f) = filter else {
            return Some(m);
        };
        let canonical = |v: &Value| -> Option<u8> {
            let s = v.as_str()?;
            let sev = Severity::parse(s)?;
            (sev.as_str() == s).then(|| sev.as_u8())
        };
        let mut cs = Vec::new();
        conjuncts(f, &mut cs);
        for c in cs {
            match c {
                Expr::Cmp(a, op, b) => {
                    let (col, op, lit) = match (a.as_ref(), b.as_ref()) {
                        (Expr::Column(c), Expr::Literal(v)) => (c, *op, v),
                        (Expr::Literal(v), Expr::Column(c)) => (c, op.flip(), v),
                        _ => return None,
                    };
                    match (col, lit) {
                        (ColumnRef::EventTime, Value::Timestamp(t)) => {
                            let t = *t;
                            let (lo, hi) = match op {
                                CmpOp::Eq => (Some(t), Some(t)),
                                CmpOp::Ge => (Some(t), None),
                                CmpOp::Gt => (Some(t.checked_add(1)?), None),
                                CmpOp::Le => (None, Some(t)),
                                CmpOp::Lt => (None, Some(t.checked_sub(1)?)),
                                CmpOp::Ne => return None,
                            };
                            if let Some(lo) = lo {
                                m.time_lo = Some(m.time_lo.map_or(lo, |x| x.max(lo)));
                            }
                            if let Some(hi) = hi {
                                m.time_hi = Some(m.time_hi.map_or(hi, |x| x.min(hi)));
                            }
                        }
                        (ColumnRef::Severity, v) if op == CmpOp::Eq => {
                            m.restrict(BTreeSet::from([canonical(v)?]));
                        }
                        _ => return None,
                    }
                }
                Expr::InList {
                    expr,
                    list,
                    negated: false,
                } if matches!(expr.as_ref(), Expr::Column(ColumnRef::Severity)) => {
                    let set = list
                        .iter()
                        .map(canonical)
                        .collect::<Option<BTreeSet<u8>>>()?;
                    m.restrict(set);
                }
                _ => return None,
            }
        }
        Some(m)
    }

    fn restrict(&mut self, set: BTreeSet<u8>) {
        self.severities = Some(match self.severities.take() {
            Some(prev) => prev.intersection(&set).copied().collect(),
            None => set,
        });
    }

    /// Whether every row of a source with this inclusive time range passes
    /// the time bounds.
    pub fn covers_time(&self, (min, max): (i64, i64)) -> bool {
        self.time_lo.is_none_or(|lo| min >= lo) && self.time_hi.is_none_or(|hi| max <= hi)
    }
}

pub fn extract_pruning(filter: &Expr) -> Pruning {
    let mut p = Pruning::default();
    let mut cs = Vec::new();
    conjuncts(filter, &mut cs);
    for c in cs {
        match c {
            Expr::Cmp(a, op, b) => {
                let (col, op, lit) = match (a.as_ref(), b.as_ref()) {
                    (Expr::Column(c), Expr::Literal(v)) => (c, *op, v),
                    (Expr::Literal(v), Expr::Column(c)) => (c, op.flip(), v),
                    _ => continue,
                };
                if matches!(lit, Value::Null) {
                    continue; // comparison with NULL is never true; no pruning needed
                }
                require_key(col, &mut p);
                if let (ColumnRef::EventTime, Value::Timestamp(t)) = (col, lit) {
                    let t = *t;
                    let (lo, hi) = match op {
                        CmpOp::Eq => (Some(t), Some(t)),
                        CmpOp::Ge => (Some(t), None),
                        CmpOp::Gt => (t.checked_add(1), None),
                        CmpOp::Le => (None, Some(t)),
                        CmpOp::Lt => (None, t.checked_sub(1)),
                        CmpOp::Ne => (None, None),
                    };
                    if let Some(lo) = lo {
                        p.time_lo = Some(p.time_lo.map_or(lo, |x| x.max(lo)));
                    }
                    if let Some(hi) = hi {
                        p.time_hi = Some(p.time_hi.map_or(hi, |x| x.min(hi)));
                    }
                }
                if let (CmpOp::Eq, Value::String(v), Some(f)) = (op, lit, equals_field(col)) {
                    p.add_equals(&f, vec![v.clone()]);
                }
                if let (Some(f), Some(op)) = (stat_field(col), stat_cmp(op)) {
                    p.add_compare(f, op, lit.clone());
                }
                if let (ColumnRef::Severity, CmpOp::Eq) = (col, op) {
                    if let Some(code) = severity_code(lit) {
                        intersect_sev(&mut p, BTreeSet::from([code]));
                    }
                }
            }
            Expr::InList {
                expr,
                list,
                negated: false,
            } => {
                if let Expr::Column(col) = expr.as_ref() {
                    require_key(col, &mut p);
                    if *col == ColumnRef::Severity {
                        intersect_sev(&mut p, list.iter().filter_map(severity_code).collect());
                    }
                    let strings: Option<Vec<String>> =
                        list.iter().map(|v| v.as_str().map(str::to_owned)).collect();
                    if let (Some(f), Some(vals)) = (equals_field(col), strings) {
                        p.add_equals(&f, vals);
                    }
                    if let Some(f) = stat_field(col) {
                        p.add_in(f, list.clone());
                    }
                }
            }
            Expr::Like {
                expr,
                pattern,
                negated: false,
                ..
            } => {
                if let Expr::Column(col) = expr.as_ref() {
                    require_key(col, &mut p);
                    let field = match col {
                        ColumnRef::Body => Some(IndexField::Body),
                        ColumnRef::Attr(k) => Some(IndexField::Attr(k.clone())),
                        ColumnRef::Resource(k) => Some(IndexField::Resource(k.clone())),
                        _ => None,
                    };
                    if let Some(f) = field {
                        p.add_like(&f, pattern);
                    }
                }
            }
            Expr::IsNull {
                expr,
                negated: false,
            }
            | Expr::IsMissing {
                expr,
                negated: true,
            } => {
                if let Expr::Column(col) = expr.as_ref() {
                    require_key(col, &mut p);
                }
            }
            _ => {}
        }
    }
    p
}

/// A literal's truth value in a filter (`truth_of`): `None` when `e` is not
/// a literal.
fn literal_truth(e: &Expr) -> Option<crate::eval::Truth> {
    match e {
        Expr::Literal(v) => Some(crate::eval::truth_of(&Some(v.clone()))),
        _ => None,
    }
}

fn truth_literal(t: crate::eval::Truth) -> Expr {
    Expr::Literal(t.map_or(Value::Null, Value::Bool))
}

fn flatten<'e>(e: &'e Expr, and: bool, out: &mut Vec<&'e Expr>) {
    match e {
        Expr::And(v) if and => v.iter().for_each(|x| flatten(x, and, out)),
        Expr::Or(v) if !and => v.iter().for_each(|x| flatten(x, and, out)),
        other => out.push(other),
    }
}

/// Constant folding and duplicate elimination for a filter (spec
/// STRATA-SYS-08-018), exact under three-valued logic:
/// - comparisons, `IN`, `LIKE`, `IS [NOT] NULL` and `time_bucket` over
///   literals are evaluated once;
/// - `false AND x` = `false`, `true AND x` = `x`, `true OR x` = `true`,
///   `false OR x` = `x`, `NOT literal` folds;
/// - repeated operands of an `AND` (or `OR`) chain are kept once.
pub fn fold(e: &Expr) -> Expr {
    match e {
        Expr::And(..) | Expr::Or(..) => {
            let and = matches!(e, Expr::And(..));
            let mut parts = Vec::new();
            flatten(e, and, &mut parts);
            let mut kept: Vec<Expr> = Vec::new();
            let mut index = ExprIndex::default();
            for p in parts {
                let f = fold(p);
                match literal_truth(&f) {
                    // Absorbing element: the whole chain is decided.
                    Some(Some(b)) if b != and => return truth_literal(Some(b)),
                    // Identity element: drop it.
                    Some(Some(_)) => continue,
                    _ => {}
                }
                if index.find_or_add(&f, kept.len(), |i| &kept[i]).is_none() {
                    kept.push(f);
                }
            }
            let mut it = kept.into_iter();
            match it.next() {
                // Every operand was the identity.
                None => truth_literal(Some(and)),
                Some(first) => it.fold(first, if and { Expr::and } else { Expr::or }),
            }
        }
        Expr::Not(x) => {
            let f = fold(x);
            match literal_truth(&f) {
                Some(t) => truth_literal(crate::eval::not(t)),
                None => Expr::Not(Box::new(f)),
            }
        }
        Expr::Cmp(l, op, r) => {
            let (l, r) = (fold(l), fold(r));
            if let (Expr::Literal(a), Expr::Literal(b)) = (&l, &r) {
                let o = crate::eval::compare(&Some(a.clone()), &Some(b.clone()));
                return truth_literal(o.map(|o| match op {
                    CmpOp::Eq => o.is_eq(),
                    CmpOp::Ne => o.is_ne(),
                    CmpOp::Lt => o.is_lt(),
                    CmpOp::Le => o.is_le(),
                    CmpOp::Gt => o.is_gt(),
                    CmpOp::Ge => o.is_ge(),
                }));
            }
            Expr::Cmp(Box::new(l), *op, Box::new(r))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let x = fold(expr);
            if let Expr::Literal(v) = &x {
                let d = Some(v.clone());
                let mut unknown = false;
                let mut found = false;
                for item in list {
                    match crate::eval::compare(&d, &Some(item.clone())) {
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
                return truth_literal(if *negated { crate::eval::not(t) } else { t });
            }
            Expr::InList {
                expr: Box::new(x),
                list: list.clone(),
                negated: *negated,
            }
        }
        Expr::IsNull { expr, negated } => {
            let x = fold(expr);
            if let Expr::Literal(v) = &x {
                return truth_literal(Some(matches!(v, Value::Null) != *negated));
            }
            Expr::IsNull {
                expr: Box::new(x),
                negated: *negated,
            }
        }
        Expr::IsMissing { expr, negated } => {
            let x = fold(expr);
            if matches!(x, Expr::Literal(_)) {
                // A literal is never missing.
                return truth_literal(Some(*negated));
            }
            Expr::IsMissing {
                expr: Box::new(x),
                negated: *negated,
            }
        }
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => {
            let x = fold(expr);
            if let Expr::Literal(v) = &x {
                let t = match v {
                    Value::String(s) => {
                        Some(crate::eval::like(s, pattern, *case_insensitive) != *negated)
                    }
                    _ => None,
                };
                return truth_literal(t);
            }
            Expr::Like {
                expr: Box::new(x),
                pattern: pattern.clone(),
                negated: *negated,
                case_insensitive: *case_insensitive,
            }
        }
        Expr::TimeBucket { width_ns, expr } => {
            let x = fold(expr);
            if let Expr::Literal(v) = &x {
                return Expr::Literal(match v {
                    Value::Timestamp(t) => Value::Timestamp(t.div_euclid(*width_ns) * width_ns),
                    _ => Value::Null,
                });
            }
            Expr::TimeBucket {
                width_ns: *width_ns,
                expr: Box::new(x),
            }
        }
        other => other.clone(),
    }
}

impl Plan {
    pub fn new(stmt: Statement) -> Result<Self> {
        let mut q = stmt.query;
        if let Some(f) = &q.filter {
            if f.contains_agg() {
                return Err(Error::invalid_input(
                    "aggregate functions are not allowed in WHERE",
                ));
            }
            type_check(f)?;
        }
        // Fold constants (a filter that folds to true keeps every row).
        q.filter = q
            .filter
            .as_ref()
            .map(fold)
            .filter(|f| literal_truth(f) != Some(Some(true)));
        for g in &q.group_by {
            if g.contains_agg() {
                return Err(Error::invalid_input(
                    "aggregate functions are not allowed in GROUP BY",
                ));
            }
        }
        let items: Vec<SelectItem> = match q.select {
            Some(items) => items,
            None => q
                .table
                .star()
                .into_iter()
                .map(|c| SelectItem {
                    expr: Expr::Column(c),
                    alias: None,
                })
                .collect(),
        };
        for it in &items {
            type_check(&it.expr)?;
        }
        let has_agg = items.iter().any(|i| i.expr.contains_agg());
        if q.distinct {
            if has_agg || !q.group_by.is_empty() || q.having.is_some() {
                return Err(Error::invalid_input(
                    "SELECT DISTINCT cannot be combined with GROUP BY, HAVING or aggregate functions",
                ));
            }
            // DISTINCT is grouping by the whole select list.
            let mut index = ExprIndex::default();
            for it in &items {
                let next = q.group_by.len();
                if index
                    .find_or_add(&it.expr, next, |i| &q.group_by[i])
                    .is_none()
                {
                    q.group_by.push(it.expr.clone());
                }
            }
        }
        let aggregate = !q.group_by.is_empty() || q.having.is_some() || has_agg;
        let mut aggregates = Aggregates::default();
        let group_index = ExprIndex::of(q.group_by.iter(), |i| &q.group_by[i]);
        let mut outputs = Vec::with_capacity(items.len());
        for it in &items {
            if !aggregate {
                outputs.push(OutputSource::Row(it.expr.clone()));
                continue;
            }
            match &it.expr {
                Expr::Agg { .. } => {
                    outputs.push(OutputSource::Agg(aggregates.find_or_add(&it.expr)));
                }
                e if e.contains_agg() => {
                    return Err(Error::invalid_input(format!(
                        "`{}`: expressions over aggregates are not supported",
                        clip(e)
                    )))
                }
                e => match group_index.find(e, |i| &q.group_by[i]) {
                    Some(i) => outputs.push(OutputSource::Group(i)),
                    None => return Err(ungrouped(it, &q.group_by)),
                },
            }
        }
        let having = match q.having {
            Some(mut h) => {
                type_check(&h)?;
                Binder {
                    outputs: &outputs,
                    group_by: &q.group_by,
                    group_index: &group_index,
                    aggregates: &mut aggregates,
                }
                .bind(&mut h)?;
                Some(fold(&h)).filter(|h| literal_truth(h) != Some(Some(true)))
            }
            None => None,
        };
        let aggregates = aggregates.into_list();
        let output_names: Vec<String> = items.iter().map(SelectItem::name).collect();
        let mut order = Vec::new();
        let sorts = !q.order_by.is_empty();
        let sort_items = if sorts { items.as_slice() } else { &[] };
        let item_aliases = aliases(sort_items);
        let item_index = ExprIndex::of(sort_items.iter().map(|i| &i.expr), |i| &items[i].expr);
        // A key that repeats an earlier one is left out: rows that reach it
        // are equal in it.
        let mut sorted_outputs = BTreeSet::new();
        let mut hidden: Vec<&Expr> = Vec::new();
        let mut hidden_index = ExprIndex::default();
        for ob in &q.order_by {
            let src = match &ob.key {
                OrderKey::Position(n) => {
                    if *n == 0 || *n > items.len() {
                        return Err(Error::invalid_input(format!(
                            "ORDER BY position {n} is out of range (1..={})",
                            items.len()
                        )));
                    }
                    SortSource::Output(n - 1)
                }
                OrderKey::Alias(a) => match item_aliases.get(a.as_str()) {
                    Some(i) => SortSource::Output(*i),
                    None => {
                        return Err(Error::invalid_input(format!(
                            "ORDER BY `{}` is neither a column nor an output alias",
                            clip(a)
                        )))
                    }
                },
                OrderKey::Expr(e) => match item_index.find(e, |i| &items[i].expr) {
                    Some(i) => SortSource::Output(i),
                    None if !aggregate && !e.contains_agg() => {
                        type_check(e)?;
                        SortSource::Hidden(e.clone())
                    }
                    None => {
                        let kind = if q.distinct {
                            "with SELECT DISTINCT"
                        } else {
                            "in aggregate queries"
                        };
                        return Err(Error::invalid_input(format!(
                            "ORDER BY `{}` must reference an output column {kind}",
                            clip(e)
                        )));
                    }
                },
            };
            let repeated = match (&src, &ob.key) {
                (SortSource::Output(i), _) => !sorted_outputs.insert(*i),
                (SortSource::Hidden(_), OrderKey::Expr(e)) => {
                    let next = hidden.len();
                    hidden.push(e);
                    hidden_index.find_or_add(e, next, |i| hidden[i]).is_some()
                }
                (SortSource::Hidden(_), _) => false,
            };
            if !repeated {
                order.push((src, ob.desc));
            }
        }
        let mut columns = BTreeSet::new();
        let (mut attr_keys, mut resource_keys) = (BTreeSet::new(), BTreeSet::new());
        let (mut whole_attributes, mut whole_resource) = (false, false);
        let mut add = |e: &Expr| {
            e.walk(&mut |x| {
                if let Expr::Column(c) = x {
                    if let Some(id) = column_id(c) {
                        columns.insert(id);
                    }
                    match c {
                        // A built system table serves its columns by name.
                        ColumnRef::Attr(k) | ColumnRef::Field(k, _) => {
                            attr_keys.insert(k.clone());
                        }
                        ColumnRef::Resource(k) => {
                            resource_keys.insert(k.clone());
                        }
                        ColumnRef::Attributes => whole_attributes = true,
                        ColumnRef::ResourceAttributes => whole_resource = true,
                        _ => {}
                    }
                }
            })
        };
        items.iter().for_each(|i| add(&i.expr));
        // Those of HAVING too.
        aggregates.iter().flat_map(|(_, a)| a).for_each(&mut add);
        q.filter.iter().for_each(&mut add);
        q.group_by.iter().for_each(&mut add);
        for (s, _) in &order {
            if let SortSource::Hidden(e) = s {
                add(e);
            }
        }
        let (raw_group_attr_keys, raw_group_resource_keys) =
            raw_group_keys(aggregate, &aggregates, q.filter.as_ref(), &q.group_by);
        let pruning = q.filter.as_ref().map(extract_pruning).unwrap_or_default();
        Ok(Plan {
            explain: stmt.explain,
            table: q.table,
            output_names,
            outputs,
            filter: q.filter,
            aggregate,
            group_by: q.group_by,
            aggregates,
            having,
            order,
            limit: q.limit,
            columns,
            pruning,
            attr_keys,
            whole_attributes,
            resource_keys,
            whole_resource,
            raw_group_attr_keys,
            raw_group_resource_keys,
        })
    }
}

/// The first select item of each alias.
fn aliases(items: &[SelectItem]) -> HashMap<&str, usize> {
    let mut first = HashMap::new();
    for (i, it) in items.iter().enumerate() {
        if let Some(a) = &it.alias {
            first.entry(a.as_str()).or_insert(i);
        }
    }
    first
}

/// A select item that is neither a group key nor an aggregate.
fn ungrouped(it: &SelectItem, group_by: &[Expr]) -> Error {
    let mut e = must_be_grouped(&it.expr);
    let column = it.alias.as_deref().and_then(ColumnRef::from_name);
    if let Some(c) = column.map(Expr::Column).filter(|c| group_by.contains(c)) {
        e = format!("{e}; `{c}` in GROUP BY is the column, not the alias");
    }
    Error::invalid_input(e)
}

/// Keys of `GROUP BY attributes['k']` / `resource['k']` entries that no other
/// part of the query evaluates per row (see `Plan::raw_group_attr_keys`).
fn raw_group_keys(
    aggregate: bool,
    aggregates: &[(AggFunc, Option<Expr>)],
    filter: Option<&Expr>,
    group_by: &[Expr],
) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut attr, mut res) = (BTreeSet::new(), BTreeSet::new());
    if !aggregate {
        return (attr, res);
    }
    // Every other per-row use: filters, aggregate arguments, and group keys
    // that are expressions over the attribute.
    let mut other: BTreeSet<(bool, String)> = BTreeSet::new();
    let mut note = |e: &Expr| {
        e.walk(&mut |x| match x {
            Expr::Column(ColumnRef::Attr(k)) => {
                other.insert((false, k.clone()));
            }
            Expr::Column(ColumnRef::Resource(k)) => {
                other.insert((true, k.clone()));
            }
            _ => {}
        })
    };
    aggregates.iter().flat_map(|(_, a)| a).for_each(&mut note);
    filter.into_iter().for_each(&mut note);
    for g in group_by {
        match g {
            Expr::Column(ColumnRef::Attr(k)) => {
                attr.insert(k.clone());
            }
            Expr::Column(ColumnRef::Resource(k)) => {
                res.insert(k.clone());
            }
            e => note(e),
        }
    }
    attr.retain(|k| !other.contains(&(false, k.clone())));
    res.retain(|k| !other.contains(&(true, k.clone())));
    (attr, res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{parse, ParseLimits};

    fn plan(s: &str) -> Result<Plan> {
        Plan::new(parse(s, &ParseLimits::default())?)
    }

    #[test]
    fn filters_are_folded_and_deduplicated() {
        let p =
            plan("SELECT body FROM logs WHERE 1 = 1 AND severity = 'ERROR' AND severity = 'ERROR'")
                .unwrap();
        assert_eq!(
            p.filter.as_ref().unwrap().to_string(),
            plan("SELECT body FROM logs WHERE severity = 'ERROR'")
                .unwrap()
                .filter
                .unwrap()
                .to_string()
        );
        // A filter that folds to true keeps every row: no filter at all.
        assert!(plan("SELECT body FROM logs WHERE 2 > 1 OR service = 'x'")
            .unwrap()
            .filter
            .is_none());
        // ... and one that folds to false stays as a constant.
        let p = plan("SELECT body FROM logs WHERE 1 = 2 AND service = 'x'").unwrap();
        assert_eq!(p.filter, Some(Expr::Literal(Value::Bool(false))));
        // Unknown (NULL) is not an identity element of AND.
        let p = plan("SELECT body FROM logs WHERE NULL = 1 AND service = 'x'").unwrap();
        assert!(matches!(p.filter, Some(Expr::And(..))), "{:?}", p.filter);
        // Folding feeds pruning: the time bound survives the constant.
        let p = plan(
            "SELECT body FROM logs WHERE TRUE AND event_time >= TIMESTAMP '2026-01-01T00:00:00Z'",
        )
        .unwrap();
        assert!(p.pruning.time_lo.is_some());
    }

    /// Constants are matched while planning, so what that can cost is
    /// bounded, wherever the condition is.
    #[test]
    fn a_long_like_between_constants_is_refused() {
        let like = |text: usize, pattern: usize| {
            let (t, p) = ("a".repeat(text), "a".repeat(pattern));
            format!("'{t}' LIKE '%_{p}b'")
        };
        for q in [
            format!("SELECT body FROM logs WHERE {}", like(40_000, 16_000)),
            format!(
                "SELECT body FROM logs WHERE NOT (body = 'x' OR {})",
                like(2_000, 1_000)
            ),
            format!("SELECT {} FROM logs", like(2_000, 1_000)),
            format!("SELECT body FROM logs ORDER BY {}", like(2_000, 1_000)),
            format!("SELECT count(*) FROM logs HAVING {}", like(2_000, 1_000)),
            format!("SELECT DISTINCT {} FROM logs", like(2_000, 1_000)),
            format!("SELECT {} AS x FROM logs GROUP BY x", like(2_000, 1_000)),
        ] {
            let e = plan(&q).unwrap_err();
            assert_eq!(e.kind(), stratadb_common::ErrorKind::InvalidInput);
            assert!(e.to_string().contains("too much work"), "{e}");
        }
        let short = plan(&format!(
            "SELECT body FROM logs WHERE {}",
            like(1_000, 1_000)
        ));
        assert_eq!(
            short.unwrap().filter,
            Some(Expr::Literal(Value::Bool(false)))
        );
        // A long pattern for a column is fine: rows are matched after admission.
        let column = format!(
            "SELECT body FROM logs WHERE body LIKE '%{}'",
            "a_".repeat(9_000)
        );
        assert!(plan(&column).is_ok());
    }

    #[test]
    fn raw_group_keys_only_when_used_solely_as_group_keys() {
        let raw = |q: &str| {
            let p = plan(q).unwrap();
            (p.raw_group_attr_keys, p.raw_group_resource_keys)
        };
        let set = |ks: &[&str]| ks.iter().map(|k| (*k).to_owned()).collect::<BTreeSet<_>>();
        assert_eq!(
            raw("SELECT attributes['u'] AS u, count(*) FROM logs GROUP BY attributes['u']"),
            (set(&["u"]), set(&[]))
        );
        assert_eq!(
            raw("SELECT count(*) FROM logs GROUP BY attributes['u'], resource['h']"),
            (set(&["u"]), set(&["h"]))
        );
        // Also filtered on, aggregated, or grouped by an expression: decoded.
        for q in [
            "SELECT count(*) FROM logs WHERE attributes['u'] = 'a' GROUP BY attributes['u']",
            "SELECT count(attributes['u']) FROM logs GROUP BY attributes['u']",
            "SELECT count(*) FROM logs GROUP BY attributes['u'], attributes['u'] = 'x'",
            "SELECT attributes['u'] FROM logs",
        ] {
            assert_eq!(raw(q), (set(&[]), set(&[])), "{q}");
        }
    }

    #[test]
    fn projection_and_pruning() {
        let p = plan("SELECT body FROM logs WHERE event_time >= TIMESTAMP '1970-01-01T00:00:01Z' \
                      AND event_time < TIMESTAMP '1970-01-01T00:00:02Z' AND severity IN ('ERROR','FATAL') \
                      AND attributes['region'] = 'eu' AND (service = 'a' OR attributes['x'] = 1)")
        .unwrap();
        assert_eq!(
            p.columns,
            BTreeSet::from([
                ColumnId::Body,
                ColumnId::EventTime,
                ColumnId::Severity,
                ColumnId::Attributes,
                ColumnId::Service
            ])
        );
        assert_eq!(p.pruning.time_lo, Some(1_000_000_000));
        assert_eq!(p.pruning.time_hi, Some(1_999_999_999));
        assert_eq!(p.pruning.severities, Some(BTreeSet::from([17, 21])));
        // `x` is inside an OR, so it must not become a required key.
        assert_eq!(
            p.pruning.required_attrs,
            BTreeSet::from(["region".to_owned()])
        );
    }

    #[test]
    fn negations_do_not_prune() {
        let p = plan(
            "SELECT * FROM logs WHERE NOT attributes['a'] = 1 AND attributes['b'] IS MISSING \
                      AND attributes['c'] NOT IN (1)",
        )
        .unwrap();
        assert!(p.pruning.required_attrs.is_empty());
    }

    #[test]
    fn validation_errors() {
        for bad in [
            "SELECT service, count(*) FROM logs",
            "SELECT * FROM logs GROUP BY service",
            "SELECT count(*) FROM logs WHERE count(*) > 1",
            "SELECT * FROM logs WHERE event_time > '2026-01-01'",
            "SELECT * FROM logs WHERE service = 5",
            "SELECT * FROM logs WHERE event_time LIKE 'x'",
            "SELECT service FROM logs ORDER BY 2",
            "SELECT service, count(*) FROM logs GROUP BY service ORDER BY body",
            "SELECT service FROM logs ORDER BY nope",
            // HAVING sees group keys and aggregates only, of the right type.
            "SELECT count(*) FROM logs GROUP BY service HAVING body = 'a'",
            "SELECT service FROM logs HAVING service = 'a'",
            "SELECT service AS s, count(*) FROM logs GROUP BY body HAVING s = 'a'",
            "SELECT count(*) FROM logs HAVING count(*) > '5'",
            "SELECT count(*) AS n FROM logs HAVING n IN (1, 'x')",
            "SELECT count(*) FROM logs GROUP BY service HAVING service = 5",
            "SELECT count(*) FROM logs HAVING max(event_time) > 5",
            "SELECT time_bucket(INTERVAL '1 h', event_time) AS t FROM logs GROUP BY t HAVING t > 'x'",
            "SELECT count(*) FROM logs HAVING sum(event_time > 5) > 1",
            "SELECT count(*) FROM logs HAVING count(*) LIKE '5%'",
            // DISTINCT.
            "SELECT DISTINCT count(*) FROM logs",
            "SELECT DISTINCT service FROM logs GROUP BY service",
            "SELECT DISTINCT service FROM logs HAVING TRUE",
            "SELECT DISTINCT service FROM logs ORDER BY body",
            // A type error inside BETWEEN.
            "SELECT * FROM logs WHERE event_time BETWEEN '2026-01-01' AND '2026-01-02'",
        ] {
            assert!(plan(bad).is_err(), "{bad} accepted");
        }
    }

    #[test]
    fn messages_repeat_only_a_short_piece_of_the_query() {
        let k = format!("attributes['{}']", "k".repeat(20_000));
        for sql in [
            format!("SELECT {k}, count(*) FROM logs"),
            format!("SELECT count(*) FROM logs GROUP BY service HAVING {k} = 1"),
            format!("SELECT count(*) = {k} FROM logs"),
            format!("SELECT DISTINCT service FROM logs ORDER BY {k}"),
            format!("SELECT count(*) FROM logs HAVING count({k}) = 'a'"),
        ] {
            let e = plan(&sql).unwrap_err().to_string();
            assert!(e.len() < 200, "{} bytes", e.len());
        }
        // An alias that a column hides is explained.
        let e = plan("SELECT attributes['s'] AS service, count(*) FROM logs GROUP BY service");
        let e = e.unwrap_err().to_string();
        assert_eq!(
            e,
            "invalid_input: `attributes['s']` must appear in GROUP BY or be inside an aggregate; \
             `service` in GROUP BY is the column, not the alias"
        );
    }

    #[test]
    fn having_is_bound_to_group_keys_and_aggregates() {
        let p = plan(
            "SELECT service AS s, count(*) AS n FROM logs GROUP BY service, body IS NULL \
             HAVING n > 1 AND count(*) < 9 AND (body IS NULL) = TRUE AND s = service \
             AND max(attributes['k']) IS NOT NULL AND TRUE",
        )
        .unwrap();
        // The new aggregate comes after those of the select list.
        assert_eq!(p.aggregates.len(), 2);
        assert_eq!(p.output_names, ["s", "n"]);
        assert_eq!(p.attr_keys, BTreeSet::from(["k".to_owned()]));
        let mut slots = Vec::new();
        p.having.as_ref().unwrap().walk(&mut |e| match e {
            Expr::Computed { from, .. } => slots.push(*from),
            Expr::Column(c) => panic!("{c} is left"),
            _ => {}
        });
        use Slot::{Agg, Group};
        assert_eq!(
            slots,
            [Agg(0), Agg(0), Group(1), Group(0), Group(0), Agg(1)]
        );
        // EXPLAIN shows it as written, without the constant.
        assert_eq!(
            p.having.unwrap().to_string(),
            "((((n > 1 AND count(*) < 9) AND body IS NULL = TRUE) AND s = service) \
             AND max(attributes['k']) IS NOT NULL)"
        );
        assert!(plan("SELECT count(*) FROM logs HAVING 1 = 1")
            .unwrap()
            .having
            .is_none());
        // An attribute that HAVING aggregates is not only a group key.
        let raw = |h: &str| {
            let k = "attributes['u']";
            let p = plan(&format!("SELECT {k} FROM logs GROUP BY {k} HAVING {h}")).unwrap();
            p.raw_group_attr_keys.len()
        };
        assert_eq!(raw("attributes['u'] IS NOT MISSING AND count(*) > 1"), 1);
        assert_eq!(raw("count(attributes['u']) > 1"), 0);
    }

    #[test]
    fn distinct_and_between_plan_like_the_long_form() {
        let same = |a: &str, b: &str| {
            assert_eq!(
                format!("{:?}", plan(a).unwrap()),
                format!("{:?}", plan(b).unwrap()),
                "{a}"
            );
        };
        same(
            "SELECT DISTINCT service, body FROM logs ORDER BY 2 LIMIT 5",
            "SELECT service, body FROM logs GROUP BY service, body ORDER BY 2 LIMIT 5",
        );
        assert_eq!(
            plan("SELECT DISTINCT service, service FROM logs")
                .unwrap()
                .group_by
                .len(),
            1
        );
        assert_eq!(
            plan("SELECT DISTINCT * FROM logs").unwrap().group_by.len(),
            11
        );
        // Pruning by time and by statistics, and metadata answers, need the
        // comparisons in the top-level AND.
        let t = |s: i64| format!("TIMESTAMP '1970-01-01T00:00:{s:02}Z'");
        let (a, b) = (t(1), t(2));
        same(
            &format!("SELECT count(*) FROM logs WHERE event_time BETWEEN {a} AND {b}"),
            &format!("SELECT count(*) FROM logs WHERE event_time >= {a} AND event_time <= {b}"),
        );
        let p = plan(&format!(
            "SELECT body FROM logs WHERE service = 'a' AND event_time BETWEEN {a} AND {b} \
             AND attributes['ms'] BETWEEN 5 AND 9"
        ))
        .unwrap();
        assert_eq!(
            (p.pruning.time_lo, p.pruning.time_hi),
            (Some(1_000_000_000), Some(2_000_000_000))
        );
        assert_eq!(p.pruning.required_attrs, BTreeSet::from(["ms".to_owned()]));
        assert_eq!(
            p.filter
                .as_ref()
                .map(|f| matches!(f, Expr::And(v) if v.len() == 5)),
            Some(true),
            "{:?}",
            p.filter
        );
    }

    #[test]
    fn aggregate_outputs() {
        let p = plan(
            "SELECT service, count(*) AS n, count(*) FROM logs GROUP BY service ORDER BY n DESC",
        )
        .unwrap();
        assert_eq!(p.aggregates.len(), 1, "duplicate aggregates are shared");
        assert_eq!(
            p.outputs,
            vec![
                OutputSource::Group(0),
                OutputSource::Agg(0),
                OutputSource::Agg(0)
            ]
        );
        assert_eq!(p.order, vec![(SortSource::Output(1), true)]);
        // Of two outputs with one alias, `ORDER BY` means the first.
        let p = plan("SELECT service AS x, body AS x FROM logs ORDER BY x").unwrap();
        assert_eq!(p.order, vec![(SortSource::Output(0), false)]);
    }
}
