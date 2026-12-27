//! Executing the aggregates that hold values: `count(DISTINCT x)`
//! (ADR-0064) and `approx_top_k(x, k)` (ADR-0065).
//!
//! Their states can be large, so an insert reserves memory before it
//! allocates, and per-segment states are merged a few segments at a time.

use std::fmt::Write as _;
use std::sync::Arc;

use stratadb_common::{Error, Result, TenantId};
use stratadb_schema::column::ColumnId;
use stratadb_storage::scan::ScanSource;

use super::{eval_expr, memory_error, AggState, Batch, Ctx, Fold, Partial, QueryStats, SortSource};
use crate::args::{ArgRef, ArgSrc};
use crate::ast::{AggFunc, Expr, Slot};
use crate::groups::GroupTable;
use crate::plan::{OutputSource, Plan};
use crate::pool::ScanPool;
use crate::values::{Key, Room};

/// Segments scanned per worker before their states are merged. A state per
/// segment can hold every different value, so many waiting states would hold
/// the same values many times over.
const WAVE_SEGMENTS_PER_WORKER: usize = 4;

fn is_top_k(f: &AggFunc) -> bool {
    matches!(f, AggFunc::ApproxTopK(_))
}

pub(super) fn holds_values(f: &AggFunc) -> bool {
    *f == AggFunc::CountDistinct || is_top_k(f)
}

/// Whether segments are read by [`scan_waves`]. `parallel`: they would be
/// aggregated as per-segment partials anyway. `approx_top_k` always is: past
/// its exact range the result depends on how partials are cut, which must not
/// depend on the workers or the partial cache.
pub(super) fn in_waves(plan: &Plan, parallel: bool) -> bool {
    plan.aggregates
        .iter()
        .any(|(f, _)| is_top_k(f) || (parallel && *f == AggFunc::CountDistinct))
}

/// Aggregate one partial per segment and merge them in segment order, a wave
/// of segments at a time. How the segments are cut into waves changes no
/// result: every partial is merged into what precedes it.
pub(super) fn scan_waves(
    ctx: &mut Ctx<'_>,
    segs: &[&Arc<dyn ScanSource>],
    needed: &[ColumnId],
    tenant: &TenantId,
    workers: usize,
    pool: &ScanPool,
) -> Result<()> {
    let wave = if workers > 1 {
        workers.saturating_mul(WAVE_SEGMENTS_PER_WORKER)
    } else {
        1
    };
    let (mut most_workers, mut queued) = (1, 0);
    for segs in segs.chunks(wave) {
        super::scan_parallel(ctx, segs, needed, tenant, workers, pool, None)?;
        most_workers = most_workers.max(ctx.stats.scan_workers);
        queued += ctx.stats.scan_tasks_queued;
    }
    ctx.stats.scan_workers = most_workers;
    ctx.stats.scan_tasks_queued = queued;
    Ok(())
}

impl AggState {
    /// Fold one value into a state that holds values. Returns the heap growth
    /// and a mark with which [`AggState::repeat`] counts the value again.
    pub(super) fn hold(&mut self, a: &ArgRef<'_>, room: &mut Room<'_>) -> Result<(usize, u64)> {
        match Key::of_arg(a) {
            Some(key) => self.hold_key(key, key.hash(), room),
            // Null, NaN, lists and maps are not counted.
            None => Ok((0, 0)),
        }
    }

    #[inline]
    fn hold_key(&mut self, key: Key<'_>, hash: u64, room: &mut Room<'_>) -> Result<(usize, u64)> {
        match self {
            AggState::Values(s) => Ok((s.insert(key, hash, room)?, 0)),
            AggState::TopK(s) => s.insert(key, hash, room),
            _ => Err(Error::internal("not a state that holds values")),
        }
    }

    /// Fold the value of `mark` in again; `false` when it must be looked up.
    #[inline]
    fn repeat(&mut self, mark: u64) -> bool {
        match self {
            AggState::Values(_) => true,
            AggState::TopK(s) => s.repeat(mark),
            _ => false,
        }
    }
}

