//! Late materialization: a source is read in stages instead of all at once.
//!
//! 1. The columns of the filter, cheapest conjuncts first; each stage only
//!    looks at the rows the previous ones left.
//! 2. `ORDER BY ... LIMIT k`: the first sort key, which rules out the rows
//!    that cannot be among the first `k`.
//! 3. Everything else, for the rows that are left. A source with none left
//!    is not read any further.
//!
//! Storage is told which rows a stage needs (`ReadHint`) and steps over
//! the others. Results, errors and row counts equal those of reading every
//! column first, which `QueryOptions::enable_late_materialization = false`
//! does.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::sync::Arc;

use stratadb_common::{Error, Result, TenantId};
use stratadb_schema::column::{ColumnData, ColumnId, Scope};
use stratadb_schema::{Severity, Value};
use stratadb_storage::scan::{ColumnRequest, ScanSource};

use super::{Batch, Ctx, QueryOptions, SortSource};
use crate::ast::{ColumnRef, Expr};
use crate::eval::{self, Datum, Truth};
use crate::plan::{column_id, OutputSource, Plan};
use crate::vector::{Filter, CHUNK};

/// What a fetch needs of one attribute scope.
#[derive(Debug, Clone, Default)]
struct ScopeNeeds {
    keys: BTreeSet<String>,
    /// Keys needed only in encoded form.
    raw: BTreeSet<String>,
    whole: bool,
}

impl ScopeNeeds {
    fn missing_from(&self, have: &Self) -> Self {
        if have.whole {
            return Self::default();
        }
        let keys: BTreeSet<String> = self.keys.difference(&have.keys).cloned().collect();
        Self {
            raw: self.raw.intersection(&keys).cloned().collect(),
            keys,
            whole: self.whole,
        }
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty() && !self.whole
    }
}

/// The columns and attribute keys one stage reads.
#[derive(Debug, Clone, Default)]
struct Fetch {
    columns: BTreeSet<ColumnId>,
    attributes: ScopeNeeds,
    resource: ScopeNeeds,
}

impl Fetch {
    /// Everything `e` refers to.
    fn add(&mut self, e: &Expr) {
        e.walk(&mut |x| {
            let Expr::Column(c) = x else { return };
            self.columns.extend(column_id(c));
            match c {
                ColumnRef::Attr(k) | ColumnRef::Field(k, _) => {
                    self.attributes.keys.insert(k.clone());
                }
                ColumnRef::Resource(k) => {
                    self.resource.keys.insert(k.clone());
                }
                ColumnRef::Attributes => self.attributes.whole = true,
                ColumnRef::ResourceAttributes => self.resource.whole = true,
                _ => {}
            }
        });
    }

    /// Everything the plan refers to.
    fn of_plan(plan: &Plan, paged: bool) -> Self {
        let mut columns = plan.columns.clone();
        if paged {
            columns.extend([ColumnId::Seq, ColumnId::Idx]);
        }
        Self {
            columns,
            attributes: ScopeNeeds {
                keys: plan.attr_keys.clone(),
                raw: plan.raw_group_attr_keys.clone(),
                whole: plan.whole_attributes,
            },
            resource: ScopeNeeds {
                keys: plan.resource_keys.clone(),
                raw: plan.raw_group_resource_keys.clone(),
                whole: plan.whole_resource,
            },
        }
    }

    /// The part of `self` not in `have`.
    fn missing_from(&self, have: &Self) -> Self {
        let attributes = self.attributes.missing_from(&have.attributes);
        let resource = self.resource.missing_from(&have.resource);
        let columns = self
            .columns
            .iter()
            .copied()
            .filter(|c| match c {
                ColumnId::Attributes => !attributes.is_empty(),
                ColumnId::ResourceAttributes => !resource.is_empty(),
                c => !have.columns.contains(c),
            })
            .collect();
        Self {
            columns,
            attributes,
            resource,
        }
    }

    fn merge(&mut self, o: &Self) {
        self.columns.extend(&o.columns);
        for (a, b) in [
            (&mut self.attributes, &o.attributes),
            (&mut self.resource, &o.resource),
        ] {
            a.keys.extend(b.keys.iter().cloned());
            a.whole |= b.whole;
        }
    }

