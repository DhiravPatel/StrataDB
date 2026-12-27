//! Aggregation on disk: rows and states partitioned by key hash, and their
//! replay partition by partition.
//!
//! **Block:** records, read in the order they were written.
//!
//! ```text
//! context: 0 | major uvarint | direct u8          (applies to what follows)
//! record:  op u8 | body length u32 | rank uvarint | key length uvarint | key | body
//! ```
//!
//! - `Closed`: the state of a group for all of `major`; it is merged into the
//!   group, as the partial result of a segment is in memory.
//! - `Open`: the state of a group so far; rows of `major` may follow.
//! - `Row`: one row's arguments, folded into the group.
//!
//! **Rank.** `(major, rank)` of a group's first record is its place in
//! first-seen order: groups in the table have ranks below any row written after
//! the table stopped taking groups, and segments are numbered in scan order.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::memory::Accountant;
use stratadb_common::spill::SpillFile;
use stratadb_common::{Error, ErrorKind, Result};

use super::codec::{self, Arg};
use super::{add, refused, Block, Data, Env, Spill, FANOUT, FANOUT_BITS};
use crate::args::ArgRef;
use crate::exec::held::{self, holds_values};
use crate::exec::{note_estimates, AggState, HashTableStats, QueryStats, Row, STATE_HEAP_BYTES};
use crate::groups::{key_hash, GroupTable};
use crate::having;
use crate::plan::{OutputSource, SortSource};

/// Hash bits below the ones the hash table tags its slots with, and above
/// those that pick a slot in any table that fits in memory.
const FIRST_BIT: u32 = 32;
/// Times a partition is split again at most: 16^6 partitions in all.
const MAX_LEVEL: u32 = 5;

fn partition(hash: u64, level: u32) -> usize {
    (hash >> (FIRST_BIT + FANOUT_BITS * level)) as usize % FANOUT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    Closed = 1,
    Open = 2,
    Row = 3,
}
const CONTEXT: u8 = 0;

/// A row whose group is not in the table.
struct Waiting {
    row: u32,
    hash: u64,
    rank: u64,
    /// Its key in [`Pending::keys`].
    key: std::ops::Range<usize>,
    /// The aggregates before this one have taken the row.
    from: usize,
}

/// The rows of a chunk that go to disk, and their keys.
#[derive(Default)]
pub(super) struct Pending {
    rows: Vec<Waiting>,
    keys: Vec<u8>,
}

impl Pending {
    pub(super) fn push(&mut self, row: u32, hash: u64, rank: u64, key: &[u8], from: usize) {
        let start = self.keys.len();
        self.keys.extend_from_slice(key);
        self.rows.push(Waiting {
            row,
            hash,
            rank,
            key: start..self.keys.len(),
            from,
        });
    }

    /// Put the rows in their order again.
    pub(super) fn sort_rows(&mut self) {
        self.rows.sort_by_key(|w| w.row);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.rows.clear();
        self.keys.clear();
    }

    /// Row, hash, rank, key and first aggregate of each.
    pub(super) fn iter(&self) -> impl Iterator<Item = (u32, u64, u64, &[u8], usize)> {
        let key = |w: &Waiting| &self.keys[w.key.clone()];
        (self.rows.iter()).map(move |w| (w.row, w.hash, w.rank, key(w), w.from))
    }
}

#[derive(Default)]
struct Buf {
    data: Vec<u8>,
    /// The context of the last record, and that of the first.
    last: Option<(u64, bool)>,
    first: u64,
}

/// Distributes records over the partitions of one level.
pub(super) struct Writer {
    shared: Arc<Spill>,
    level: u32,
    bufs: Vec<Buf>,
    context: (u64, bool),
    /// Added to the rank of rows, so that they follow the groups that were in
    /// the table.
    base: u64,
    file: Option<Arc<dyn SpillFile>>,
    /// Blocks by partition; the first level's go to the query's lists.
    split: Option<Vec<Vec<Block>>>,
}

