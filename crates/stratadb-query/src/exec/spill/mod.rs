//! Queries that outgrow their memory limit continue on disk (ADR-0066).
//!
//! - **`GROUP BY`** ([`groups`]): when a scan's group table may not grow any
//!   further, the groups it holds stay and go on aggregating, and rows of other
//!   groups are written to files partitioned by key hash: their key and argument
//!   values, not partial states. At the end each partition is replayed on its
//!   own. A group's rows are therefore folded in the order, and with the
//!   per-segment partial results, of the run in memory, so floating-point sums
//!   are the same to the last bit.
//! - **`ORDER BY`** ([`sort`]): sorted runs, merged at the end. The output of a
//!   partitioned aggregation takes the same way, ordered by each group's place
//!   in first-seen order where the query does not say otherwise.
//!
//! **Where it hooks in.** A [`Ctx`] of a query that may spill has a [`Local`].
//! The executor asks before the group table grows ([`Ctx::admits_group`]), at
//! every chunk ([`Ctx::make_room`]), and when a memory reservation fails
//! ([`Ctx::spill_state`]). Without a [`Local`] each of these is one untaken
//! branch.
//!
//! **What is written is final.** Once a group's rows went to disk, the group
//! never returns to a table in memory before the replay; and once a segment
//! spilled, every partial result of the query goes to disk, in segment order.

mod codec;
mod groups;
mod sort;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use stratadb_common::codec::Encoder;
use stratadb_common::memory::{Accountant, DEFAULT_BATCH_BYTES};
use stratadb_common::spill::{BlockAddr, SpillFile, SpillStore};
use stratadb_common::{Error, ErrorKind, Result};
use stratadb_schema::column::ColumnId;
use stratadb_storage::scan::ScanSource;

use super::{
    column_request, eval_expr, AggState, Batch, Ctx, Partial, QueryOptions, QueryStats, Row,
    SharedBudget, STATE_HEAP_BYTES,
};
use crate::args::{ArgRef, ArgSrc};
use crate::ast::{AggFunc, ExplainMode, Expr};
use crate::plan::Plan;

/// `Ctx::group_index` of a row whose group is not in the table: the row was put
/// aside for the disk.
pub(super) const NOT_HELD: usize = usize::MAX;

/// Partitions written side by side, per level.
const FANOUT: usize = 1 << FANOUT_BITS;
const FANOUT_BITS: u32 = 4;
/// Block sizes, by memory limit.
const MIN_BLOCK: u64 = 512;
const MAX_BLOCK: u64 = 64 << 10;
/// Bytes of the lists of blocks that are not charged to the query. More than
/// the lists of a small query, whose blocks are small too.
const FREE_LISTS: u64 = 1 << 20;

/// The spilled state of one query, shared by its workers.
pub(super) struct Spill {
    store: Arc<dyn SpillStore>,
    budget: Arc<SharedBudget>,
    /// Hashes group keys as every table of the query does.
    hasher: ahash::RandomState,
    /// The memory limit that applies: the query's, or a lower one above it,
    /// without what is held as long as the query runs (the rows of a system
    /// table built for it).
    limit: u64,
    opts: QueryOptions,
    deadline: Instant,
    /// Target size of a block.
    block: usize,
    /// State one scan worker may hold, whatever the others hold.
    worker_share: usize,
    /// State all workers and finished partial results may hold together
    /// before a worker over its share, or a finished one, goes to disk.
    together: usize,
    /// Result rows allowed (`None`: no such limit here).
    max_rows: Option<usize>,
    files: Mutex<Files>,
    next_block: AtomicU64,
    /// Blocks written, and the memory of their lists on the query's tracker
    /// (of all of them, so at least of what is held).
    lists: Mutex<(u64, Accountant)>,
    /// Rows written to runs, or dropped because the result has too many.
    rows: AtomicU64,
    /// Scan workers that hold memory and will give it back (see
    /// [`Ctx::fit_batch`]), and the signal that one did.
    busy: Mutex<usize>,
    freed: Condvar,
    /// Where each finished parallel scan ends in scan order: its partial
    /// results are merged or on disk, so errors found in merging them are the
    /// query's. (More than one scan: see `held::scan_waves`.)
    scans: Mutex<Vec<u64>>,
    pub(super) counters: Counters,
}

#[derive(Default)]
struct Files {
    /// The file of the first-level partitions, and that of the runs.
    parts: Option<Arc<dyn SpillFile>>,
    runs: Option<Arc<dyn SpillFile>>,
    blocks: Vec<Vec<Block>>,
    sorted: Vec<sort::Run>,
    /// Too many result rows: nothing more is kept, only counted.
    doomed: bool,
}

