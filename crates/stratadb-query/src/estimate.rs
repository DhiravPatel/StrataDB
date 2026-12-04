//! Cardinality estimation (spec STRATA-SYS-12-003/004, IV.45; ADR-0049).
//!
//! **Inputs, per source:** the footer (rows, time range, severity counts),
//! the column statistics (presence, nulls, bounds; ADR-0048) and the value
//! distributions (NDV, most common values, histograms). Sources without
//! distributions (memtable windows, segments written before them) use the
//! row-weighted average of the same predicate over the sources that have
//! them, else fixed defaults.
//!
//! **Predicates:**
//! - `=` and `<>`: the value's most-common-value count, or the rows outside
//!   the list spread evenly over the remaining distinct values;
//! - ranges: the equi-depth histogram (`event_time`: its own histogram, or
//!   uniform over the source's time range);
//! - `severity`: exact, from the footer's severity counts;
//! - `IS [NOT] NULL` / `IS [NOT] MISSING`: exact, from the statistics.
//!
//! **Combinators:**
//! - `AND` multiplies with exponential backoff (most selective first:
//!   `s1 · s2^½ · s3^¼ · …`), so correlated conjuncts are not
//!   catastrophically underestimated (STRATA-SYS-12-003).
//! - `OR` assumes independence; `NOT` is the complement.
//!
//! **Groups:** each key's NDV comes from merging the sources' HyperLogLog
//! sketches; keys are combined with the same backoff, capped by the rows,
//! and thinned for the filter's selectivity (the expected number of
//! distinct values among `m` of `n` rows).
//!
//! **Use:** estimates are reported (EXPLAIN, query statistics, the query
//! log, q-error metrics) and seed the vectorized filter's initial conjunct
//! order. They never decide what is read or returned, so a wrong estimate
//! costs time, never correctness.

use stratadb_schema::{Severity, Value};
use stratadb_storage::scan::{value_hash, DistSet, HistKind, Hll, ScanSource, StatField, StatsSet};

use crate::ast::{CmpOp, ColumnRef, Expr};
use crate::plan::{stat_field, Plan};

/// Fraction kept by `=` when nothing is known.
pub const DEFAULT_EQ: f64 = 0.005;
/// Fraction kept by a range comparison when nothing is known.
pub const DEFAULT_RANGE: f64 = 1.0 / 3.0;
/// Fraction kept by `LIKE` (patterns are not estimated).
pub const DEFAULT_LIKE: f64 = 0.1;
/// Fraction kept by any other predicate.
pub const DEFAULT_OTHER: f64 = 0.5;

/// A query's cardinality estimates.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CardEstimate {
    /// Rows of the sources to scan.
    pub rows_scanned: u64,
    /// Rows the filter is expected to pass.
    pub rows_matched: f64,
    /// Aggregation groups (aggregate queries whose keys can be estimated).
    pub groups: Option<f64>,
    /// Share of `rows_scanned` whose every predicate was estimated from
    /// the source's own metadata (1.0 without a filter).
    pub coverage: f64,
    /// Row-weighted fraction kept by each top-level conjunct of the filter,
    /// in written order (the vectorized filter's initial ranking).
    pub conjuncts: Vec<f64>,
}

/// What one source offers the estimator.
/// Metadata is fetched on first use: a query whose predicates need none
/// of it never decodes a segment's statistics or distributions.
struct View<'a> {
    src: &'a dyn ScanSource,
    rows: f64,
    time: (i64, i64),
    sev: std::cell::OnceCell<Option<Vec<(u8, u64)>>>,
}

impl<'a> View<'a> {
    fn of(src: &'a dyn ScanSource) -> Self {
        View {
            src,
            rows: src.rows() as f64,
            time: src.event_time_range(),
            sev: std::cell::OnceCell::new(),
        }
    }

    fn stats(&self) -> Option<&'a StatsSet> {
        self.src.column_stats()
    }

    fn dist(&self) -> Option<&'a DistSet> {
        self.src.distributions()
    }

    fn sev(&self) -> Option<&Vec<(u8, u64)>> {
        self.sev.get_or_init(|| self.src.severity_counts()).as_ref()
    }
}