impl Writer {
    pub(super) fn first_level(shared: &Arc<Spill>, base: u64) -> Result<Self> {
        let file = {
            let mut f = shared.files();
            match &f.parts {
                Some(p) => Arc::clone(p),
                None => Arc::clone(f.parts.insert(shared.store.create()?)),
            }
        };
        Ok(Self::new(shared, 0, base, file, None))
    }

    fn new(
        shared: &Arc<Spill>,
        level: u32,
        base: u64,
        file: Arc<dyn SpillFile>,
        split: Option<Vec<Vec<Block>>>,
    ) -> Self {
        Self {
            shared: Arc::clone(shared),
            level,
            bufs: (0..FANOUT).map(|_| Buf::default()).collect(),
            context: (0, false),
            base,
            file: Some(file),
            split,
        }
    }

    /// What the next records belong to. Blocks are put in order by the
    /// context they start with, and other workers write contexts in between:
    /// a first-level block holds one only.
    pub(super) fn context(&mut self, major: u64, direct: bool) -> Result<()> {
        if self.context != (major, direct) {
            if self.split.is_none() {
                self.flush()?;
            }
            self.context = (major, direct);
        }
        Ok(())
    }

    pub(super) fn states(
        &mut self,
        op: Op,
        hash: u64,
        rank: u64,
        key: &[u8],
        states: &[AggState],
    ) -> Result<()> {
        self.record(op, hash, rank, key, |e| {
            states.iter().for_each(|s| codec::put_state(e, s));
        })
    }

    pub(super) fn row(&mut self, hash: u64, nth: u64, key: &[u8], args: &[u8]) -> Result<()> {
        self.record(Op::Row, hash, self.base + nth, key, |e| {
            e.put_raw(args);
        })
    }

    fn record(
        &mut self,
        op: Op,
        hash: u64,
        rank: u64,
        key: &[u8],
        body: impl FnOnce(&mut Encoder),
    ) -> Result<()> {
        let p = partition(hash, self.level);
        let block = self.shared.block;
        let buf = &mut self.bufs[p];
        if buf.data.is_empty() {
            buf.data.reserve(block);
            buf.first = self.context.0;
            buf.last = None;
        }
        let mut e = Encoder::from_vec(std::mem::take(&mut buf.data));
        if buf.last != Some(self.context) {
            e.put_u8(CONTEXT);
            e.put_uvarint(self.context.0);
            e.put_u8(u8::from(self.context.1));
            buf.last = Some(self.context);
        }
        e.put_u8(op as u8);
        let at = e.len();
        e.put_u32(0);
        e.put_uvarint(rank);
        e.put_uvarint(key.len() as u64);
        e.put_raw(key);
        body(&mut e);
        let mut data = e.into_inner();
        let n = u32::try_from(data.len() - at - 4)
            .map_err(|_| Error::internal("spill record over 4 GiB"))?;
        data[at..at + 4].copy_from_slice(&n.to_le_bytes());
        buf.data = data;
        if buf.data.len() >= block {
            self.flush_partition(p)?;
        }
        Ok(())
    }

    fn flush_partition(&mut self, p: usize) -> Result<()> {
        let buf = &mut self.bufs[p];
        if buf.data.is_empty() {
            return Ok(());
        }
        let Some(file) = &self.file else {
            return Err(Error::internal("spill writer without a file"));
        };
        let data = self.shared.write(file, &buf.data)?;
        buf.data.clear();
        // One long record does not keep its memory.
        buf.data.shrink_to(self.shared.block * 2);
        let first = buf.first;
        self.push(p, first, data);
        Ok(())
    }

    fn push(&mut self, p: usize, major: u64, data: Data) {
        let b = Block {
            major,
            minor: self.shared.minor(),
            data,
        };
        match &mut self.split {
            Some(s) => s[p].push(b),
            None => {
                let mut f = self.shared.files();
                if f.blocks.is_empty() {
                    f.blocks.resize_with(FANOUT, Vec::new);
                }
                f.blocks[p].push(b);
            }
        }
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        (0..FANOUT).try_for_each(|p| self.flush_partition(p))
    }
}