#[derive(Default)]
pub(super) struct Counters {
    bytes: AtomicU64,
    partitions: AtomicU64,
    splits: AtomicU64,
    runs: AtomicU64,
    passes: AtomicU64,
    nanos: AtomicU64,
}

/// A stored block of records.
struct Block {
    /// Place in scan order: segments, and what is folded before, between and
    /// after parallel scans, are numbered through.
    major: u64,
    /// Order of writing.
    minor: u64,
    data: Data,
}

enum Data {
    Disk(Arc<dyn SpillFile>, BlockAddr),
    /// The unwritten rest of a failed scan (see [`Spill::earlier_error`]).
    Mem(Vec<u8>),
}

impl Block {
    fn read(&self) -> Result<Vec<u8>> {
        match &self.data {
            Data::Disk(f, at) => f.read(*at),
            Data::Mem(b) => Ok(b.clone()),
        }
    }
}

/// One context's side of spilling.
pub(super) struct Local {
    shared: Arc<Spill>,
    /// State this context may hold.
    share: usize,
    /// Its place in scan order (what its groups hold goes up to here).
    major: u64,
    /// The place of the first segment of the current parallel scan.
    first: u64,
    /// Rows are folded straight onto the query's groups (no partial result
    /// per segment).
    direct: bool,
    /// Where rows of groups not in the table go. Once set, the table takes
    /// no new groups.
    writer: Option<groups::Writer>,
    /// Keys of the chunk's rows whose groups are not in the table.
    pending: groups::Pending,
    /// This context wrote sorted runs.
    wrote_runs: bool,
    /// Set while it scans a segment beside other workers.
    busy: Option<Busy>,
}

/// Counts in [`Spill::busy`] until it is dropped.
struct Busy(Arc<Spill>);

impl Drop for Busy {
    fn drop(&mut self) {
        *self.0.busy() -= 1;
        self.0.freed.notify_all();
    }
}

impl Local {
    /// Bytes the group table may be sized for ahead of its groups.
    pub(super) fn presize_cap(&self) -> usize {
        self.share / 2
    }
}

fn ns(d: Duration) -> u64 {
    d.as_nanos() as u64
}

fn add(c: &AtomicU64, n: u64) {
    c.fetch_add(n, Ordering::Relaxed);
}

impl Spill {
    fn files(&self) -> MutexGuard<'_, Files> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn busy(&self) -> MutexGuard<'_, usize> {
        self.busy.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn scans(&self) -> MutexGuard<'_, Vec<u64>> {
        self.scans.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The parallel scan that `major` belongs to or follows.
    fn scan_of(&self, major: u64) -> usize {
        self.scans().partition_point(|end| *end < major)
    }

    /// Fail if the query was cancelled or is out of time. Asked before every
    /// block, so a stopped query does no more file work.
    fn poll(&self) -> Result<()> {
        super::check_cancel(&self.opts)?;
        super::check_deadline(&self.opts, self.deadline)
    }

    /// Write `data` to `file`.
    fn write(&self, file: &Arc<dyn SpillFile>, data: &[u8]) -> Result<Data> {
        self.poll()?;
        let mut lists = self.lists.lock().unwrap_or_else(|e| e.into_inner());
        list_block(&mut lists, self.limit)?;
        drop(lists);
        let t = Instant::now();
        let at = file.append(data)?;
        add(&self.counters.bytes, data.len() as u64);
        add(&self.counters.nanos, ns(t.elapsed()));
        Ok(Data::Disk(Arc::clone(file), at))
    }

    fn read(&self, b: &Block) -> Result<Vec<u8>> {
        self.poll()?;
        let t = Instant::now();
        let r = b.read();
        add(&self.counters.nanos, ns(t.elapsed()));
        r
    }

    fn minor(&self) -> u64 {
        self.next_block.fetch_add(1, Ordering::Relaxed)
    }

    /// Whether some groups of the query are on disk.
    fn has_groups(&self) -> bool {
        let f = self.files();
        f.parts.is_some() || !f.blocks.is_empty()
    }

    fn fill(&self, s: &mut QueryStats) {
        let c = &self.counters;
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        s.spill_bytes = get(&c.bytes);
        s.spill_partitions = get(&c.partitions);
        s.spill_splits = get(&c.splits);
        s.spill_runs = get(&c.runs);
        s.spill_merge_passes = get(&c.passes);
        s.spill_time = Duration::from_nanos(get(&c.nanos));
    }

    /// Drop the files, also when a scan task that never ran still refers to
    /// this query.
    pub(super) fn clear(&self) {
        let files = std::mem::take(&mut *self.files());
        drop(files);
        let mut lists = self.lists.lock().unwrap_or_else(|e| e.into_inner());
        lists.1.trim(0);
    }

    /// The error a run in memory would have reported instead of `e`: one of a
    /// row that came before, but was written to disk before its value was
    /// compared with others (`min`/`max` over incomparable values).
    pub(super) fn earlier_error(
        self: &Arc<Self>,
        plan: &Plan,
        opts: &QueryOptions,
        e: Error,
    ) -> Error {
        // Only errors that do not depend on time or memory have an "earlier".
        let of_a_row = e.kind() == ErrorKind::InvalidInput
            || self.budget.rows.load(Ordering::Relaxed) > opts.max_rows_scanned;
        if !of_a_row || !plan.aggregate || !self.has_groups() {
            return e;
        }
        let mut env = Env::new(self, plan, opts, None);
        match env.replay_all(&mut |_, _| Ok(())) {
            Ok(Some(late)) if late.applies(self.scans().len()) => late.error,
            _ => e,
        }
    }
}

/// What the single-threaded end of a query works with.
struct Env<'q> {
    shared: Arc<Spill>,
    plan: &'q Plan,
    opts: &'q QueryOptions,
    /// Memory of everything below, on the query's tracker.
    acct: Accountant,
    /// Rows the query returns at most.
    keep: Option<usize>,
    /// Result rows held, and their bytes.
    rows: Vec<Row>,
    rows_mem: usize,
}