/// Row-weighted sums of each leaf's selectivity over sources that knew it.
#[derive(Default)]
struct Pooled {
    sum: Vec<f64>,
    rows: Vec<f64>,
}

impl Pooled {
    fn add(&mut self, leaf: usize, sel: f64, rows: f64) {
        if self.sum.len() <= leaf {
            self.sum.resize(leaf + 1, 0.0);
            self.rows.resize(leaf + 1, 0.0);
        }
        self.sum[leaf] += sel * rows;
        self.rows[leaf] += rows;
    }

    fn get(&self, leaf: usize) -> Option<f64> {
        let r = *self.rows.get(leaf)?;
        (r > 0.0).then(|| self.sum[leaf] / r)
    }
}

/// `s1 · s2^½ · s3^¼ · …` over the selectivities sorted ascending.
pub fn dampened_and(sels: &mut [f64]) -> f64 {
    sels.sort_by(f64::total_cmp);
    let mut out = 1.0;
    let mut exp = 1.0;
    for &s in sels.iter() {
        out *= s.clamp(0.0, 1.0).powf(exp);
        exp *= 0.5;
    }
    out
}

fn flatten<'e>(e: &'e Expr, and: bool, out: &mut Vec<&'e Expr>) {
    match e {
        Expr::And(l, r) if and => {
            flatten(l, and, out);
            flatten(r, and, out);
        }
        Expr::Or(l, r) if !and => {
            flatten(l, and, out);
            flatten(r, and, out);
        }
        other => out.push(other),
    }
}

/// The top-level conjuncts of a filter, in written order (the vectorized
/// filter flattens the same way).
pub fn conjuncts(e: &Expr) -> Vec<&Expr> {
    let mut out = Vec::new();
    flatten(e, true, &mut out);
    out
}

/// Table-wide distinct counts of the fields compared with `=`, `<>` or
/// `IN`, from the sources' merged HyperLogLog sketches.
#[derive(Default)]
struct TableNdv(std::collections::HashMap<StatField, f64>);