    /// `built`: the keys are the columns of a built system table.
    fn describe(&self, built: bool) -> String {
        let scope = |id: ColumnId, n: &ScopeNeeds| {
            if built {
                return n.keys.iter().cloned().collect::<Vec<_>>().join(", ");
            }
            if n.whole {
                return id.name().to_owned();
            }
            let keys: Vec<String> = n
                .keys
                .iter()
                .map(|k| format!("{}['{k}']", id.name()))
                .collect();
            keys.join(", ")
        };
        let cols: Vec<String> = self
            .columns
            .iter()
            .map(|c| match c {
                ColumnId::Attributes => scope(*c, &self.attributes),
                ColumnId::ResourceAttributes => scope(*c, &self.resource),
                c => c.name().to_owned(),
            })
            .collect();
        format!("[{}]", cols.join(", "))
    }
}

/// The first sort key, when it is a stored column.
#[derive(Debug, Clone)]
enum TopKey {
    Column(ColumnRef, bool),
    /// Commit order (pagination without `ORDER BY`).
    Seq,
}

/// What a stage does with the columns it read.
#[derive(Debug, Clone)]
enum Step {
    /// Keep the rows these conjuncts (positions in the written filter)
    /// accept.
    Filter(Expr, Vec<usize>),
    /// Drop rows that `k` others sort before by the first key alone.
    TopK(TopKey),
    /// Hand the rows left to the query's operators.
    Rest,
}

#[derive(Debug, Clone)]
struct Stage {
    fetch: Fetch,
    step: Step,
}

/// How a query reads its sources in stages.
#[derive(Debug, Clone)]
pub(super) struct Stages {
    stages: Arc<Vec<Stage>>,
    /// The vectorized form of each `Step::Filter`, per worker (adaptive).
    filters: Vec<Option<Filter>>,
    /// Conjuncts of the whole filter.
    conjuncts: usize,
    /// An unsorted `LIMIT`: the scan stops at the rows it still needs.
    limited: bool,
}

/// How costly reading a column is: fixed-width and dictionary columns, then
/// ids and attribute keys, then bodies and whole maps.
fn cost_class(e: &Expr) -> u8 {
    let mut class = 0;
    e.walk(&mut |x| {
        if let Expr::Column(c) = x {
            class = class.max(match c {
                ColumnRef::Body | ColumnRef::Attributes | ColumnRef::ResourceAttributes => 2,
                ColumnRef::TraceId
                | ColumnRef::SpanId
                | ColumnRef::EventId
                | ColumnRef::Attr(_)
                | ColumnRef::Resource(_) => 1,
                _ => 0,
            });
        }
    });
    class
}

fn conjuncts<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match e {
        Expr::And(v) => v.iter().for_each(|x| conjuncts(x, out)),
        other => out.push(other),
    }
}