impl<'q> Env<'q> {
    fn new(
        shared: &Arc<Spill>,
        plan: &'q Plan,
        opts: &'q QueryOptions,
        keep: Option<usize>,
    ) -> Self {
        Self {
            acct: shared.accountant(opts.memory_wait),
            shared: Arc::clone(shared),
            plan,
            opts,
            keep,
            rows: Vec::new(),
            rows_mem: 0,
        }
    }

    fn sorted(&self) -> bool {
        !self.plan.order.is_empty()
    }
}

/// Accounts in steps small enough for the limit.
fn accountant(budget: &SharedBudget, limit: u64, wait: Duration) -> Accountant {
    Accountant::new(
        Some(Arc::clone(&budget.tracker)),
        (limit / 256).clamp(4 << 10, DEFAULT_BATCH_BYTES),
        wait,
    )
}

impl Spill {
    fn accountant(&self, wait: Duration) -> Accountant {
        accountant(&self.budget, self.limit, wait)
    }

    /// The side of the worker that scans segment `major`.
    pub(super) fn worker(self: &Arc<Self>, major: u64) -> Local {
        Local {
            shared: Arc::clone(self),
            share: self.worker_share,
            major,
            first: major,
            direct: false,
            writer: None,
            pending: groups::Pending::default(),
            wrote_runs: false,
            busy: None,
        }
    }
}

/// A failed reservation and what it was for; retryable when the memory is held
/// by others.
fn refused(e: &Error, limit: u64, what: &str) -> Error {
    let msg = format!(
        "{} (query limit {limit} bytes): {what}",
        e.to_string().trim_start_matches("resource_exhausted: ")
    );
    if e.is_retryable() {
        Error::resource_exhausted(msg)
    } else {
        Error::limit_exceeded(msg)
    }
}

/// Account for one more [`Block`] in the lists (see [`Spill::lists`]).
fn list_block(lists: &mut (u64, Accountant), limit: u64) -> Result<()> {
    let (n, acct) = lists;
    *n += 1;
    // Twice its size: the lists grow by doubling.
    let bytes = *n * 2 * std::mem::size_of::<Block>() as u64;
    acct.set_usage(bytes.saturating_sub(FREE_LISTS))
        .map_err(|e| {
            let what = "the query wrote too much to disk to keep track of it";
            refused(&e, limit, what)
        })
}

/// `e` with its first `len` bytes.
fn cut(e: Encoder, len: usize) -> Encoder {
    let mut v = e.into_inner();
    v.truncate(len);
    Encoder::from_vec(v)
}

/// Append what row `i` adds to an aggregate `f`. A value `f` rejects whatever
/// came before is rejected now.
fn put_row_arg(
    out: &mut Encoder,
    f: AggFunc,
    arg: Option<&Expr>,
    src: Option<&mut ArgSrc<'_>>,
    b: &Batch<'_>,
    i: usize,
) -> Result<()> {
    let a = match (f, src, arg) {
        (_, _, None) => {
            codec::put_one(out, true);
            return Ok(());
        }
        (AggFunc::Count, Some(src), _) => {
            codec::put_one(out, src.present(b, i)?);
            return Ok(());
        }
        (AggFunc::ApproxCountDistinct, Some(src), _) => {
            codec::put_hash(out, src.hash(b, i)?);
            return Ok(());
        }
        (_, Some(src), _) => src.get(b, i)?,
        (_, None, Some(e)) => ArgRef::from_datum(eval_expr(e, b, i)?),
    };
    if f == AggFunc::Count {
        codec::put_one(out, a.present());
        return Ok(());
    }
    codec::put_arg(out, &a);
    match f {
        AggFunc::Sum | AggFunc::Avg | AggFunc::ApproxQuantile(_) if a.present() => {
            AggState::new(f).update_ref(a)?;
        }
        // These reject no value by itself.
        AggFunc::Count
        | AggFunc::Min
        | AggFunc::Max
        | AggFunc::ApproxCountDistinct
        | AggFunc::CountDistinct
        | AggFunc::ApproxTopK(_)
        | AggFunc::Sum
        | AggFunc::Avg
        | AggFunc::ApproxQuantile(_) => {}
    }
    Ok(())
}