impl Drop for Writer {
    /// A scan that failed leaves its last records for
    /// [`Spill::earlier_error`], without writing them.
    fn drop(&mut self) {
        if self.split.is_some() {
            return;
        }
        for p in 0..FANOUT {
            let buf = std::mem::take(&mut self.bufs[p]);
            if !buf.data.is_empty() {
                self.push(p, buf.first, Data::Mem(buf.data));
            }
        }
    }
}

/// Where the run in memory meets an error: in which parallel scan; scanning
/// its segments (0), merging their partial results (1), or folding rows
/// straight onto the groups after it (2); and the group's place.
type At = (usize, u8, u64, u64);

/// An error met in a replay and where the run in memory would have met it.
pub(super) struct Late {
    at: At,
    pub(super) error: Error,
}

impl Late {
    /// Whether the run in memory got as far as this error; the partial
    /// results of a scan are merged when all its segments are scanned.
    /// `done`: scans whose partial results were merged.
    pub(super) fn applies(&self, done: usize) -> bool {
        self.at.1 != 1 || self.at.0 < done
    }
}

/// Keep the earliest error of a row; any other error ends the query.
fn note(late: &mut Option<Late>, at: impl FnOnce() -> At, r: Result<usize>) -> Result<usize> {
    match r {
        Ok(n) => Ok(n),
        Err(error) if error.kind() == ErrorKind::InvalidInput => {
            let at = at();
            if late.as_ref().is_none_or(|l| at < l.at) {
                *late = Some(Late { at, error });
            }
            Ok(0)
        }
        Err(e) => Err(e),
    }
}

/// Groups of a partition and their places in first-seen order.
pub(super) struct Table {
    groups: GroupTable<AggState>,
    ranks: Vec<(u64, u64)>,
    /// Heap of the states.
    states: usize,
}

impl Table {
    fn new(n_aggs: usize, hasher: &ahash::RandomState) -> Self {
        Self {
            groups: GroupTable::with_hasher(n_aggs, hasher.clone()),
            ranks: Vec::new(),
            states: 0,
        }
    }

    fn bytes(&self) -> usize {
        self.groups.heap_bytes() + self.ranks.capacity() * 16 + self.states
    }

    /// Whether the table holds no group but that of `key`.
    fn only_holds(&self, key: &[u8]) -> bool {
        match self.groups.len() {
            0 => true,
            1 => self.groups.group(0).0 == key,
            _ => false,
        }
    }

    /// Bytes one more group of a `key`-byte key allocates.
    fn growth(&self, key: usize) -> usize {
        let ranks = if self.ranks.len() == self.ranks.capacity() {
            self.ranks.capacity().max(4) * 32
        } else {
            0
        };
        self.groups.growth_bytes(key) + ranks
    }

    fn insert(
        &mut self,
        hash: u64,
        key: &[u8],
        rank: (u64, u64),
        states: impl IntoIterator<Item = AggState>,
    ) -> usize {
        self.ranks.push(rank);
        let g = self.groups.insert(hash, key, states);
        let held = self.groups.group(g).1;
        self.states += held
            .iter()
            .map(|s| STATE_HEAP_BYTES + s.heap_bytes())
            .sum::<usize>();
        g
    }
}

/// Whether two tables hold no more than one group between them.
fn one_group(a: &GroupTable<AggState>, b: &GroupTable<AggState>) -> bool {
    match (a.len(), b.len()) {
        (1, 1) => a.group(0).0 == b.group(0).0,
        (n, m) => n + m <= 1,
    }
}

const ONE_GROUP: &str = "one group does not fit in memory";

/// Memory for states that hold values, which can outgrow everything else
/// between two looks at the tables.
struct Growth<'a> {
    acct: &'a mut Accountant,
    /// Bytes held, and how many of them are not in the tables.
    held: usize,
    beside: usize,
    shared: &'a Spill,
    level: u32,
    /// There is one group. It cannot be split: it may have all there is.
    alone: bool,
    /// Refused, and there are several groups: they must be split.
    full: bool,
}