impl Stages {
    /// The stages of `plan`, or `None` when it would be read in one go
    /// anyway: every column is needed for every row, or decides the rows.
    pub(super) fn of(
        plan: &Plan,
        opts: &QueryOptions,
        paged: bool,
        keep: Option<usize>,
    ) -> Option<Self> {
        if !opts.enable_late_materialization {
            return None;
        }
        let sorted = !plan.order.is_empty() || paged;
        let limited = !plan.aggregate && !sorted && keep.is_some();
        let mut have = Fetch::default();
        let mut stages: Vec<Stage> = Vec::new();
        let mut push = |mut fetch: Fetch, step: Step| {
            fetch = fetch.missing_from(&have);
            have.merge(&fetch);
            stages.push(Stage { fetch, step });
        };
        let mut parts = Vec::new();
        if let Some(f) = &plan.filter {
            conjuncts(f, &mut parts);
        }
        for class in 0..=2u8 {
            // A `LIMIT` stops at the row that completes it, so the filter
            // is decided in one stage.
            let of_class: Vec<usize> = (0..parts.len())
                .filter(|i| match limited {
                    true => class == 0,
                    false => cost_class(parts[*i]) == class,
                })
                .collect();
            let expr = of_class.iter().map(|i| parts[*i].clone()).reduce(Expr::and);
            if let Some(expr) = expr {
                let mut fetch = Fetch::default();
                fetch.add(&expr);
                push(fetch, Step::Filter(expr, of_class));
            }
        }
        let bounded =
            opts.enable_topk_bound && !plan.aggregate && sorted && keep.is_some_and(|k| k > 0);
        if let Some(key) = bounded.then(|| top_key(plan)).flatten() {
            let mut fetch = Fetch::default();
            match &key {
                TopKey::Column(c, _) => fetch.add(&Expr::Column(c.clone())),
                TopKey::Seq => {
                    fetch.columns.insert(ColumnId::Seq);
                }
            }
            push(fetch, Step::TopK(key));
        }
        let decided = stages.len();
        let mut have = Fetch::default();
        stages.iter().for_each(|s| have.merge(&s.fetch));
        let rest = Fetch::of_plan(plan, paged).missing_from(&have);
        if !rest.columns.is_empty() {
            stages.push(Stage {
                fetch: rest,
                step: Step::Rest,
            });
        }
        let top = stages.iter().any(|s| matches!(s.step, Step::TopK(_)));
        if stages.len() < 2 && !top && !(limited && decided == 0) {
            return None;
        }
        if paged {
            // Rows committed after the first page are invisible: the first
            // stage judges that too.
            let first = stages.first_mut()?;
            first.fetch.columns.insert(ColumnId::Seq);
        }
        let filters = stages
            .iter()
            .map(|s| match &s.step {
                Step::Filter(e, _) if opts.enable_vectorized => Some(Filter::new(e)),
                _ => None,
            })
            .collect();
        Some(Self {
            stages: Arc::new(stages),
            filters,
            conjuncts: parts.len(),
            limited,
        })
    }

    /// Seed the filters with the estimated kept fraction of each conjunct
    /// (see [`Filter::set_priors`]).
    pub(super) fn set_priors(&mut self, kept: &[f64]) {
        if kept.len() != self.conjuncts {
            return;
        }
        for (s, f) in self.stages.iter().zip(&mut self.filters) {
            if let (Step::Filter(_, parts), Some(f)) = (&s.step, f) {
                let kept: Vec<f64> = parts.iter().map(|i| kept[*i]).collect();
                f.set_priors(&kept);
            }
        }
    }

    pub(super) fn reorders(&self) -> u64 {
        self.filters.iter().flatten().map(Filter::reorders).sum()
    }

    /// For `EXPLAIN`: what is read, in order.
    pub(super) fn describe(&self, built: bool) -> String {
        let mut out = String::new();
        for s in self.stages.iter().filter(|s| !s.fetch.columns.is_empty()) {
            if !out.is_empty() {
                out.push_str(", then for the rows left ");
            }
            out.push_str(&s.fetch.describe(built));
            out.push_str(match &s.step {
                Step::Filter(..) => " (filter)",
                Step::TopK(_) => " (top-k)",
                Step::Rest => "",
            });
        }
        out
    }
}

/// The first `ORDER BY` key when it is a column whose values can be compared
/// in place.
fn top_key(plan: &Plan) -> Option<TopKey> {
    let Some((src, desc)) = plan.order.first() else {
        return Some(TopKey::Seq);
    };
    let e = match src {
        SortSource::Hidden(e) => e,
        SortSource::Output(i) => match plan.outputs.get(*i)? {
            OutputSource::Row(e) => e,
            _ => return None,
        },
    };
    match e {
        Expr::Column(
            ColumnRef::TenantId | ColumnRef::Attributes | ColumnRef::ResourceAttributes,
        ) => None,
        Expr::Column(c) => Some(TopKey::Column(c.clone(), *desc)),
        _ => None,
    }
}

/// Rows of a [`keep_top`] pass: which are left, and how many were dropped
/// because `k` rows sort strictly before them.
struct Top {
    rows: Vec<u32>,
    dropped: u64,
}