impl Ctx<'_> {
    /// Allow this query to spill, when it has a store and its shape can.
    /// Returns the scan workers to use: fewer when the batches they hold at
    /// once would leave no room for state.
    pub(super) fn enable_spill(
        &mut self,
        to_scan: &[&Arc<dyn ScanSource>],
        needed: &[ColumnId],
        workers: usize,
    ) -> usize {
        let (plan, opts) = (self.plan, self.opts);
        let Some(store) = &opts.spill else {
            return workers;
        };
        let spills = if plan.aggregate {
            !plan.group_by.is_empty() && plan.aggregates.iter().all(|(f, _)| codec::supported(*f))
        } else {
            self.sorted()
        };
        if !spills {
            return workers;
        }
        let limit = self
            .budget
            .tracker
            .lowest_limit()
            .unwrap_or(1 << 40)
            .min(1 << 40)
            .saturating_sub(self.budget.tracker.used());
        let req = column_request(plan, needed, opts.enable_map_projection);
        // Beside the columns: the selection, codes of time buckets, hashes.
        let coded = plan.group_by.iter().filter_map(super::bucketed).count();
        let per_row = 4 + coded * super::TimeBuckets::ROW_BYTES + 16 * plan.aggregates.len();
        let largest = to_scan
            .iter()
            .map(|s| s.estimated_read_bytes(&req) + s.rows() * per_row as u64)
            .max();
        let mut workers = workers.max(1) as u64;
        let block = (limit / (32 * FANOUT as u64 * workers)).clamp(MIN_BLOCK, MAX_BLOCK);
        // What a worker holds besides state: its batch and its write buffers.
        let fixed = largest.unwrap_or(0).max(limit / 16) + FANOUT as u64 * block;
        while workers > 1 && workers * fixed > limit / 4 * 3 {
            workers -= 1;
        }
        // A sixteenth is for the lists of blocks written.
        let state = limit
            .saturating_sub(workers * fixed + limit / 16)
            .max(limit / 8);
        let analyze = plan.explain == ExplainMode::Analyze;
        let shared = Arc::new(Spill {
            store: Arc::clone(store),
            budget: Arc::clone(&self.budget),
            hasher: self.groups.hasher(),
            limit,
            opts: opts.clone(),
            deadline: self.deadline,
            block: block as usize,
            worker_share: (state / 2 / workers) as usize,
            together: (state / 2) as usize,
            max_rows: (self.keep.is_none() && !analyze).then_some(opts.max_result_rows),
            files: Mutex::default(),
            next_block: AtomicU64::new(0),
            lists: Mutex::new((0, accountant(&self.budget, limit, opts.memory_wait))),
            rows: AtomicU64::new(0),
            busy: Mutex::new(0),
            freed: Condvar::new(),
            scans: Mutex::default(),
            counters: Counters::default(),
        });
        self.acct = shared.accountant(opts.memory_wait);
        self.spill = Some(Local {
            share: (state / 4 * 3) as usize,
            direct: true,
            ..shared.worker(0)
        });
        workers as usize
    }

    pub(super) fn spill_shared(&self) -> Option<Arc<Spill>> {
        self.spill.as_ref().map(|s| Arc::clone(&s.shared))
    }

    /// Continue as `spill`'s side of a query (scan workers).
    pub(super) fn join_spill(&mut self, spill: &Arc<Spill>, major: u64) {
        self.acct = spill.accountant(self.opts.memory_wait);
        *spill.busy() += 1;
        self.spill = Some(Local {
            busy: Some(Busy(Arc::clone(spill))),
            ..spill.worker(major)
        });
    }

    /// Bytes of state in the query, this context's as it would be with `mem`.
    fn state_with(&self, mem: usize) -> usize {
        let others = self.budget.mem.load(Ordering::Relaxed) - self.reported_mem;
        usize::try_from(others).unwrap_or(0) + mem
    }

    /// Whether the table may take one more group, growing by `grow` bytes. If
    /// not, it takes none from now on.
    #[inline(never)]
    pub(super) fn admits_group(&mut self, grow: usize) -> Result<bool> {
        let Some(s) = &self.spill else {
            return Ok(true);
        };
        if s.writer.is_some() {
            return Ok(false);
        }
        if grow == 0 {
            return Ok(true);
        }
        let after = self.mem + STATE_HEAP_BYTES * self.plan.aggregates.len() + grow;
        if (after <= s.share || self.state_with(after) <= s.shared.together)
            && self.acct.try_set_usage(after as u64 + self.batch_mem)
        {
            return Ok(true);
        }
        self.stop_admitting()?;
        Ok(false)
    }

    /// The groups in the table stay; rows of all others go to disk.
    fn stop_admitting(&mut self) -> Result<()> {
        let held = self.groups.len() as u64;
        if let Some(s) = self.spill.as_mut().filter(|s| s.writer.is_none()) {
            // Charged at the next chunk, where the table can make room.
            self.mem += FANOUT * s.shared.block;
            s.writer = Some(groups::Writer::first_level(&s.shared, held)?);
        }
        Ok(())
    }

    /// Before a chunk: put state on disk if there is too much of it. The
    /// dense arrays map codes to groups and hold counts not yet in them.
    #[inline(never)]
    pub(super) fn make_room(&mut self, groups: &mut [u32], counts: &mut [u64]) -> Result<()> {
        let Some(s) = &self.spill else {
            return Ok(());
        };
        let over = self.mem > s.share && self.state_with(self.mem) > s.shared.together;
        if !over && self.acct.try_set_usage(self.mem as u64 + self.batch_mem) {
            return Ok(());
        }
        for (g, n) in groups.iter().zip(counts.iter_mut()) {
            if *n > 0 {
                for st in self.groups.states_mut(*g as usize) {
                    st.update_count(*n);
                }
                *n = 0;
            }
        }
        groups.fill(u32::MAX);
        self.spill_state()
    }

    /// Between chunks: put state on disk if the next batch does not fit. If
    /// that is not enough, other workers of the query hold too much: wait until
    /// they gave some back. Whoever waits holds no state, so one of them always
    /// gets on; if none is busy and it still does not fit, the caller fails.
    #[inline(never)]
    pub(super) fn fit_batch(&mut self) -> Result<()> {
        if self.acct.try_set_usage(self.mem as u64 + self.batch_mem) {
            return Ok(());
        }
        self.spill_state()?;
        let Some(s) = self.spill.as_mut().filter(|s| s.busy.is_some()) else {
            return Ok(());
        };
        s.busy = None;
        let shared = Arc::clone(&s.shared);
        let mut busy = shared.busy();
        // Under the lock, and counted before it is let go: who is busy has what
        // it holds, and who holds memory is busy.
        while !self.acct.try_set_usage(self.mem as u64 + self.batch_mem) && *busy > 0 {
            if self.budget.stop.load(Ordering::Relaxed) {
                return Err(super::worker_failed());
            }
            shared.poll()?;
            busy = shared
                .freed
                .wait_timeout(busy, Duration::from_millis(5))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *busy += 1;
        drop(busy);
        s.busy = Some(Busy(shared));
        Ok(())
    }

    /// Write the state held to disk: the whole group table, or the rows as a
    /// sorted run.
    pub(super) fn spill_state(&mut self) -> Result<()> {
        if self.spill.is_none() {
            return Ok(());
        }
        if !self.plan.aggregate {
            return self.spill_run();
        }
        if self.groups.is_empty() {
            return Ok(());
        }
        self.stop_admitting()?;
        // Rows of these groups may follow.
        self.write_table(groups::Op::Open)
    }

    /// Move the group table to disk.
    fn write_table(&mut self, op: groups::Op) -> Result<()> {
        let empty = crate::groups::GroupTable::with_hasher(
            self.plan.aggregates.len(),
            self.groups.hasher(),
        );
        let table = std::mem::replace(&mut self.groups, empty);
        let mut freed = table.heap_bytes() + STATE_HEAP_BYTES * table.len() * table.n_aggs();
        let Some(s) = &mut self.spill else {
            return Err(Error::internal("spilling is off"));
        };
        let Some(w) = &mut s.writer else {
            return Err(Error::internal("no spill writer"));
        };
        w.context(s.major, s.direct)?;
        for g in 0..table.len() {
            let (key, states) = table.group(g);
            freed += states.iter().map(AggState::heap_bytes).sum::<usize>();
            w.states(op, table.hash_at(g), g as u64, key, states)?;
        }
        self.mem = self.mem.saturating_sub(freed);
        Ok(())
    }

    fn spill_run(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        self.sort_keep();
        let Some(s) = &mut self.spill else {
            return Ok(());
        };
        let rows = std::mem::take(&mut self.rows);
        s.wrote_runs = true;
        s.shared.write_run(self.plan, s.major, rows)?;
        self.sorted_rows = 0;
        self.mem = 0;
        Ok(())
    }

    /// Remember row `i` with its key and the key's hash for
    /// [`Ctx::spill_rows`].
    #[cold]
    #[inline(never)]
    pub(super) fn hold_row(&mut self, i: usize, hash: u64, key: &[u8]) {
        if let Some(s) = &mut self.spill {
            let nth = self.stats.rows_matched;
            s.pending.push(i as u32, hash, nth, key, 0);
        }
    }

    /// The states of `rows`, pairs of a row and its group, have no room to
    /// grow. Aggregate `j` took the rows before the `n`-th, the aggregates
    /// before it all, those after it none. Put the group table on disk, and
    /// the rows with what was not folded: every value goes to its state once,
    /// in the order of the run in memory.
    #[cold]
    #[inline(never)]
    pub(super) fn put_aside(&mut self, rows: &[(u32, u32)], n: usize, j: usize) -> Result<()> {
        let nth = self.stats.rows_matched;
        let Some(s) = &mut self.spill else {
            return Err(super::no_room());
        };
        for (m, (row, g)) in rows.iter().enumerate() {
            let from = if m < n { j + 1 } else { j };
            if from < self.plan.aggregates.len() {
                let g = *g as usize;
                let (key, hash) = (self.groups.group(g).0, self.groups.hash_at(g));
                s.pending.push(*row, hash, nth, key, from);
            }
        }
        s.pending.sort_rows();
        self.spill_state()
    }

    /// Write the chunk's rows whose groups are not in the table. `failed`:
    /// the error of folding the others, and the row it is of; only rows
    /// before it count, and one of them may fail instead.
    #[inline(never)]
    pub(super) fn spill_rows(
        &mut self,
        b: &Batch<'_>,
        arg_srcs: &mut [Option<ArgSrc<'_>>],
        failed: Option<(u32, Error)>,
    ) -> Result<()> {
        let Some(s) = &mut self.spill else {
            return failed.map_or(Ok(()), |(_, e)| Err(e));
        };
        let mut pending = std::mem::take(&mut s.pending);
        let mut write = || -> Result<()> {
            let Some(w) = s.writer.as_mut().filter(|_| !pending.is_empty()) else {
                return Ok(());
            };
            w.context(s.major, s.direct)?;
            let mut args = Encoder::new();
            for (row, hash, nth, key, from) in pending.iter() {
                if failed.as_ref().is_some_and(|(at, _)| row >= *at) {
                    break;
                }
                args = cut(args, 0);
                // The row is written also when its value for one aggregate is
                // rejected: `min` or `max` before that one may turn out to
                // fail at the same row. Those after it are not looked at.
                let mut rejected = None;
                for (j, (f, arg)) in self.plan.aggregates.iter().enumerate() {
                    let at = args.len();
                    if j < from {
                        // Folded before the group went to disk.
                        codec::put_one(&mut args, false);
                        continue;
                    }
                    if rejected.is_none() {
                        let src = arg_srcs.get_mut(j).and_then(Option::as_mut);
                        match put_row_arg(&mut args, *f, arg.as_ref(), src, b, row as usize) {
                            Ok(()) => continue,
                            Err(e) => rejected = Some(e),
                        }
                    }
                    args = cut(args, at);
                    codec::put_one(&mut args, false);
                }
                w.row(hash, nth, key, args.as_slice())?;
                if let Some(e) = rejected {
                    return Err(e);
                }
            }
            Ok(())
        };
        let r = write();
        pending.clear();
        s.pending = pending;
        r?;
        failed.map_or(Ok(()), |(_, e)| Err(e))
    }

    /// End of a segment's scan: put its partial result on disk if part of it
    /// already is, or if finished partials would hold too much. Returns
    /// whether it did.
    pub(super) fn finish_partial(&mut self) -> Result<bool> {
        let Some(s) = &self.spill else {
            return Ok(false);
        };
        let begun = s.writer.is_some() || s.wrote_runs;
        if !begun && self.state_with(self.mem) <= s.shared.together {
            return Ok(false);
        }
        if self.plan.aggregate {
            self.stop_admitting()?;
            self.write_table(groups::Op::Closed)?;
            if let Some(mut w) = self.spill.as_mut().and_then(|s| s.writer.take()) {
                w.flush()?;
            }
        } else {
            self.spill_run()?;
        }
        self.mem = 0;
        self.check_budget()?;
        Ok(true)
    }

    /// Before a parallel scan: its workers need the room. Returns the query's
    /// side of spilling and the place of the scan's first segment.
    pub(super) fn begin_scan(&mut self) -> Result<Option<(Arc<Spill>, u64)>> {
        if matches!(&self.spill, Some(s) if self.mem > s.share / 4) {
            self.spill_state()?;
        }
        Ok(self.spill.as_mut().map(|s| {
            s.first = s.major + 1;
            (Arc::clone(&s.shared), s.first)
        }))
    }

    /// Reserve what merging `p` in memory takes, on top of what the group
    /// table and `p` have reserved. `false`: there is not that much.
    fn reserve_merge(&mut self, p: &Partial) -> bool {
        // Nobody reserved what is copied out of the partial cache.
        let mut more = if p.cached.is_some() { p.mem } else { 0 };
        if self
            .plan
            .aggregates
            .iter()
            .any(|(f, _)| super::held::holds_values(f))
        {
            more = more.saturating_add(super::held::merge_room(&self.groups, p));
        }
        more == 0
            || self
                .acct
                .try_set_usage(self.mem.saturating_add(more) as u64)
    }

    /// Before merging the partial results of a scan: once one is on disk, or
    /// does not fit, all go there, in order. `true`: `p`, of segment `i`, went.
    pub(super) fn spill_partial(&mut self, i: usize, p: &mut Partial) -> Result<bool> {
        let Some(shared) = self.spill_shared() else {
            return Ok(false);
        };
        if self.plan.aggregate {
            if !shared.has_groups() && self.reserve_merge(p) {
                return Ok(false);
            }
            self.stop_admitting()?;
            if !self.groups.is_empty() {
                // The segments before this one.
                self.write_table(groups::Op::Closed)?;
            }
            let Some(s) = &mut self.spill else {
                return Ok(false);
            };
            // Partial results, not rows.
            s.major = s.first + i as u64;
            let Some(w) = &mut s.writer else {
                return Err(Error::internal("no spill writer"));
            };
            w.context(s.major, false)?;
            if let Some(c) = &p.cached {
                for (g, (key, states)) in c.groups.iter().enumerate() {
                    let hash = self.groups.hash(key);
                    w.states(groups::Op::Closed, hash, g as u64, key, states)?;
                }
            }
            for g in 0..p.groups.len() {
                let (key, states) = p.groups.group(g);
                w.states(
                    groups::Op::Closed,
                    p.groups.hash_at(g),
                    g as u64,
                    key,
                    states,
                )?;
            }
        } else {
            if !shared.has_runs() {
                return Ok(false);
            }
            let major = self.spill.as_ref().map_or(0, |s| s.first) + i as u64;
            if !p.rows.is_empty() {
                let mut rows = std::mem::take(&mut p.rows);
                super::sort_keep(
                    &mut rows,
                    &self.plan.order,
                    self.keep,
                    self.opts.enable_normalized_sort,
                );
                shared.write_run(self.plan, major, rows)?;
            }
        }
        Ok(true)
    }

    /// After merging segment `i`'s partial result in memory.
    pub(super) fn merged_partial(&mut self, i: usize) -> Result<()> {
        let Some(s) = self.spill.as_mut().filter(|_| self.plan.aggregate) else {
            return Ok(());
        };
        (s.major, s.direct) = (s.first + i as u64, false);
        if self.acct.try_set_usage(self.mem as u64) {
            // Gives back what was reserved ahead.
            return self.acct.set_usage(self.mem as u64);
        }
        self.stop_admitting()?;
        self.write_table(groups::Op::Closed)?;
        // Merged tables are smaller than the sum charged for their parts;
        // only the write buffers are left.
        self.mem = self.spill.as_ref().map_or(0, |s| FANOUT * s.shared.block);
        Ok(())
    }

    /// All `n` segments of a parallel scan are merged or on disk; rows folded
    /// from now on follow them.
    pub(super) fn segments_done(&mut self, n: usize) -> Result<()> {
        let Some(shared) = self.spill_shared() else {
            return Ok(());
        };
        if shared.has_groups() {
            self.stop_admitting()?;
        }
        if let Some(s) = &mut self.spill {
            (s.major, s.direct) = (s.first + n as u64, true);
            shared.scans().push(s.major);
        }
        Ok(())
    }

    /// The end of a query that spilled: its result rows, in order and
    /// complete, are in `self.rows` or went to the stream. `false`: nothing
    /// was spilled.
    pub(super) fn finish_spilled(&mut self) -> Result<bool> {
        let Some(shared) = self.spill_shared() else {
            return Ok(false);
        };
        if !shared.has_groups() && !shared.has_runs() {
            self.spill = None;
            return Ok(false);
        }
        if self.plan.aggregate {
            self.stop_admitting()?;
            self.write_table(groups::Op::Closed)?;
            if let Some(mut w) = self.spill.as_mut().and_then(|s| s.writer.take()) {
                w.flush()?;
            }
        } else {
            self.spill_run()?;
        }
        self.spill = None;
        self.mem = 0;
        self.batch_mem = 0;
        self.acct.trim(0);
        let mut env = Env::new(&shared, self.plan, self.opts, self.keep);
        if self.plan.aggregate {
            env.finish_groups(&mut self.stats)?;
        }
        env.merge(self.page.is_some(), &mut self.stats)?;
        shared.fill(&mut self.stats);
        self.sorted_rows = env.rows.len();
        self.rows = std::mem::take(&mut env.rows);
        self.mem = env.rows_mem;
        self.acct = env.acct;
        Ok(true)
    }
}

/// `Spill:` line of EXPLAIN ANALYZE.
pub(super) fn describe(s: &QueryStats) -> Option<String> {
    (s.spill_bytes > 0).then(|| {
        format!(
            "Spill: {} B written to temporary files in {:?}, {} partition(s), {} split(s), {} \
             sorted run(s), {} extra merge pass(es)",
            s.spill_bytes,
            s.spill_time,
            s.spill_partitions,
            s.spill_splits,
            s.spill_runs,
            s.spill_merge_passes
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use super::*;

    #[derive(Debug)]
    struct NoStore;

    impl SpillStore for NoStore {
        fn create(&self) -> Result<Arc<dyn SpillFile>> {
            Err(Error::internal("nothing to write"))
        }
    }

    /// A worker whose batch does not fit waits for the busy ones, and is
    /// refused at once when nobody is left who could give memory back.
    #[test]
    fn a_worker_waits_for_the_memory_of_busy_ones() {
        const MIB: u64 = 1 << 20;
        let sql = "SELECT service, count(*) FROM logs GROUP BY service";
        let plan = Plan::new(crate::parser::parse(sql, &Default::default()).unwrap()).unwrap();
        let opts = QueryOptions {
            max_memory_bytes: 4 * MIB as usize,
            spill: Some(Arc::new(NoStore)),
            ..QueryOptions::default()
        };
        let budget = Arc::new(SharedBudget::new(&opts));
        let ctx = || {
            let deadline = Instant::now() + Duration::from_secs(60);
            Ctx::new(
                &plan,
                &opts,
                deadline,
                None,
                None,
                None,
                Arc::clone(&budget),
            )
        };
        let mut query = ctx();
        query.enable_spill(&[], &[], 2);
        let shared = query.spill_shared().unwrap();
        let worker = |batch: u64| {
            let mut w = ctx();
            w.join_spill(&shared, 0);
            w.batch_mem = batch;
            w
        };
        let mut first = worker(3 * MIB);
        first.reserve_batch().unwrap();
        std::thread::scope(|s| {
            let second = s.spawn(|| {
                let mut w = worker(2 * MIB);
                w.reserve_batch().map(|()| w.acct.reserved())
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(!second.is_finished(), "it did not wait");
            drop(first);
            assert_eq!(second.join().unwrap().unwrap(), 2 * MIB);
        });
        assert_eq!(*shared.busy(), 0);

        query.batch_mem = 3 * MIB; // held by the query, not by a worker
        query.reserve_batch().unwrap();
        let e = worker(2 * MIB).reserve_batch().unwrap_err();
        assert!(e.to_string().contains("MEMORY_LIMIT_EXCEEDED"), "{e}");
        assert_eq!(*shared.busy(), 0);
    }

    /// What a query wrote to disk cannot make it hold more memory than its
    /// limit just to know where everything is.
    #[test]
    fn lists_of_blocks_count_as_memory() {
        let limit = 4u64 << 20;
        let opts = QueryOptions {
            max_memory_bytes: limit as usize,
            ..QueryOptions::default()
        };
        let budget = SharedBudget::new(&opts);
        let mut lists = (0, accountant(&budget, limit, Duration::ZERO));
        let most = (limit + FREE_LISTS) / (2 * std::mem::size_of::<Block>() as u64);
        let mut listed = 0;
        let e = loop {
            match list_block(&mut lists, limit) {
                Ok(()) => listed += 1,
                Err(e) => break e,
            }
            assert!(listed <= most && budget.tracker.used() <= limit);
        };
        assert_eq!(listed, most);
        assert_eq!(e.kind(), ErrorKind::ResourceExhausted);
        assert!(!e.is_retryable());
        assert!(e.to_string().contains("too much to disk"), "{e}");
        drop(lists);
        assert_eq!(budget.tracker.used(), 0);
    }
}
