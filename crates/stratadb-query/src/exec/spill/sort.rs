//! Sorting on disk: sorted runs and their merge.
//!
//! A run is a sorted piece of the rows in scan order, so merging runs in that
//! order, ties going to the earlier run, is the stable sort of the whole. At
//! most [`MAX_FAN_IN`] runs are read at once, fewer when their blocks would
//! take too much memory; more are merged in passes, neighbours first.

use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{Error, Result};

use super::{add, codec, refused, Block, Env, Spill};
use crate::exec::{cmp_position, row_size, QueryStats, Row, STREAM_BLOCK_ROWS};
use crate::plan::Plan;
use crate::sort::LoserTree;

const MAX_FAN_IN: usize = 64;

pub(super) struct Run {
    /// Place in scan order.
    at: (u64, u64),
    blocks: Vec<Block>,
    /// Its largest block.
    largest: usize,
}

impl Spill {
    /// Write rows already sorted (and cut to the query's `LIMIT`) as a run.
    /// Rows of a result that has too many are only counted.
    pub(super) fn write_run(&self, plan: &Plan, major: u64, rows: Vec<Row>) -> Result<()> {
        let total = self.rows.fetch_add(rows.len() as u64, Ordering::Relaxed) + rows.len() as u64;
        let file = {
            let mut f = self.files();
            if self.max_rows.is_some_and(|m| total > m as u64) {
                f.doomed = true;
                f.sorted.clear();
                f.runs = None;
            }
            if f.doomed {
                return Ok(());
            }
            match &f.runs {
                Some(r) => Arc::clone(r),
                None => Arc::clone(f.runs.insert(self.store.create()?)),
            }
        };
        let mut w = RunWriter::new(self, plan, major, file);
        for r in rows {
            w.push(&r)?;
        }
        let run = w.finish()?;
        let mut f = self.files();
        if !f.doomed {
            f.sorted.push(run);
        }
        Ok(())
    }

    /// Rows of the query are on disk, or were dropped as too many.
    pub(super) fn has_runs(&self) -> bool {
        let f = self.files();
        f.runs.is_some() || f.doomed
    }
}

struct RunWriter<'s> {
    spill: &'s Spill,
    plan: &'s Plan,
    file: Arc<dyn stratadb_common::spill::SpillFile>,
    buf: Encoder,
    run: Run,
}

impl<'s> RunWriter<'s> {
    fn new(
        spill: &'s Spill,
        plan: &'s Plan,
        major: u64,
        file: Arc<dyn stratadb_common::spill::SpillFile>,
    ) -> Self {
        Self {
            spill,
            plan,
            file,
            buf: Encoder::with_capacity(spill.block),
            run: Run {
                at: (major, spill.minor()),
                blocks: Vec::new(),
                largest: 0,
            },
        }
    }

    fn push(&mut self, r: &Row) -> Result<()> {
        codec::put_row(&mut self.buf, self.plan, r);
        if self.buf.len() >= self.spill.block {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let mut buf = std::mem::take(&mut self.buf).into_inner();
        let data = self.spill.write(&self.file, &buf)?;
        self.run.largest = self.run.largest.max(buf.len());
        self.run.blocks.push(Block {
            major: self.run.at.0,
            minor: self.run.blocks.len() as u64,
            data,
        });
        buf.clear();
        buf.shrink_to(self.spill.block * 2);
        self.buf = Encoder::from_vec(buf);
        Ok(())
    }

    fn finish(mut self) -> Result<Run> {
        self.flush()?;
        add(&self.spill.counters.runs, 1);
        Ok(self.run)
    }
}

/// Reads a run's rows in order; an error ends it and is left in `failed`.
struct Cursor<'m, 'q> {
    env: &'m Env<'q>,
    blocks: std::vec::IntoIter<Block>,
    data: Vec<u8>,
    pos: usize,
    failed: &'m RefCell<Option<Error>>,
}

impl Cursor<'_, '_> {
    fn read(&mut self) -> Result<Option<Row>> {
        while self.pos == self.data.len() {
            let Some(b) = self.blocks.next() else {
                return Ok(None);
            };
            self.data = self.env.shared.read(&b)?;
            self.pos = 0;
        }
        let mut d = Decoder::new(&self.data[self.pos..], "spill block");
        let r = codec::get_row(&mut d, self.env.plan)?;
        self.pos += d.position();
        Ok(Some(r))
    }
}

impl Iterator for Cursor<'_, '_> {
    type Item = Row;

    fn next(&mut self) -> Option<Row> {
        self.read().unwrap_or_else(|e| {
            self.failed.borrow_mut().get_or_insert(e);
            None
        })
    }
}

impl Env<'_> {
    /// Hold a result row of an aggregation, or put the rows held on disk as a
    /// run. `table`: bytes of the groups it is made from.
    pub(super) fn add_row(&mut self, r: Row, table: usize) -> Result<()> {
        self.rows_mem += row_size(&r);
        self.rows.push(r);
        if let Some(k) = self.keep {
            if self.rows.len() > k.saturating_mul(2).max(1024) {
                self.sort_rows();
            }
        }
        let most = self.shared.limit / 4;
        if self.rows_mem as u64 > most || !self.acct.try_set_usage((table + self.rows_mem) as u64) {
            self.write_rows()?;
        }
        Ok(())
    }

    /// Reserve `n` bytes for the lists of the next result row, on top of the
    /// rows held, which go to disk first if there is no room.
    pub(super) fn reserve_row(&mut self, table: usize, n: usize) -> Result<()> {
        if self
            .acct
            .try_set_usage((table + self.rows_mem).saturating_add(n) as u64)
        {
            return Ok(());
        }
        if !self.rows.is_empty() {
            self.write_rows()?;
        }
        let what = "one row of the result does not fit in memory";
        self.acct
            .set_usage(table.saturating_add(n) as u64)
            .map_err(|e| refused(&e, self.shared.limit, what))
    }