/// Reduces `rows` (ascending) to those that can be among the first `k` by
/// `cmp` over their first sort key. Rows tied with the `k`-th stay: later
/// keys decide.
///
/// `bound`: rows strictly after it are out already. `after`: the previous
/// page's last row; rows strictly before it were returned already, and rows
/// tied with it may have been, so they are kept without being counted.
fn keep_top<K: Copy>(
    rows: Vec<u32>,
    k: usize,
    backwards: bool,
    key: impl Fn(usize) -> K,
    cmp: impl Fn(K, K) -> Ordering,
    bound: Option<K>,
    after: Option<K>,
) -> Top {
    let total = rows.len();
    let mut returned = 0u64;
    let mut limit = bound;
    let mut best: Vec<K> = Vec::with_capacity(k.saturating_mul(2).min(total));
    let mut left: Vec<u32> = Vec::new();
    let mut visit = |row: u32| {
        let x = key(row as usize);
        let counted = match after.map(|a| cmp(x, a)) {
            Some(Ordering::Less) => {
                returned += 1;
                return;
            }
            Some(Ordering::Equal) => false,
            Some(Ordering::Greater) | None => true,
        };
        if limit.is_some_and(|l| cmp(x, l).is_gt()) {
            return;
        }
        left.push(row);
        if counted {
            best.push(x);
            if best.len() >= k.saturating_mul(2) {
                let (_, kth, _) = best.select_nth_unstable_by(k - 1, |a, b| cmp(*a, *b));
                limit = Some(*kth);
                best.truncate(k);
            }
        }
    };
    if backwards {
        rows.iter().rev().for_each(|r| visit(*r));
    } else {
        rows.iter().for_each(|r| visit(*r));
    }
    if best.len() >= k {
        let (_, kth, _) = best.select_nth_unstable_by(k - 1, |a, b| cmp(*a, *b));
        limit = Some(*kth);
    }
    if let Some(l) = limit {
        left.retain(|r| cmp(key(*r as usize), l).is_le());
    }
    if backwards {
        left.reverse();
    }
    Top {
        dropped: total as u64 - returned - left.len() as u64,
        rows: left,
    }
}

/// `sort_cmp` between strings or missing values.
fn cmp_strs(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.cmp(y),
        (None, None) => Ordering::Equal,
        (None, _) => Ordering::Greater,
        (_, None) => Ordering::Less,
    }
}