impl Fold<'_> {
    /// [`Fold::each`] for the states that hold values. `room(n)` is asked
    /// before `n` bytes, counted from the start of the fold, are held.
    pub(super) fn hold(
        self,
        b: &Batch<'_>,
        mut src: Option<&mut ArgSrc<'_>>,
        arg: &Expr,
        room: &mut Room<'_>,
    ) -> (usize, Option<(usize, Error)>) {
        let mut grown = 0;
        for (n, &(i, g)) in self.rows.iter().enumerate() {
            let st = &mut self.groups.states_mut(g as usize)[self.j];
            let i = i as usize;
            let mut room = |n: usize| room(grown + n);
            let r = match &mut src {
                Some(ArgSrc::Dict {
                    dict, codes, seen, ..
                }) => {
                    let c = codes[i];
                    if c == 0 || seen.mark(g, c).is_some_and(|m| st.repeat(m)) {
                        continue;
                    }
                    match dict.get(c as usize - 1) {
                        Some(s) => {
                            let r = st.hold_key(Key::Str(s), seen.hash(c, s), &mut room);
                            if let Ok((_, mark)) = &r {
                                seen.set_mark(g, c, *mark);
                            }
                            r
                        }
                        None => Err(Error::internal("dictionary code out of range")),
                    }
                }
                Some(src) => src.get(b, i).and_then(|a| st.hold(&a, &mut room)),
                None => {
                    eval_expr(arg, b, i).and_then(|d| st.hold(&ArgRef::from_datum(d), &mut room))
                }
            };
            match r {
                Ok((x, _)) => grown += x,
                Err(e) => return (grown, Some((n, e))),
            }
        }
        (grown, None)
    }
}

/// Reserve the lists `approx_top_k` returns, which are far larger than a
/// number, before they are built for the groups `of`: as sort keys, and as
/// `outputs` when those are built too.
pub(super) fn reserve_lists(
    ctx: &mut Ctx<'_>,
    groups: &GroupTable<AggState>,
    of: impl Iterator<Item = usize>,
    outputs: bool,
) -> Result<()> {
    let lists = lists(ctx.plan, outputs);
    if lists.is_empty() {
        return Ok(());
    }
    let bytes = of
        .map(|g| list_bytes(&lists, groups.group(g).1))
        .fold(0, usize::saturating_add);
    ctx.mem = ctx.mem.saturating_add(bytes);
    ctx.acct
        .set_usage(ctx.mem as u64)
        .map_err(|e| memory_error(ctx.opts, e))
}

/// The aggregates that give a group's row a list, one entry per list it holds:
/// as sort keys, and as `outputs` when those are built too.
pub(super) fn lists(plan: &Plan, outputs: bool) -> Vec<usize> {
    let sorted = plan.order.iter().filter_map(|(s, _)| match s {
        SortSource::Output(j) => plan.outputs.get(*j),
        SortSource::Hidden(_) => None,
    });
    let built = if outputs { &plan.outputs[..] } else { &[] };
    built
        .iter()
        .chain(sorted)
        .filter_map(|o| match o {
            OutputSource::Agg(i) if is_top_k(&plan.aggregates[*i].0) => Some(*i),
            _ => None,
        })
        .collect()
}

/// Upper bound of the lists `HAVING` builds: those of one group at a time.
pub(super) fn having_bytes(plan: &Plan, groups: &GroupTable<AggState>) -> usize {
    let mut lists = std::collections::BTreeSet::new();
    plan.having.iter().for_each(|h| {
        h.walk(&mut |e| match e {
            Expr::Computed {
                from: Slot::Agg(i), ..
            } if is_top_k(&plan.aggregates[*i].0) => {
                lists.insert(*i);
            }
            _ => {}
        });
    });
    if lists.is_empty() {
        return 0;
    }
    let lists: Vec<usize> = lists.into_iter().collect();
    let of = |g| list_bytes(&lists, groups.group(g).1);
    (0..groups.len()).map(of).max().unwrap_or(0)
}

/// Upper bound of the bytes of a group's `lists`.
pub(super) fn list_bytes(lists: &[usize], states: &[AggState]) -> usize {
    let bytes = |i: &usize| match &states[*i] {
        AggState::TopK(s) => s.result_bytes(),
        _ => 0,
    };
    lists.iter().map(bytes).fold(0, usize::saturating_add)
}

/// Upper bound of what merging the groups of `p` into `into` allocates, on
/// top of what both hold.
pub(super) fn merge_room(into: &GroupTable<AggState>, p: &Partial) -> usize {
    let of = |hash: u64, key: &[u8], states: &[AggState]| {
        let mine = into.find(hash, key).map_or(&[][..], |g| into.group(g).1);
        mine.iter()
            .zip(states)
            .map(|(a, b)| match (a, b) {
                (AggState::Values(a), AggState::Values(b)) => a.merge_room(b),
                (AggState::TopK(a), AggState::TopK(b)) => a.merge_room(b),
                _ => 0,
            })
            .fold(0, usize::saturating_add)
    };
    let cached = p.cached.iter().flat_map(|c| c.groups.iter());
    let own = (0..p.groups.len()).map(|g| {
        let (key, states) = p.groups.group(g);
        of(p.groups.hash_at(g), key, states)
    });
    cached
        .map(|(key, states)| of(into.hash(key), key, states))
        .chain(own)
        .fold(0, usize::saturating_add)
}