impl TableNdv {
    fn of(filter: &Expr, views: &[View<'_>]) -> Self {
        fn fields(e: &Expr, out: &mut std::collections::BTreeSet<StatField>) {
            match e {
                Expr::And(l, r) | Expr::Or(l, r) => {
                    fields(l, out);
                    fields(r, out);
                }
                Expr::Not(x) => fields(x, out),
                Expr::InList { expr, .. } => {
                    if let Expr::Column(c) = expr.as_ref() {
                        out.extend(stat_field(c));
                    }
                }
                _ => {
                    if let Some((c, CmpOp::Eq | CmpOp::Ne, _)) = col_cmp(e) {
                        out.extend(stat_field(c));
                    }
                }
            }
        }
        let mut fs = std::collections::BTreeSet::new();
        fields(filter, &mut fs);
        let mut t = TableNdv::default();
        for f in fs {
            let mut hll = Hll::default();
            let mut any = false;
            for d in views.iter().filter_map(View::dist) {
                if let Some(fd) = d.get(&f) {
                    hll.merge(&fd.hll);
                    any = true;
                }
            }
            if any {
                t.0.insert(f, hll.estimate().max(1.0));
            }
        }
        t
    }

    /// Probability that a value outside a source's common values occurs in
    /// that source at all: its distinct values over the table's.
    fn share(&self, f: &StatField, source_ndv: u64) -> f64 {
        self.0
            .get(f)
            .map_or(1.0, |&n| (source_ndv as f64 / n).clamp(0.0, 1.0))
    }
}

struct Estimator {
    table: TableNdv,
    pooled: Pooled,
    /// Pass 2 (sources without own knowledge): read `pooled`.
    use_pooled: bool,
}

impl Estimator {
    /// Fraction of `v`'s rows kept by `e`; `known` is cleared when any leaf
    /// fell back to pooled values or defaults.
    fn sel(&mut self, e: &Expr, v: &View<'_>, leaf: &mut usize, known: &mut bool) -> f64 {
        match e {
            Expr::And(..) => {
                let mut parts = Vec::new();
                flatten(e, true, &mut parts);
                let mut s: Vec<f64> = parts.iter().map(|p| self.sel(p, v, leaf, known)).collect();
                dampened_and(&mut s)
            }
            Expr::Or(..) => {
                let mut parts = Vec::new();
                flatten(e, false, &mut parts);
                let none: f64 = parts
                    .iter()
                    .map(|p| 1.0 - self.sel(p, v, leaf, known))
                    .product();
                1.0 - none
            }
            Expr::Not(x) => 1.0 - self.sel(x, v, leaf, known),
            _ => {
                let id = *leaf;
                *leaf += 1;
                if let Some(s) = leaf_sel(e, v, &self.table) {
                    let s = s.clamp(0.0, 1.0);
                    if !self.use_pooled {
                        self.pooled.add(id, s, v.rows);
                    }
                    return s;
                }
                *known = false;
                if self.use_pooled {
                    if let Some(s) = self.pooled.get(id) {
                        return s;
                    }
                }
                default_sel(e)
            }
        }
    }
}

fn default_sel(e: &Expr) -> f64 {
    match e {
        Expr::Cmp(_, CmpOp::Eq, _) => DEFAULT_EQ,
        Expr::Cmp(_, CmpOp::Ne, _) => 1.0 - DEFAULT_EQ,
        Expr::Cmp(..) => DEFAULT_RANGE,
        Expr::InList { list, negated, .. } => {
            let s = (list.len() as f64 * DEFAULT_EQ).min(1.0);
            if *negated {
                1.0 - s
            } else {
                s
            }
        }
        Expr::Like { negated, .. } => {
            if *negated {
                1.0 - DEFAULT_LIKE
            } else {
                DEFAULT_LIKE
            }
        }
        _ => DEFAULT_OTHER,
    }
}

/// `(column, op, literal)` of a column-literal comparison, the literal on
/// the right.
fn col_cmp(e: &Expr) -> Option<(&ColumnRef, CmpOp, &Value)> {
    let Expr::Cmp(a, op, b) = e else {
        return None;
    };
    match (a.as_ref(), b.as_ref()) {
        (Expr::Column(c), Expr::Literal(v)) => Some((c, *op, v)),
        (Expr::Literal(v), Expr::Column(c)) => Some((c, op.flip(), v)),
        _ => None,
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Int(x) => Some(*x as f64),
        Value::UInt(x) => Some(*x as f64),
        Value::Float(x) if !x.is_nan() => Some(*x),
        _ => None,
    }
}

/// Fraction of values kept by `value OP x` given the fraction below `x`
/// (`lt`: `< x`, `le`: `<= x`).
fn range_part(op: CmpOp, lt: f64, le: f64) -> Option<f64> {
    Some(match op {
        CmpOp::Lt => lt,
        CmpOp::Le => le,
        CmpOp::Gt => 1.0 - le,
        CmpOp::Ge => 1.0 - lt,
        CmpOp::Eq | CmpOp::Ne => return None,
    })
}

/// Selectivity of a leaf predicate from `v`'s own metadata; `None` when it
/// has nothing to say.
fn leaf_sel(e: &Expr, v: &View<'_>, t: &TableNdv) -> Option<f64> {
    if v.rows <= 0.0 {
        return Some(0.0);
    }
    match e {
        Expr::Literal(x) => Some(match x {
            Value::Bool(true) => 1.0,
            _ => 0.0,
        }),
        Expr::Cmp(..) => {
            let (col, op, lit) = col_cmp(e)?;
            if matches!(lit, Value::Null) {
                return Some(0.0); // never true
            }
            cmp_sel(col, op, lit, v, t)
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let Expr::Column(col) = expr.as_ref() else {
                return None;
            };
            let mut seen = std::collections::HashSet::new();
            let mut s = 0.0;
            for x in list {
                if matches!(x, Value::Null) {
                    continue;
                }
                if value_hash(x).is_some_and(|h| !seen.insert(h)) {
                    continue; // duplicate list entry
                }
                s += cmp_sel(col, CmpOp::Eq, x, v, t)?;
            }
            let s = s.min(1.0);
            Some(if *negated {
                (present_frac(col, v)? - s).max(0.0)
            } else {
                s
            })
        }
        Expr::IsNull { expr, negated } => {
            let Expr::Column(col) = expr.as_ref() else {
                return None;
            };
            let st = v.stats()?.get(&stat_field(col)?)?;
            let nulls = st.nulls as f64 / v.rows;
            // IS NOT NULL also holds for a missing value.
            Some(if *negated { 1.0 - nulls } else { nulls })
        }
        Expr::IsMissing { expr, negated } => {
            let Expr::Column(col) = expr.as_ref() else {
                return None;
            };
            // Present includes null values.
            let p = match stat_field(col) {
                Some(f) => v.stats()?.get(&f)?.present as f64 / v.rows,
                None => 1.0,
            };
            Some(if *negated { p } else { 1.0 - p })
        }
        _ => None,
    }
}

/// Fraction of rows where `col` holds a non-null value.
fn present_frac(col: &ColumnRef, v: &View<'_>) -> Option<f64> {
    match col {
        ColumnRef::EventTime
        | ColumnRef::IngestTime
        | ColumnRef::Severity
        | ColumnRef::SeverityNumber
        | ColumnRef::TenantId
        | ColumnRef::SchemaVersion => Some(1.0),
        _ => {
            let st = v.stats()?.get(&stat_field(col)?)?;
            Some(st.present.saturating_sub(st.nulls) as f64 / v.rows)
        }
    }
}

fn severity_sel(op: CmpOp, lit: &Value, numeric: bool, v: &View<'_>) -> Option<f64> {
    let counts = v.sev()?;
    let keep = |code: u8| -> Option<bool> {
        if numeric {
            let x = as_f64(lit)?;
            let c = f64::from(code);
            Some(match op {
                CmpOp::Eq => c == x,
                CmpOp::Ne => c != x,
                CmpOp::Lt => c < x,
                CmpOp::Le => c <= x,
                CmpOp::Gt => c > x,
                CmpOp::Ge => c >= x,
            })
        } else {
            let want = Severity::parse(lit.as_str()?).map(Severity::as_u8);
            match op {
                CmpOp::Eq => Some(Some(code) == want),
                CmpOp::Ne => Some(Some(code) != want),
                _ => None,
            }
        }
    };
    let mut n = 0u64;
    for &(code, c) in counts {
        if keep(code)? {
            n += c;
        }
    }
    Some(n as f64 / v.rows)
}

fn cmp_sel(col: &ColumnRef, op: CmpOp, lit: &Value, v: &View<'_>, t: &TableNdv) -> Option<f64> {
    match col {
        ColumnRef::EventTime => {
            let Value::Timestamp(t) = lit else {
                return Some(0.0); // other types never compare equal or ordered
            };
            let x = *t as f64;
            if let Some(h) = v.dist().and_then(|d| d.event_time.as_ref()) {
                let inside = h.bounds.first().is_some_and(|&a| a <= x)
                    && h.bounds.last().is_some_and(|&z| x <= z);
                return match op {
                    CmpOp::Eq => Some(if inside { 1.0 / v.rows } else { 0.0 }),
                    CmpOp::Ne => Some(1.0),
                    _ => range_part(op, h.fraction_below(x, false), h.fraction_below(x, true)),
                };
            }
            // Uniform over the source's time range.
            let (lo, hi) = (v.time.0 as f64, v.time.1 as f64);
            let below = |inclusive: bool| -> f64 {
                if x < lo || (x == lo && !inclusive) {
                    0.0
                } else if x > hi || (x == hi && inclusive) {
                    1.0
                } else if hi > lo {
                    (x - lo) / (hi - lo)
                } else {
                    0.0
                }
            };
            match op {
                CmpOp::Eq => Some(if x >= lo && x <= hi {
                    1.0 / v.rows
                } else {
                    0.0
                }),
                CmpOp::Ne => Some(1.0),
                _ => range_part(op, below(false), below(true)),
            }
        }
        ColumnRef::Severity => severity_sel(op, lit, false, v),
        ColumnRef::SeverityNumber => severity_sel(op, lit, true, v),
        _ => {
            let f = stat_field(col)?;
            // Statistics that rule the predicate out are exact.
            if let Some(st) = v.stats() {
                let impossible = match op {
                    CmpOp::Eq => !st.may_match(&f, stratadb_storage::scan::StatCmp::Eq, lit),
                    CmpOp::Lt => !st.may_match(&f, stratadb_storage::scan::StatCmp::Lt, lit),
                    CmpOp::Le => !st.may_match(&f, stratadb_storage::scan::StatCmp::Le, lit),
                    CmpOp::Gt => !st.may_match(&f, stratadb_storage::scan::StatCmp::Gt, lit),
                    CmpOp::Ge => !st.may_match(&f, stratadb_storage::scan::StatCmp::Ge, lit),
                    CmpOp::Ne => false,
                };
                if impossible {
                    return Some(0.0);
                }
            }
            let fd = v.dist()?.get(&f)?;
            let rows = v.rows;
            // A value outside the common values occurs in this source only
            // with probability `share` (otherwise summing per-source
            // averages counts it once per source).
            let eq = |h: u64| {
                let share = if fd.mcv.iter().any(|x| x.0 == h) {
                    1.0
                } else {
                    t.share(&f, fd.ndv)
                };
                fd.eq_rows(h) * share
            };
            match op {
                CmpOp::Eq => Some(value_hash(lit).map_or(0.0, eq) / rows),
                CmpOp::Ne => Some(
                    value_hash(lit).map_or(0.0, |h| (fd.values as f64 - eq(h)).max(0.0)) / rows,
                ),
                _ => {
                    let (kind, x) = match lit {
                        Value::Timestamp(t) => (HistKind::Timestamps, *t as f64),
                        other => (HistKind::Numbers, as_f64(other)?),
                    };
                    let h = fd.hist.as_ref().filter(|h| h.kind == kind)?;
                    let part =
                        range_part(op, h.fraction_below(x, false), h.fraction_below(x, true))?;
                    Some(part * h.count as f64 / rows)
                }
            }
        }
    }
}

/// Estimate `plan` over `sources` (to be scanned, after pruning) and the
/// memtable windows `memory`.
pub fn estimate(
    plan: &Plan,
    sources: &[&dyn ScanSource],
    memory: &[&dyn ScanSource],
) -> CardEstimate {
    let mut est = CardEstimate::default();
    let views: Vec<View<'_>> = sources.iter().chain(memory).map(|s| View::of(*s)).collect();
    let total: f64 = views.iter().map(|v| v.rows).sum();
    est.rows_scanned = total as u64;
    let mut e = Estimator {
        table: plan
            .filter
            .as_ref()
            .map(|f| TableNdv::of(f, &views))
            .unwrap_or_default(),
        pooled: Pooled::default(),
        use_pooled: false,
    };
    match &plan.filter {
        None => {
            est.rows_matched = total;
            est.coverage = 1.0;
        }
        Some(f) => {
            let parts = conjuncts(f);
            let mut conj_sum = vec![0.0; parts.len()];
            let (mut matched, mut covered) = (0.0, 0.0);
            // Pass 1: sources with their own distributions feed the pooled
            // averages; pass 2: the rest.
            let (with, without): (Vec<&View<'_>>, Vec<&View<'_>>) =
                views.iter().partition(|v| v.dist().is_some());
            for (pass, group) in [(false, with), (true, without)] {
                e.use_pooled = pass;
                for v in group {
                    let mut leaf = 0;
                    let mut known = true;
                    let mut sels: Vec<f64> = parts
                        .iter()
                        .map(|p| e.sel(p, v, &mut leaf, &mut known))
                        .collect();
                    for (acc, s) in conj_sum.iter_mut().zip(&sels) {
                        *acc += s * v.rows;
                    }
                    matched += dampened_and(&mut sels) * v.rows;
                    if known {
                        covered += v.rows;
                    }
                }
            }
            est.rows_matched = matched;
            est.coverage = if total > 0.0 { covered / total } else { 1.0 };
            est.conjuncts = conj_sum
                .into_iter()
                .zip(&parts)
                .map(|(s, p)| {
                    if total > 0.0 {
                        s / total
                    } else {
                        default_sel(p)
                    }
                })
                .collect();
        }
    }
    est.groups = groups(plan, sources, &views, total, est.rows_matched);
    est
}

/// Estimated aggregation groups.
fn groups(
    plan: &Plan,
    sources: &[&dyn ScanSource],
    views: &[View<'_>],
    scanned: f64,
    matched: f64,
) -> Option<f64> {
    if !plan.aggregate {
        return None;
    }
    if plan.group_by.is_empty() {
        return Some(1.0);
    }
    let mut ndvs = Vec::with_capacity(plan.group_by.len());
    for k in &plan.group_by {
        ndvs.push(key_ndv(k, plan, sources, views, scanned)?);
    }
    ndvs.sort_by(|a, b| b.total_cmp(a));
    let mut d = 1.0;
    let mut exp = 1.0;
    for x in ndvs {
        d *= x.max(1.0).powf(exp);
        exp *= 0.5;
    }
    let d = d.min(scanned.max(1.0));
    Some(distinct_after_filter(d, scanned, matched).clamp(matched.min(1.0), matched.max(1.0)))
}

/// Expected distinct values among `m` rows drawn from `n` rows holding `d`
/// equally frequent distinct values: `d · (1 - (1 - m/n)^(n/d))`.
pub fn distinct_after_filter(d: f64, n: f64, m: f64) -> f64 {
    if n <= 0.0 || d <= 0.0 {
        return 0.0;
    }
    let q = (m / n).clamp(0.0, 1.0);
    d * (1.0 - (1.0 - q).powf(n / d))
}

fn key_ndv(
    k: &Expr,
    plan: &Plan,
    sources: &[&dyn ScanSource],
    views: &[View<'_>],
    scanned: f64,
) -> Option<f64> {
    match k {
        Expr::TimeBucket { width_ns, expr }
            if matches!(**expr, Expr::Column(ColumnRef::EventTime)) =>
        {
            let lo = views.iter().map(|v| v.time.0).min()?;
            let hi = views.iter().map(|v| v.time.1).max()?;
            let lo = plan.pruning.time_lo.map_or(lo, |t| t.max(lo));
            let hi = plan.pruning.time_hi.map_or(hi, |t| t.min(hi));
            let w = (*width_ns).max(1) as f64;
            Some(((hi as f64 - lo as f64) / w).floor().max(0.0) + 1.0)
        }
        Expr::Column(ColumnRef::Severity | ColumnRef::SeverityNumber) => {
            let mut codes = std::collections::BTreeSet::new();
            for v in views {
                for &(c, n) in v.sev()? {
                    if n > 0 {
                        codes.insert(c);
                    }
                }
            }
            Some(codes.len() as f64)
        }
        Expr::Column(ColumnRef::EventTime) => Some(scanned),
        Expr::Column(c) => {
            let f = stat_field(c)?;
            let mut hll = Hll::default();
            let (mut any, mut single, mut n_with) = (false, 0u64, 0usize);
            let mut missing = false;
            for s in sources {
                let Some(d) = s.distributions() else {
                    continue;
                };
                let rows = d.rows;
                match d.get(&f) {
                    Some(fd) => {
                        hll.merge(&fd.hll);
                        any = true;
                        single = fd.ndv;
                        n_with += 1;
                        if fd.values < rows {
                            missing = true; // null/missing values form a group
                        }
                    }
                    None => missing = true,
                }
            }
            if !any {
                return None;
            }
            let ndv = if n_with == 1 {
                single as f64
            } else {
                hll.estimate()
            };
            Some(ndv + f64::from(u8::from(missing)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

    use super::*;

    #[test]
    fn backoff_dampens_later_conjuncts() {
        assert_eq!(dampened_and(&mut []), 1.0);
        assert_eq!(dampened_and(&mut [0.1]), 0.1);
        let s = dampened_and(&mut [0.5, 0.1, 0.01]);
        let want = 0.01 * 0.1f64.sqrt() * 0.5f64.powf(0.25);
        assert!((s - want).abs() < 1e-12);
        // Never below the independent product, never above the minimum.
        assert!((0.5 * 0.1 * 0.01..=0.01).contains(&s));
    }

    #[test]
    fn distinct_after_filter_limits() {
        assert_eq!(distinct_after_filter(100.0, 1000.0, 1000.0), 100.0);
        assert_eq!(distinct_after_filter(100.0, 1000.0, 0.0), 0.0);
        let half = distinct_after_filter(100.0, 1000.0, 500.0);
        assert!(half > 99.0 && half < 100.0, "{half}"); // 10 rows per value
        let unique = distinct_after_filter(1000.0, 1000.0, 10.0);
        assert!((unique - 10.0).abs() < 0.1, "{unique}");
    }
}