impl Ctx<'_> {
    /// Read and process `src` in stages.
    pub(super) fn scan_late(
        &mut self,
        src: &dyn ScanSource,
        tenant: &TenantId,
        projection: bool,
        late: &mut Stages,
    ) -> Result<()> {
        let n = usize::try_from(src.rows())
            .map_err(|_| Error::internal("source row count exceeds usize"))?;
        let mut b = Batch::empty(n, tenant);
        // The rows left; `None` until some stage has judged them.
        let mut sel: Option<Vec<u32>> = None;
        self.batch_mem = 4 * n as u64;
        let decides = |s: &Stage| !matches!(s.step, Step::Rest);
        if late.limited && !late.stages.first().is_some_and(decides) {
            // No filter: the next rows are the ones wanted.
            self.check_budget()?;
            let want = self.rows_wanted().min(n);
            self.stats.rows_scanned += want as u64;
            self.stats.early_stop |= want < n;
            sel = Some((0..want as u32).collect());
        }
        let stages = Arc::clone(&late.stages);
        for (stage, vf) in stages.iter().zip(&mut late.filters) {
            if sel.as_ref().is_some_and(Vec::is_empty) {
                return Ok(());
            }
            self.fetch(src, projection, &stage.fetch, sel.as_deref(), &mut b)?;
            match &stage.step {
                Step::Filter(e, _) => {
                    let mut judge = |b: &Batch<'_>, rows: &[usize], base: usize, len: usize| {
                        eval_rows(vf.as_mut(), e, b, rows, base, len)
                    };
                    sel = Some(match sel {
                        None => self.first_rows(&b, late.limited, Some(&mut judge))?,
                        Some(rows) => self.filter_rows(&b, rows, &mut judge)?,
                    });
                }
                Step::TopK(key) => {
                    let rows = match sel {
                        None => self.first_rows(&b, false, None)?,
                        Some(rows) => rows,
                    };
                    sel = Some(self.top_rows(&b, rows, key)?);
                }
                Step::Rest => {}
            }
        }
        let sel = sel.ok_or_else(|| Error::internal("staged scan judged no rows"))?;
        self.stats.rows_materialized += sel.len() as u64;
        self.take_maps(&mut b, sel.len());
        self.process(&b, Some(&sel))
    }

    /// Rows an unsorted `LIMIT` still needs.
    fn rows_wanted(&self) -> usize {
        self.keep
            .unwrap_or(usize::MAX)
            .saturating_sub(self.rows.len() + self.stats.rows_streamed as usize)
    }

    /// Read what `f` asks for and the batch does not hold yet, for the rows
    /// in `sel`, reserving its estimated memory first.
    fn fetch(
        &mut self,
        src: &dyn ScanSource,
        projection: bool,
        f: &Fetch,
        sel: Option<&[u32]>,
        b: &mut Batch<'_>,
    ) -> Result<()> {
        // A source may have returned whole maps where keys were asked for.
        let columns: Vec<ColumnId> = f
            .columns
            .iter()
            .copied()
            .filter(|c| b.cols.get(*c).is_none() && b.text.cols.get(*c).is_none())
            .collect();
        if columns.is_empty() {
            return Ok(());
        }
        let req = ColumnRequest {
            columns: &columns,
            attr_keys: &f.attributes.keys,
            whole_attributes: f.attributes.whole,
            resource_keys: &f.resource.keys,
            whole_resource: f.resource.whole,
            raw_attr_keys: &f.attributes.raw,
            raw_resource_keys: &f.resource.raw,
            projection,
        };
        self.read_into(src, &req, sel, b)
    }

    /// The first judgement of a source's rows, counting them as scanned:
    /// those visible to the page that `judge` accepts. With `limited`, stops
    /// where a row-at-a-time scan would have stopped.
    fn first_rows(
        &mut self,
        b: &Batch<'_>,
        limited: bool,
        mut judge: Option<&mut Judge<'_>>,
    ) -> Result<Vec<u32>> {
        let as_of = match &self.page {
            Some(p) => match b.col(ColumnId::Seq)? {
                ColumnData::Ints(seq) => Some((Arc::clone(seq), p.as_of)),
                _ => return Err(Error::internal("expected int identity columns")),
            },
            None => None,
        };
        let want = if limited {
            self.rows_wanted()
        } else {
            usize::MAX
        };
        let mut out: Vec<u32> = Vec::new();
        let mut rows: Vec<usize> = Vec::with_capacity(CHUNK);
        let mut start = 0;
        while start < b.len {
            let end = (start + CHUNK).min(b.len);
            self.check_budget()?;
            if out.len() >= want {
                self.stats.early_stop = true;
                break;
            }
            rows.clear();
            match &as_of {
                Some((seq, as_of)) => {
                    for i in start..end {
                        let seq =
                            u64::try_from(seq[i]).map_err(|_| Error::internal("negative seq"))?;
                        // Later rows were committed after the first page.
                        if seq <= *as_of {
                            rows.push(i);
                        }
                    }
                }
                None => rows.extend(start..end),
            }
            match &mut judge {
                Some(judge) => {
                    let truth = judge(b, &rows, start, end - start)?;
                    if as_of.is_none() {
                        crate::kernels::push_true(&truth, start, &mut out);
                    } else {
                        out.extend(
                            rows.iter()
                                .filter(|i| truth[**i - start] == Some(true))
                                .map(|i| *i as u32),
                        );
                    }
                }
                None => out.extend(rows.iter().map(|i| *i as u32)),
            }
            let mut scanned_to = end;
            if out.len() > want {
                scanned_to = out[want] as usize;
                out.truncate(want);
                self.stats.early_stop = true;
            }
            self.stats.rows_scanned += (scanned_to - start) as u64;
            if scanned_to < end {
                break;
            }
            start = end;
        }
        Ok(out)
    }

    /// The rows of `rows` that `judge` accepts.
    fn filter_rows(
        &mut self,
        b: &Batch<'_>,
        mut rows: Vec<u32>,
        judge: &mut Judge<'_>,
    ) -> Result<Vec<u32>> {
        let mut window: Vec<usize> = Vec::with_capacity(CHUNK);
        let (mut kept, mut at) = (0, 0);
        while at < rows.len() {
            self.check_budget()?;
            let base = rows[at] as usize;
            let len = rows[at..].partition_point(|r| (*r as usize) < base + CHUNK);
            window.clear();
            window.extend(rows[at..at + len].iter().map(|r| *r as usize));
            let truth = judge(b, &window, base, CHUNK)?;
            for i in &window {
                if truth[*i - base] == Some(true) {
                    rows[kept] = *i as u32;
                    kept += 1;
                }
            }
            at += len;
        }
        rows.truncate(kept);
        Ok(rows)
    }

    /// The rows of `rows` that can be among the first `k` in sort order,
    /// judged by the first key ([`keep_top`]).
    fn top_rows(&mut self, b: &Batch<'_>, rows: Vec<u32>, key: &TopKey) -> Result<Vec<u32>> {
        let Some(k) = self.keep.filter(|k| *k > 0) else {
            return Ok(rows);
        };
        self.check_budget()?;
        self.refresh_bound();
        let bound = self.bound.clone();
        let after = self.page.as_ref().and_then(|p| p.after.clone());
        // The keys and the row numbers [`keep_top`] collects.
        let held = (2 * k.min(rows.len()) * std::mem::size_of::<Option<&str>>()
            + rows.len() * std::mem::size_of::<u32>()) as u64;
        self.batch_mem += held;
        self.reserve_batch()?;
        let total = rows.len() as u64;
        let top = match key {
            TopKey::Seq => {
                let ColumnData::Ints(v) = b.col(ColumnId::Seq)? else {
                    return Err(Error::internal("expected int identity columns"));
                };
                let seq = |s: u64| i64::try_from(s).ok();
                let bound = bound.and_then(|b| seq(b.1 .0));
                let after = after.and_then(|a| seq(a.1 .0));
                keep_top(rows, k, false, |i| v[i], |a, b| a.cmp(&b), bound, after)
            }
            TopKey::Column(c, desc) => {
                let by = TopBy {
                    k,
                    desc: *desc,
                    bound: bound.as_ref().and_then(|b| b.0.first()),
                    after: after.as_ref().and_then(|a| a.0.first()),
                };
                by.column(b, rows, c)?
            }
        };
        self.batch_mem -= held;
        // Matched, but never built: `process` counts the others.
        self.stats.rows_matched += total - top.rows.len() as u64;
        self.stats.topk_rows_skipped += top.dropped;
        Ok(top.rows)
    }
}