/// The lines of `EXPLAIN` about these aggregates.
pub(super) fn explain(plan: &Plan, s: &QueryStats, analyzed: bool, t: &mut String) {
    if plan
        .aggregates
        .iter()
        .any(|(f, _)| *f == AggFunc::CountDistinct)
    {
        t.push_str("Exact: count(DISTINCT) holds every different value within the memory limit");
        if analyzed {
            let _ = write!(t, "; {} values held", s.distinct_values_held);
        }
        t.push('\n');
    }
    let sizes: std::collections::BTreeSet<_> = plan
        .aggregates
        .iter()
        .filter_map(|(f, _)| match f {
            AggFunc::ApproxTopK(k) => Some((crate::topk::capacity(*k), crate::topk::kept(*k))),
            _ => None,
        })
        .collect();
    for (capacity, kept) in &sizes {
        let _ = writeln!(
            t,
            "Approximate: approx_top_k exact up to {capacity} different values, then Space-Saving \
             (counts too high by at most 1/{} of the group's values)",
            kept + 1
        );
    }
    if analyzed && !sizes.is_empty() {
        let _ = writeln!(t, "approx_top_k: {} results estimated", s.top_k_estimated);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use stratadb_schema::{Event, Value};
    use stratadb_storage::{Durability, Engine, EngineOptions};

    use super::*;
    use crate::ast::TopKSize;
    use crate::exec::{execute, QueryOptions};
    use crate::values::HASHED;

    #[test]
    fn having_reserves_the_lists_of_the_largest_group() {
        let mut groups: GroupTable<AggState> = GroupTable::new(2);
        for (key, texts) in [(b"a", 1), (b"b", 3), (b"c", 2)] {
            let mut st = AggState::TopK(crate::topk::TopK::new(TopKSize::new(5).unwrap()));
            for i in 0..texts {
                let v = Value::String(format!("{i}").repeat(1000));
                st.hold(&ArgRef::Val(&v), &mut |_| Ok(())).unwrap();
            }
            groups.insert(groups.hash(key), key, [AggState::Count(1), st]);
        }
        let bytes = |having: &str| {
            let sql = format!(
                "SELECT count(*), approx_top_k(body, 5) AS t FROM logs GROUP BY service {having}"
            );
            let stmt = crate::parser::parse(&sql, &Default::default()).unwrap();
            having_bytes(&Plan::new(stmt).unwrap(), &groups)
        };
        assert_eq!(bytes(""), 0);
        assert_eq!(bytes("HAVING count(*) > 1"), 0);
        let one = bytes("HAVING t IS NOT NULL");
        assert!((3000..6000).contains(&one), "{one}");
        // Built once per group, however often it is named.
        let twice = bytes("HAVING t IS NOT NULL OR approx_top_k(body, 5) = 'x'");
        assert_eq!(twice, one);
    }

    /// A dictionary column costs one hash per entry, not per row, whatever
    /// the number of groups.
    #[test]
    fn dictionary_columns_do_not_hash_each_row() {
        let dir = tempfile::tempdir().unwrap();
        let t = TenantId::new("t").unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.wal.durability = Durability::Async;
        let e = Engine::open(o).unwrap();
        let rows = 6000i64;
        let events = (0..rows).map(|i| {
            let mut ev = Event::new(t.clone(), 1 + i, 1);
            ev.service = Some(format!("s{}", i % 7));
            ev.attributes.insert("g".into(), Value::Int(i % 10));
            ev.attributes.insert("id".into(), Value::Int(i));
            ev
        });
        e.write_batch(&t, events.collect()).unwrap();
        e.flush().unwrap();
        // One worker and no partial cache: everything runs on this thread.
        let opts = QueryOptions {
            parallelism: 1,
            ..QueryOptions::default()
        };
        let hashed = |agg: &str| {
            let sql = format!(
                "SELECT attributes['g'], {agg} FROM logs GROUP BY attributes['g'] \
                 ORDER BY attributes['g']"
            );
            HASHED.with(|n| n.set(0));
            let rows = execute(&e.snapshot(&t), &sql, &opts).unwrap().rows;
            assert_eq!(rows.len(), 10);
            (HASHED.with(std::cell::Cell::get), rows)
        };
        let (n, rows_out) = hashed("count(DISTINCT service)");
        assert!(rows_out.iter().all(|r| r[1] == Some(Value::Int(7))));
        // A segment may be cut into a few batches, each with its own cache.
        assert!((7..=7 * 8).contains(&n), "{n} hashes for {rows} rows");
        let (n, _) = hashed("approx_top_k(service, 3)");
        assert!((7..=7 * 8).contains(&n), "{n} hashes for {rows} rows");
        // (The counter works: other columns are hashed.)
        let (n, _) = hashed("count(DISTINCT attributes['id'])");
        assert!(n as i64 >= rows, "{n}");
    }
}