impl Growth<'_> {
    fn ask(&mut self, n: usize) -> Result<()> {
        let bytes = self.held.saturating_add(n);
        if self.alone {
            let r = self.acct.set_usage(bytes as u64);
            return r.map_err(|e| refused(&e, self.shared.limit, ONE_GROUP));
        }
        let tables = bytes.saturating_sub(self.beside);
        self.full = !fits(self.acct, self.shared, tables, self.beside, self.level)?;
        if self.full {
            return Err(crate::exec::no_room());
        }
        Ok(())
    }

    /// Merge `b` into `a`; returns the heap growth.
    fn merge(&mut self, a: &mut AggState, b: &AggState) -> Result<usize> {
        let before = a.heap_bytes();
        a.merge(b, &mut |n| self.ask(n))?;
        let grown = a.heap_bytes().saturating_sub(before);
        self.held += grown;
        Ok(grown)
    }

    /// Fold what one row adds into `st`; returns the heap growth.
    fn fold(&mut self, st: &mut AggState, a: &Arg) -> Result<usize> {
        let grown = match (&mut *st, a) {
            (AggState::Values(_) | AggState::TopK(_), Arg::Value(v)) => {
                st.hold(&ArgRef::Val(v), &mut |n| self.ask(n))?.0
            }
            _ => fold(st, a)?,
        };
        self.held += grown;
        Ok(grown)
    }
}

fn fold(st: &mut AggState, a: &Arg) -> Result<usize> {
    match a {
        Arg::None => Ok(0),
        Arg::One => {
            st.update_count(1);
            Ok(0)
        }
        Arg::Hash(h) => Ok(st.insert_hash(*h)),
        Arg::Value(v) => st.update_ref(ArgRef::Val(v)),
    }
}