/// Truth of a stage's conjuncts for `rows` of a batch, indexed from `base`.
type Judge<'j> = dyn FnMut(&Batch<'_>, &[usize], usize, usize) -> Result<Vec<Truth>> + 'j;

fn eval_rows(
    vf: Option<&mut Filter>,
    e: &Expr,
    b: &Batch<'_>,
    rows: &[usize],
    base: usize,
    len: usize,
) -> Result<Vec<Truth>> {
    if let Some(vf) = vf {
        return vf.eval_rows(b, rows, base, len);
    }
    let mut out = vec![None; len];
    for i in rows {
        out[*i - base] = super::eval_truth(e, b, *i)?;
    }
    Ok(out)
}

/// How [`keep_top`] is to order one column's values.
///
/// The bound and the cursor can come from sources that hold values of other
/// types. Without a comparable bound fewer rows are dropped, never a wrong
/// one; without a comparable cursor it is unknown which rows count, so none
/// is dropped.
struct TopBy<'v> {
    k: usize,
    desc: bool,
    bound: Option<&'v Datum>,
    after: Option<&'v Datum>,
}

impl<'v> TopBy<'v> {
    fn run<K: Copy>(
        &self,
        rows: Vec<u32>,
        key: impl Fn(usize) -> K,
        cmp: impl Fn(K, K) -> Ordering,
        of: impl Fn(&'v Datum) -> Option<K>,
    ) -> Top {
        let (bound, after) = (self.bound.and_then(&of), self.after.and_then(&of));
        if self.after.is_some() && after.is_none() {
            return Top { rows, dropped: 0 };
        }
        // Segments are in time order: the newest rows of one come last.
        let backwards = self.desc;
        let dir = |a: K, b: K| {
            let o = cmp(a, b);
            if self.desc {
                o.reverse()
            } else {
                o
            }
        };
        keep_top(rows, self.k, backwards, key, dir, bound, after)
    }

    fn ints(&self, rows: Vec<u32>, key: impl Fn(usize) -> i64) -> Top {
        self.run(
            rows,
            key,
            |a, b| a.cmp(&b),
            |d| match d {
                Some(Value::Timestamp(t) | Value::Int(t)) => Some(*t),
                _ => None,
            },
        )
    }

    fn strs(&self, rows: Vec<u32>, key: impl Fn(usize) -> Option<&'v str>) -> Top {
        self.run(rows, key, cmp_strs, |d| match d {
            Some(Value::String(s)) => Some(Some(s.as_str())),
            None => Some(None),
            _ => None,
        })
    }

    fn values(&self, rows: Vec<u32>, key: impl Fn(usize) -> Option<&'v Value>) -> Top {
        self.run(rows, key, eval::sort_cmp_vals, |d| Some(d.as_ref()))
    }

    /// Over column `c` of `b`, as `ORDER BY` compares it.
    fn column(&self, b: &'v Batch<'_>, rows: Vec<u32>, c: &ColumnRef) -> Result<Top> {
        let id = column_id(c).ok_or_else(|| Error::internal("sort key is not a column"))?;
        let scope = match c {
            ColumnRef::Attr(key) | ColumnRef::Field(key, _) => Some((Scope::Attributes, key)),
            ColumnRef::Resource(key) => Some((Scope::Resource, key)),
            _ => None,
        };
        if let Some((scope, key)) = scope {
            if let Some(t) = b.text.keys.get(scope, key) {
                return Ok(self.strs(rows, |i| t.get(i)));
            }
            if let Some(v) = b.shredded.get(scope, key) {
                return Ok(self.values(rows, |i| v[i].as_ref()));
            }
            return match b.col(id)? {
                ColumnData::Maps(m) => {
                    Ok(self.values(rows, |i| crate::kernels::attribute(&m[i], key)))
                }
                _ => Err(Error::internal("expected map column")),
            };
        }
        if let Some(t) = b.text.cols.get(id) {
            return Ok(self.strs(rows, |i| t.get(i)));
        }
        Ok(match b.col(id)? {
            ColumnData::Ints(v) => self.ints(rows, |i| v[i]),
            ColumnData::U8s(v) if *c == ColumnRef::SeverityNumber => {
                self.ints(rows, |i| i64::from(v[i]))
            }
            ColumnData::U8s(v) => self.strs(rows, |i| {
                Some(Severity::from_u8(v[i]).unwrap_or_default().as_str())
            }),
            ColumnData::Strs(v) => self.strs(rows, |i| v.get(i)),
            ColumnData::Values(v) => self.values(rows, |i| v[i].as_ref()),
            ColumnData::Maps(_) => return Err(Error::internal("sort key is a map")),
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// [`keep_top`] keeps exactly the rows not before the cursor, not
        /// after the bound and not after the `k`-th row after the cursor.
        #[test]
        fn keep_top_equals_sorting(
            keys in prop::collection::vec(0i64..12, 0..60),
            skipped in prop::collection::vec(any::<bool>(), 60),
            k in 1usize..20,
            backwards in any::<bool>(),
            bound in prop::option::of(0i64..12),
            after in prop::option::of(0i64..12),
        ) {
            let rows: Vec<u32> = (0..keys.len() as u32).filter(|i| !skipped[*i as usize]).collect();
            let key = |r: &u32| keys[*r as usize];
            let mut next: Vec<i64> = rows.iter().map(key).collect();
            next.retain(|x| after.is_none_or(|a| *x > a));
            next.sort_unstable();
            let limit = [next.get(k - 1).copied(), bound].into_iter().flatten().min();
            let past = |x: i64| limit.is_some_and(|l| x > l);
            let want: Vec<u32> = rows
                .iter()
                .copied()
                .filter(|r| after.is_none_or(|a| key(r) >= a) && !past(key(r)))
                .collect();
            let dropped = rows
                .iter()
                .filter(|r| after.is_none_or(|a| key(r) >= a) && past(key(r)))
                .count();
            let top = keep_top(rows, k, backwards, |i| keys[i], |a, b| a.cmp(&b), bound, after);
            prop_assert_eq!(top.rows, want);
            prop_assert_eq!(top.dropped, dropped as u64);
        }
    }
}