    fn sort_rows(&mut self) {
        let normalized = self.opts.enable_normalized_sort && self.sorted();
        super::super::sort_keep(&mut self.rows, &self.plan.order, self.keep, normalized);
        self.rows_mem = self.rows.iter().map(row_size).sum();
    }

    fn write_rows(&mut self) -> Result<()> {
        self.sort_rows();
        let rows = std::mem::take(&mut self.rows);
        self.rows_mem = 0;
        let shared = Arc::clone(&self.shared);
        shared.write_run(self.plan, 0, rows)
    }

    /// Merge the runs into the query's result: sent to the stream if there is
    /// one, else kept in `self.rows`.
    pub(super) fn merge(&mut self, paged: bool, stats: &mut QueryStats) -> Result<()> {
        let shared = Arc::clone(&self.shared);
        let analyze = self.plan.explain == crate::ast::ExplainMode::Analyze;
        let total = usize::try_from(self.total_rows()).unwrap_or(usize::MAX);
        let want = self.keep.map_or(total, |k| k.min(total));
        if want > self.opts.max_result_rows && !analyze && !paged {
            return Err(Error::limit_exceeded(format!(
                "result has more than {} rows; add a LIMIT or paginate",
                self.opts.max_result_rows
            )));
        }
        if !shared.has_runs() {
            self.sort_rows();
            return Ok(());
        }
        if !self.rows.is_empty() {
            self.write_rows()?;
        }
        self.acct.trim(0);
        let mut runs = std::mem::take(&mut shared.files().sorted);
        shared.files().runs = None;
        runs.sort_by_key(|r| r.at);
        let most = (shared.limit / 4) as usize;
        loop {
            let largest = runs.iter().map(|r| r.largest).max().unwrap_or(0);
            let fan_in = (most / largest.max(1)).clamp(2, MAX_FAN_IN);
            let blocks = (runs.len().min(fan_in) * largest) as u64;
            self.acct.set_usage(blocks).map_err(|e| self.too_big(&e))?;
            if runs.len() <= fan_in {
                return self.emit(runs, want, analyze, paged, stats);
            }
            add(&shared.counters.passes, 1);
            let file = shared.store.create()?;
            let mut next = Vec::with_capacity(runs.len().div_ceil(fan_in));
            let mut rest = runs.into_iter();
            loop {
                let group: Vec<Run> = rest.by_ref().take(fan_in).collect();
                let Some(first) = group.first() else { break };
                let mut w = RunWriter::new(&shared, self.plan, first.at.0, Arc::clone(&file));
                self.merged(group, |r| w.push(&r))?;
                next.push(w.finish()?);
            }
            runs = next;
        }
    }

    /// Hand the rows of `runs` to `take`, in order, up to the query's
    /// `LIMIT`.
    fn merged(&self, runs: Vec<Run>, mut take: impl FnMut(Row) -> Result<()>) -> Result<()> {
        let failed = RefCell::new(None);
        let cursors: Vec<Cursor<'_, '_>> = runs
            .into_iter()
            .map(|r| Cursor {
                env: self,
                blocks: r.blocks.into_iter(),
                data: Vec::new(),
                pos: 0,
                failed: &failed,
            })
            .collect();
        let order = &self.plan.order;
        let mut tree = LoserTree::new(cursors, |a: &Row, b: &Row| {
            cmp_position(order, (&a.keys, a.id), (&b.keys, b.id))
        });
        let mut left = self.keep.unwrap_or(usize::MAX);
        while left > 0 {
            let row = tree.pop();
            // A run that failed looks finished: no row after that counts.
            if let Some(e) = failed.borrow_mut().take() {
                return Err(e);
            }
            let Some(row) = row else { break };
            take(row)?;
            left -= 1;
        }
        Ok(())
    }

    /// The last merge.
    fn emit(
        &mut self,
        runs: Vec<Run>,
        want: usize,
        analyze: bool,
        paged: bool,
        stats: &mut QueryStats,
    ) -> Result<()> {
        let sink = self.opts.stream.clone();
        let mut acct = self.shared.accountant(self.opts.memory_wait);
        let mut rows: Vec<Row> = Vec::new();
        let (mut mem, mut sent, mut seen) = (0usize, 0u64, 0usize);
        let stream_at = (self.shared.limit / 16) as usize;
        self.merged(runs, |mut r| {
            seen += 1;
            if analyze {
                return Ok(());
            }
            if !paged {
                r.keys = Vec::new(); // only a page's cursor needs them
            }
            mem += row_size(&r);
            rows.push(r);
            acct.set_usage(mem as u64).map_err(|e| self.too_big(&e))?;
            // Long rows are sent before there are too many to hold.
            if rows.len() < STREAM_BLOCK_ROWS && mem < stream_at {
                return Ok(());
            }
            if let Some(sink) = &sink {
                sent += rows.len() as u64;
                mem = 0;
                sink.send(rows.drain(..).map(|r| r.out).collect())?;
            }
            Ok(())
        })?;
        if seen != want {
            return Err(Error::internal(format!(
                "merged {seen} of {want} spilled rows"
            )));
        }
        self.acct = acct;
        stats.rows_streamed += sent;
        (self.rows, self.rows_mem) = (rows, mem);
        Ok(())
    }

    fn too_big(&self, e: &Error) -> Error {
        let what = "the sorted result itself does not fit in memory; request it as a stream or in \
                    pages, or add a LIMIT";
        refused(e, self.shared.limit, what)
    }
}