/// Does something with the groups of a replayed partition.
type Take<'t, 'q> = dyn FnMut(&mut Env<'q>, Table) -> Result<()> + 't;

impl<'q> Env<'q> {
    /// Replay every partition, handing its groups to `take`. Returns the
    /// query's error if a row's value caused one.
    pub(super) fn replay_all(&mut self, take: &mut Take<'_, 'q>) -> Result<Option<Late>> {
        let hasher = self.shared.hasher.clone();
        let parts = std::mem::take(&mut self.shared.files().blocks);
        self.shared.files().parts = None;
        let mut late = None;
        for blocks in parts {
            if !blocks.is_empty() {
                self.partition(blocks, 0, &hasher, &mut late, take)?;
            }
        }
        Ok(late)
    }

    fn partition(
        &mut self,
        mut blocks: Vec<Block>,
        level: u32,
        hasher: &ahash::RandomState,
        late: &mut Option<Late>,
        take: &mut Take<'_, 'q>,
    ) -> Result<()> {
        blocks.sort_by_key(|b| (b.major, b.minor));
        if let Some(t) = self.replay(&blocks, level, hasher, late)? {
            drop(blocks);
            add(&self.shared.counters.partitions, 1);
            return take(self, t);
        }
        if level == MAX_LEVEL {
            return Err(Error::limit_exceeded(format!(
                "MEMORY_LIMIT_EXCEEDED: groups of an aggregation do not fit in memory even after \
                 splitting them {MAX_LEVEL} times (query limit {} bytes)",
                self.opts.max_memory_bytes
            )));
        }
        add(&self.shared.counters.splits, 1);
        for part in self.split(blocks, level + 1, hasher)? {
            if !part.is_empty() {
                self.partition(part, level + 1, hasher, late, take)?;
            }
        }
        Ok(())
    }

    /// Distribute a partition's records over those of the next level.
    fn split(
        &mut self,
        blocks: Vec<Block>,
        level: u32,
        hasher: &ahash::RandomState,
    ) -> Result<Vec<Vec<Block>>> {
        let shared = Arc::clone(&self.shared);
        let split = Some((0..FANOUT).map(|_| Vec::new()).collect());
        let mut w = Writer::new(&shared, level, 0, shared.store.create()?, split);
        for b in blocks {
            let data = shared.read(&b)?;
            let mut d = Decoder::new(&data, "spill block");
            while let Some(r) = Record::next(&mut d)? {
                match r {
                    Record::Context(major, direct) => w.context(major, direct)?,
                    Record::Group {
                        op,
                        rank,
                        key,
                        body,
                    } => w.record(op, key_hash(hasher, key), rank, key, |e| {
                        e.put_raw(body);
                    })?,
                }
            }
        }
        w.flush()?;
        Ok(w.split.take().unwrap_or_default())
    }

    /// The groups of a partition, or `None` if they do not fit in memory.
    fn replay(
        &mut self,
        blocks: &[Block],
        level: u32,
        hasher: &ahash::RandomState,
        late: &mut Option<Late>,
    ) -> Result<Option<Table>> {
        let aggs = &self.plan.aggregates;
        let n_aggs = aggs.len();
        let holds = aggs.iter().any(|(f, _)| holds_values(f));
        let shared = Arc::clone(&self.shared);
        let mut all = Table::new(n_aggs, hasher);
        // The partial result of the segment being read, when rows of it were
        // written.
        let mut part = Table::new(n_aggs, hasher);
        let (mut major, mut direct) = (0, false);
        for b in blocks {
            let data = shared.read(b)?;
            let mut d = Decoder::new(&data, "spill block");
            while let Some(r) = Record::next(&mut d)? {
                let (op, rank, key, body) = match r {
                    Record::Context(m, dir) => {
                        if (m, dir) != (major, direct) {
                            let done = std::mem::replace(&mut part, Table::new(n_aggs, hasher));
                            if !self.merge_part(&mut all, done, level, late)? {
                                return Ok(None);
                            }
                            (major, direct) = (m, dir);
                        }
                        continue;
                    }
                    Record::Group {
                        op,
                        rank,
                        key,
                        body,
                    } => (op, rank, key, body),
                };
                let hash = key_hash(hasher, key);
                let mut body = Decoder::new(body, "spill record");
                let beside = data.len() + self.rows_mem;
                let mut growth = Growth {
                    held: match holds {
                        true => all.bytes() + part.bytes() + beside,
                        false => 0,
                    },
                    alone: holds && [&all, &part].iter().all(|t| t.only_holds(key)),
                    acct: &mut self.acct,
                    beside,
                    shared: &shared,
                    level,
                    full: false,
                };
                let whole = direct || op == Op::Closed;
                let other = if whole { part.bytes() } else { all.bytes() };
                let t = if whole { &mut all } else { &mut part };
                let mut g = t.groups.find(hash, key);
                if g.is_none() {
                    let grow = t.growth(key.len());
                    if grow > 0
                        && !fits(
                            growth.acct,
                            &shared,
                            t.bytes() + other + grow,
                            beside,
                            level,
                        )?
                    {
                        return Ok(None);
                    }
                }
                if op == Op::Row {
                    let g = *g.get_or_insert_with(|| {
                        let new = aggs.iter().map(|(f, _)| AggState::new(*f));
                        t.insert(hash, key, (major, rank), new)
                    });
                    let at = || {
                        (
                            shared.scan_of(major),
                            if direct { 2 } else { 0 },
                            major,
                            rank,
                        )
                    };
                    for st in t.groups.states_mut(g) {
                        let a = codec::get_arg(&mut body)?;
                        let r = growth.fold(st, &a);
                        if growth.full {
                            return Ok(None);
                        }
                        t.states += note(late, at, r)?;
                    }
                } else {
                    let mut states = Vec::with_capacity(n_aggs);
                    for (f, _) in aggs {
                        let st = codec::get_state(&mut body, *f, &mut |n| growth.ask(n));
                        if growth.full {
                            return Ok(None);
                        }
                        let st = st?;
                        growth.held += st.heap_bytes();
                        states.push(st);
                    }
                    match g {
                        Some(g) => {
                            let at = || (shared.scan_of(major), 1, major, rank);
                            for (a, b) in t.groups.states_mut(g).iter_mut().zip(&states) {
                                let r = growth.merge(a, b);
                                if growth.full {
                                    return Ok(None);
                                }
                                t.states += note(late, at, r)?;
                            }
                        }
                        None => {
                            t.insert(hash, key, (major, rank), states);
                        }
                    }
                }
                body.expect_end()?;
            }
            // States grow after they were let in.
            let held = all.bytes() + part.bytes();
            let beside = data.len() + self.rows_mem;
            if !fits(&mut self.acct, &shared, held, beside, level)? {
                if !one_group(&all.groups, &part.groups) {
                    return Ok(None);
                }
                // It cannot be split: it may have all there is.
                self.acct
                    .set_usage((held + beside) as u64)
                    .map_err(|e| refused(&e, shared.limit, ONE_GROUP))?;
            }
        }
        Ok(self.merge_part(&mut all, part, level, late)?.then_some(all))
    }

    /// Merge a segment's partial result into the groups, in its first-seen
    /// order. `false`: they do not fit in memory.
    fn merge_part(
        &mut self,
        all: &mut Table,
        mut part: Table,
        level: u32,
        late: &mut Option<Late>,
    ) -> Result<bool> {
        if all.groups.is_empty() {
            *all = part;
            return Ok(true);
        }
        let beside = self.rows_mem;
        let aggs = &self.plan.aggregates;
        let mut growth = Growth {
            held: all.bytes() + part.bytes() + beside,
            alone: one_group(&all.groups, &part.groups),
            acct: &mut self.acct,
            beside,
            shared: &self.shared,
            level,
            full: false,
        };
        let mut moved: Vec<AggState> = Vec::with_capacity(aggs.len());
        for g in 0..part.groups.len() {
            // Moved, not copied: a state can be as large as all else.
            let mine = part.groups.states_mut(g).iter_mut().zip(aggs);
            moved.extend(mine.map(|(st, (f, _))| std::mem::replace(st, AggState::new(*f))));
            let heap: usize = moved.iter().map(AggState::heap_bytes).sum();
            let (key, _) = part.groups.group(g);
            let (hash, rank) = (part.groups.hash_at(g), part.ranks[g]);
            if let Some(to) = all.groups.find(hash, key) {
                let at = || (self.shared.scan_of(rank.0), 1, rank.0, rank.1);
                for (a, b) in all.groups.states_mut(to).iter_mut().zip(moved.drain(..)) {
                    let r = growth.merge(a, &b);
                    if growth.full {
                        return Ok(false);
                    }
                    all.states += note(late, at, r)?;
                }
                growth.held -= heap;
                part.states -= heap;
                continue;
            }
            let grow = all.growth(key.len());
            if grow > 0
                && !fits(
                    growth.acct,
                    &self.shared,
                    all.bytes() + part.bytes() + grow,
                    beside,
                    level,
                )?
            {
                return Ok(false);
            }
            let before = all.bytes();
            all.insert(hash, key, rank, moved.drain(..));
            part.states -= heap + STATE_HEAP_BYTES * aggs.len();
            growth.held = growth.held + all.bytes() - before - heap;
        }
        Ok(true)
    }

    /// Turn the partitions into result rows, on disk as sorted runs if there
    /// are many.
    pub(super) fn finish_groups(&mut self, stats: &mut QueryStats) -> Result<()> {
        let mut table = HashTableStats {
            variant: "partitioned on disk",
            dense_batches: stats.dense_group_batches,
            ..HashTableStats::default()
        };
        let late = self.replay_all(&mut |env, t| {
            let s = t.groups.stats();
            table.groups += s.groups;
            table.capacity = table.capacity.max(s.capacity);
            table.resizes += s.resizes;
            table.bytes = table.bytes.max(s.bytes);
            note_estimates(stats, env.plan, &t.groups);
            env.output(&t)
        })?;
        stats.group_table = Some(table);
        late.map_or(Ok(()), |l| Err(l.error))
    }

    /// The result rows of a partition's groups that `HAVING` keeps.
    fn output(&mut self, t: &Table) -> Result<()> {
        let plan = self.plan;
        let table = t.bytes();
        let kept = match &plan.having {
            Some(h) => {
                let lists = held::having_bytes(plan, &t.groups);
                if lists > 0 {
                    self.reserve_row(table, lists)?;
                }
                let check = || self.shared.poll();
                Some(having::kept(h, &t.groups, plan.group_by.len(), check)?)
            }
            None => None,
        };
        let lists = held::lists(plan, true);
        for n in 0..kept.as_ref().map_or(t.groups.len(), Vec::len) {
            if n % 1024 == 0 {
                self.shared.poll()?;
            }
            let g = kept.as_ref().map_or(n, |k| k[n]);
            let (key, states) = t.groups.group(g);
            if !lists.is_empty() {
                self.reserve_row(table, held::list_bytes(&lists, states))?;
            }
            let keys = crate::groups::decode_keys(key, plan.group_by.len())?;
            let out: Vec<_> = plan
                .outputs
                .iter()
                .map(|o| match o {
                    OutputSource::Group(i) => keys[*i].clone(),
                    OutputSource::Agg(i) => states[*i].finish(),
                    OutputSource::Row(_) => None,
                })
                .collect();
            let keys = plan
                .order
                .iter()
                .map(|(s, _)| match s {
                    SortSource::Output(j) => out[*j].clone(),
                    SortSource::Hidden(_) => None,
                })
                .collect();
            // First-seen order decides ties, and everything without ORDER BY.
            let (major, rank) = t.ranks[g];
            let id = (major << 32 | rank >> 32, rank as u32);
            self.add_row(Row { out, keys, id }, table)?;
        }
        Ok(())
    }

    /// Rows counted so far, for the row limit.
    pub(super) fn total_rows(&self) -> u64 {
        self.shared.rows.load(Ordering::Relaxed) + self.rows.len() as u64
    }
}

/// Whether tables of `bytes` may be held next to `beside` bytes: a block and
/// the result rows so far. If not, the partition is split.
///
/// Other queries may hold what is missing. Smaller parts go on in what is
/// left, but there is no end to that when next to nothing is left: a part
/// that is small already waits, and then fails so that it can be retried.
fn fits(
    acct: &mut Accountant,
    shared: &Spill,
    bytes: usize,
    beside: usize,
    level: u32,
) -> Result<bool> {
    let limit = shared.limit;
    if bytes as u64 > limit / 2 {
        return Ok(false);
    }
    let usage = (bytes + beside) as u64;
    if acct.try_set_usage(usage) {
        return Ok(true);
    }
    let own = shared.budget.tracker.used() - acct.reserved() + usage;
    if own > limit || (bytes as u64 > limit / 16 && level < MAX_LEVEL) {
        return Ok(false);
    }
    acct.set_usage(usage)
        .map_err(|e| refused(&e, limit, "other queries hold the memory it needs"))?;
    Ok(true)
}

enum Record<'b> {
    Context(u64, bool),
    Group {
        op: Op,
        rank: u64,
        key: &'b [u8],
        body: &'b [u8],
    },
}

impl<'b> Record<'b> {
    fn next(d: &mut Decoder<'b>) -> Result<Option<Self>> {
        if d.is_empty() {
            return Ok(None);
        }
        let op = match d.get_u8()? {
            CONTEXT => return Ok(Some(Record::Context(d.get_uvarint()?, d.get_u8()? != 0))),
            1 => Op::Closed,
            2 => Op::Open,
            3 => Op::Row,
            _ => return Err(Error::corruption("spill block", "unknown record")),
        };
        let n = d.get_u32()? as usize;
        let mut r = Decoder::new(d.get_raw(n)?, "spill record");
        let rank = r.get_uvarint()?;
        let key = r.get_bytes(n)?;
        let body = r.get_raw(r.remaining())?;
        Ok(Some(Record::Group {
            op,
            rank,
            key,
            body,
        }))
    }
}
