//! Budgeted executor over a tenant-scoped storage [`Snapshot`] (spec §13.5, §13.6).
//!
//! Data flows as columnar batches from storage [`ScanSource`]s (segments and
//! memtable chunks alike, spec STRATA-ARCH-01-003): the executor states which
//! columns and attribute keys it needs and never sees a file format. The filter, projection, grouping and sort keys are
//! evaluated per row over a batch.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use stratadb_common::codec::Encoder;
use stratadb_common::memory::{Accountant, MemoryTracker, Reservation, DEFAULT_BATCH_BYTES};
use stratadb_common::{Error, ErrorKind, Result, TenantId};
use stratadb_schema::column::{ColumnData, ColumnId, RawValues, Scope, StrColumn};
use stratadb_schema::text::TextColumn;
use stratadb_schema::{Severity, Value};
use stratadb_storage::scan::{ColumnRequest, Pruned, ReadHint, ScanSource};
use stratadb_storage::Snapshot;

use crate::args::ArgRef;
use crate::ast::{AggFunc, CmpOp, ColumnRef, ExplainMode, Expr, Slot, Table};
use crate::eval::{self, Datum, Truth};
use crate::having;
use crate::page::{self, Cursor};
use crate::plan::{OutputSource, Plan, SortSource};

mod coded;
mod fold;
mod held;
mod late;
mod spill;

/// Per-query resource budget and switches. Defaults are conservative.
#[derive(Debug, Clone)]
pub struct QueryOptions {
    pub timeout: Duration,
    pub max_rows_scanned: u64,
    pub max_result_rows: usize,
    /// Memory limit of the query: result rows, aggregation groups and the
    /// column batches being scanned (reserved before they are read).
    pub max_memory_bytes: usize,
    /// Parent tracker of the query's memory (tenant / query pool, spec
    /// VIII.5.2). `None`: the query is accounted on its own.
    pub memory: Option<Arc<MemoryTracker>>,
    /// How long a reservation may wait for memory to be released before the
    /// query fails with `MEMORY_LIMIT_EXCEEDED` (0 = fail fast).
    pub memory_wait: Duration,
    pub cancel: Option<Arc<AtomicBool>>,
    /// Segment pruning by statistics. Disabling it must never change results.
    pub enable_pruning: bool,
    /// Vectorized filter evaluation (typed kernels, selection vectors).
    /// Disabling it must never change results.
    pub enable_vectorized: bool,
    /// Read only the referenced attribute keys (shredded chunks or a
    /// projection of the residual map chunk) instead of whole maps when a
    /// query names specific keys. Disabling it must never change results.
    pub enable_map_projection: bool,
    /// Answer global `count(*)` / `min` / `max(event_time)` from segment and
    /// chunk metadata where the filter provably covers a source (spec
    /// STRATA-SYS-09-006/007). Disabling it must never change results.
    pub enable_metadata_aggregates: bool,
    /// Aggregate through dense code arrays when every group key is a
    /// dictionary or byte code column (STRATA-SYS-09-008). Disabling it must
    /// never change results (rows or their order).
    pub enable_dense_groups: bool,
    /// Sort through normalized keys (radix or pdqsort over a permutation),
    /// sort each segment's rows on its scan worker and merge the sorted
    /// runs with a loser tree (STRATA-SYS-14-001/002/006). Disabling it
    /// must never change results (rows or their order).
    pub enable_normalized_sort: bool,
    /// `ORDER BY ... LIMIT k`: once `k` rows are held, skip rows that sort
    /// strictly after the k-th before building their outputs; the bound is
    /// shared by all scan workers (STRATA-SYS-14-003). Disabling it must
    /// never change results.
    pub enable_topk_bound: bool,
    /// Per-segment partial aggregate cache shared across queries (spec
    /// STRATA-ARCH-09-002/003; `None`: off). With a cache, aggregates are
    /// always computed as per-segment partials merged in segment order (as
    /// parallel scans are), and cached partials merge exactly like fresh
    /// ones: results do not depend on hits or misses.
    pub partial_cache: Option<Arc<crate::partial_cache::PartialCache>>,
    /// Whole-query result cache (spec STRATA-ARCH-09-001; `None`: off) and
    /// this query's opt-in: use a cached result no older than this TTL, and
    /// cache this one (`None`: neither). See `result_cache`.
    pub result_cache: Option<Arc<crate::result_cache::ResultCache>>,
    pub result_cache_ttl: Option<Duration>,
    /// Stream result rows (spec STRATA-SYS-06-002): unsorted row queries
    /// hand rows to the sink in blocks of [`STREAM_BLOCK_ROWS`] as the scan
    /// produces them, and the output then holds only the rows not yet
    /// handed over. The sink may block, which pauses the scan
    /// (backpressure); an error from it stops the query. Sorted and
    /// aggregate queries, which must see every row first, are unaffected
    /// (the caller streams their output).
    pub stream: Option<StreamSink>,
    /// `ORDER BY event_time [ASC|DESC] LIMIT k`: read sources best-first by
    /// their time ranges and stop when the k-th row beats every remaining
    /// source (STRATA-SYS-14-004). Disabling it must never change results.
    pub enable_ordered_scan: bool,
    /// Estimate the filter's output rows and the aggregation groups from
    /// statistics and value distributions (STRATA-SYS-12-003, ADR-0049),
    /// reported in [`QueryStats`] and EXPLAIN. Never changes results.
    pub enable_estimates: bool,
    /// Seed the vectorized filter's initial conjunct order with the
    /// estimated selectivities (otherwise each unmeasured conjunct is
    /// assumed to keep half its rows). Never changes results.
    pub enable_filter_priors: bool,
    /// Read aggregate arguments in place instead of evaluating each row
    /// into an owned value: `count(x)` tests presence and
    /// `approx_count_distinct(x)` hashes (dictionary entries once per
    /// batch; ADR-0051); `sum`/`avg`/`min`/`max` borrow the value, and
    /// `min`/`max` clone it only when it replaces the current one
    /// (ADR-0052). Never changes results or errors.
    pub enable_arg_refs: bool,
    /// Size aggregation group tables from the estimated group count
    /// (`est_groups`) before the scan, so they do not grow by doubling and
    /// rehashing (ADR-0055). Bounded and optional: the reservation is
    /// charged to the query and skipped when it does not fit. Never changes
    /// results.
    pub enable_group_presize: bool,
    /// Read the columns that decide which rows a query keeps (the filter's,
    /// then the first sort key of `ORDER BY ... LIMIT k`) before the others,
    /// and the others only for the rows kept. Never changes results.
    pub enable_late_materialization: bool,
    /// Read string-valued bodies and attribute keys as spans of the decoded
    /// chunk instead of one owned value per row. Never changes results.
    pub enable_text_columns: bool,
    pub parse_limits: crate::parser::ParseLimits,
    /// Worker threads for scanning segments (sorted and aggregate queries;
    /// spec §13.5). 1 = sequential. Results are merged in segment order, so
    /// rows and groups match a sequential scan; float `sum`/`avg` may differ
    /// in the last bits (different addition order), deterministically.
    /// This is an upper bound: the cost-based degree of parallelism
    /// (`target_ms_per_worker`) usually picks fewer for small scans.
    pub parallelism: usize,
    /// Estimated single-core CPU milliseconds of scan work per worker
    /// (STRATA-SYS-11-008: 5 ms for interactive queries). `0` disables the
    /// estimate and always uses `parallelism` workers.
    pub target_ms_per_worker: f64,
    /// The query's work class (spec VIII.11.1), shared with its scan-pool
    /// tasks so a demotion applies at their next morsel boundary. `None`:
    /// `normal`.
    pub class: Option<Arc<stratadb_common::workload::ClassCell>>,
    /// Where a `GROUP BY` or `ORDER BY` that outgrows its memory limit
    /// continues on disk (ADR-0066). `None`: it fails with the limit error.
    /// Never changes results.
    pub spill: Option<Arc<dyn stratadb_common::spill::SpillStore>>,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            max_rows_scanned: 100_000_000,
            max_result_rows: 100_000,
            max_memory_bytes: 256 * 1024 * 1024,
            memory: None,
            memory_wait: Duration::ZERO,
            cancel: None,
            enable_pruning: true,
            enable_vectorized: true,
            enable_map_projection: true,
            enable_metadata_aggregates: true,
            enable_dense_groups: true,
            enable_normalized_sort: true,
            enable_topk_bound: true,
            partial_cache: None,
            result_cache: None,
            result_cache_ttl: None,
            stream: None,
            enable_ordered_scan: true,
            enable_estimates: true,
            enable_filter_priors: true,
            enable_arg_refs: true,
            enable_group_presize: true,
            enable_late_materialization: true,
            enable_text_columns: true,
            parse_limits: Default::default(),
            // Effective CPUs: cgroup quota and cpuset applied
            // (STRATA-SYS-02-028).
            parallelism: stratadb_common::threads::effective_cpus().min(8),
            target_ms_per_worker: TARGET_MS_PER_WORKER,
            class: None,
            spill: None,
        }
    }
}

/// The aggregation hash table of a query (STRATA-SYS-09-011).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HashTableStats {
    pub variant: &'static str,
    pub groups: usize,
    /// Groups held before the next growth (load factor 7/8).
    pub capacity: usize,
    /// Capacity doublings of the final table (per-segment partial tables of
    /// parallel scans are not counted).
    pub resizes: u64,
    /// Heap bytes of the table, its key arena and state arrays.
    pub bytes: usize,
    /// Batches aggregated through a dense code array (all workers).
    pub dense_batches: u64,
}

/// Execution statistics (EXPLAIN ANALYZE and API responses).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryStats {
    pub segments_total: usize,
    pub segments_pruned_time: usize,
    pub segments_pruned_keys: usize,
    pub segments_pruned_severity: usize,
    pub segments_pruned_bloom: usize,
    /// Segments skipped because a trigram filter excludes a `LIKE` pattern.
    pub segments_pruned_ngram: usize,
    /// Segments skipped because a pagination cursor excludes all their rows.
    pub segments_pruned_cursor: usize,
    /// Segments skipped because their column statistics rule out a
    /// comparison or `IN` list (spec STRATA-ARCH-08-007, ADR-0048).
    pub segments_pruned_stats: usize,
    /// Sources not read because their best possible first sort key sorts
    /// after the query-wide top-k bound (spec STRATA-SYS-14-003; all
    /// workers).
    pub sources_skipped_by_bound: u64,
    /// Segment-scope reads served from shredded attribute columns.
    pub shredded_reads: u64,
    /// Indexes that pruned at least one segment (e.g. `bloom(trace_id)`).
    pub indexes_used: Vec<String>,
    pub segments_scanned: usize,
    pub memory_rows_scanned: u64,
    /// Memtable chunk windows skipped by their zone maps (time, severity).
    pub memory_chunks_pruned: u64,
    pub rows_scanned: u64,
    pub rows_matched: u64,
    pub bytes_read: u64,
    pub peak_memory_bytes: usize,
    pub early_stop: bool,
    /// Execution time (scan to result rows), excluding parse and plan.
    pub elapsed: Duration,
    /// Parse time (spec VIII.1.4 / STRATA-SYS-01-007: reported separately).
    pub parse: Duration,
    /// Plan (bind + optimize) time, reported separately from execution.
    pub plan: Duration,
    /// Workers that scanned at least one segment (this thread + pool tasks;
    /// 0 = no segment scan, 1 = sequential).
    pub scan_workers: usize,
    /// Pool tasks requested for this scan (the pool grants fewer when busy).
    pub scan_tasks_queued: usize,
    /// Estimated single-core CPU ms of the segment scan (drives the degree
    /// of parallelism, STRATA-SYS-11-008).
    pub est_cpu_ms: f64,
    /// CPU time of the query: the executing thread (parse, plan, scan,
    /// merge) plus the scan-pool workers that helped (STRATA-SYS-13-009),
    /// minus `cpu_lent`.
    pub cpu: Duration,
    /// CPU the executing thread spent running higher-class queries' morsels
    /// at its own morsel boundaries (spec VIII.11.1 preemption); not part
    /// of this query's `cpu`.
    pub cpu_lent: Duration,
    /// The final aggregation hash table (EXPLAIN ANALYZE,
    /// STRATA-SYS-09-011); `None` for row queries.
    pub group_table: Option<HashTableStats>,
    /// Column batches aggregated through a dense code array (dictionary or
    /// byte group keys, STRATA-SYS-09-008).
    pub dense_group_batches: u64,
    /// Segment columns served from the decoded column cache (ADR-0042).
    pub column_cache_hits: u64,
    /// Sources (segments, memtable windows) never read because the k-th row
    /// of an `ORDER BY event_time ... LIMIT k` already beat their whole time
    /// range (STRATA-SYS-14-004).
    pub sources_skipped_by_order: u64,
    /// Sorted runs (one per scanned segment) merged by the loser tree
    /// instead of being concatenated and re-sorted (STRATA-SYS-14-001).
    pub sort_runs_merged: u64,
    /// Rows of an `ORDER BY ... LIMIT k` query skipped before their outputs
    /// were built, because they sort after the query-wide k-th row
    /// (STRATA-SYS-14-003; all workers).
    pub topk_rows_skipped: u64,
    /// Segments whose aggregate partial came from the partial cache instead
    /// of a scan, and the rows those scans would have read
    /// (STRATA-ARCH-09-002; not included in `rows_scanned`).
    pub partials_from_cache: u64,
    pub rows_from_cache: u64,
    /// The whole result came from the result cache (ADR-0046); the age of
    /// the cached result. `rows_from_cache` then counts the rows its
    /// original execution scanned or took from cached partials.
    pub result_from_cache: bool,
    pub result_cache_age: Duration,
    /// Rows handed to [`QueryOptions::stream`] during the scan (not in
    /// `QueryOutput::rows`).
    pub rows_streamed: u64,
    /// Times a conjunction of the vectorized filter changed its evaluation
    /// order from observed cost and selectivity (STRATA-SYS-08-019; all
    /// workers).
    pub filter_reorders: u64,
    /// Sources (segments, memtable chunk windows) whose contribution was
    /// answered from metadata without reading columns (STRATA-SYS-09-006).
    pub sources_from_metadata: u64,
    /// Morsel boundaries at which the executing thread yielded to
    /// higher-class work instead of scanning (spec VIII.11.1).
    pub scan_yields: u64,
    /// The table read (`logs`, `system.query_log`).
    pub table: &'static str,
    /// Peak memory reserved by the query on its tracker (operator state and
    /// column batches, in reservation batches).
    pub memory_reserved_peak: u64,
    /// Estimated rows the filter passes, over the sources scanned
    /// (STRATA-SYS-12-003/004; compare with `rows_matched`). `None` when
    /// estimates are off or the query was not run.
    pub est_rows_matched: Option<u64>,
    /// Estimated aggregation groups (compare with `group_table.groups`).
    /// `None` for row queries and keys that cannot be estimated.
    pub est_groups: Option<u64>,
    /// Share of the scanned rows whose estimate came from their source's
    /// own statistics; the rest used table-wide averages or defaults.
    pub est_coverage: f64,
    /// Time spent estimating (part of `elapsed`).
    pub estimate_time: Duration,
    /// `approx_count_distinct` results that are estimates: groups whose
    /// distinct values exceeded the exact range (ADR-0050). 0 means every
    /// value returned is exact.
    pub distinct_estimated: u64,
    /// `approx_quantile` results that are estimates (more than 256 values
    /// in the group; within 1% relative error), and how many of those had
    /// folded bins, which voids the bound for the smallest magnitudes
    /// (ADR-0056). 0 means every value returned is exact.
    pub quantile_estimated: u64,
    pub quantile_folded: u64,
    /// Different values held by the `count(DISTINCT x)` results, summed over
    /// groups and functions (ADR-0064).
    pub distinct_values_held: u64,
    /// `approx_top_k` results that are estimates: groups with more different
    /// values than counters (ADR-0065). 0 means every count is exact.
    pub top_k_estimated: u64,
    /// Aggregate arguments read in place, per batch and aggregate
    /// (ADR-0051/0052): column arguments of any aggregate, without
    /// evaluating each row into an owned value.
    pub args_in_place: u64,
    /// Groups the aggregation tables were sized for before the scan, summed
    /// over the query's tables (ADR-0055); 0 when none was presized.
    pub groups_presized: u64,
    /// Rows read in full by late materialization: of the rows its sources
    /// hold, those left after the filter and the top-k test. 0 when every
    /// source was read in one go.
    pub rows_materialized: u64,
    /// Planned only (`EXPLAIN` without `ANALYZE`): there are no actual
    /// counts to compare an estimate with.
    pub not_run: bool,
    /// Bytes written to temporary files (ADR-0066), and the time spent
    /// writing and reading them, summed over the workers. 0: in memory.
    pub spill_bytes: u64,
    pub spill_time: Duration,
    /// Partitions of groups aggregated from disk, and how many partitions
    /// had to be split again to fit.
    pub spill_partitions: u64,
    pub spill_splits: u64,
    /// Sorted runs written, and merges of runs before the last one.
    pub spill_runs: u64,
    pub spill_merge_passes: u64,
}

impl QueryStats {
    /// Q-errors of the filter (`rows_matched`) and group estimates against
    /// the actual counts (STRATA-SYS-12-004). `None` when not estimated, or
    /// when the actual count is incomplete by design: a `LIMIT` stopped the
    /// scan or skipped rows, or rows came from a cache instead of a scan.
    pub fn estimate_q_errors(&self) -> (Option<f64>, Option<f64>) {
        let cut = self.early_stop
            || self.sources_skipped_by_order > 0
            || self.sources_skipped_by_bound > 0
            || self.topk_rows_skipped > 0
            || self.partials_from_cache > 0
            || self.result_from_cache
            || self.not_run;
        if cut {
            return (None, None);
        }
        let filter = self.est_rows_matched.map(|e| q_error(e, self.rows_matched));
        let groups = self
            .est_groups
            .zip(self.group_table.as_ref())
            .map(|(e, h)| q_error(e, h.groups as u64));
        (filter, groups)
    }

    /// Q-error of the plan-time estimate of the rows to scan
    /// ([`Estimate::rows`] plus [`Estimate::memory_rows`]) against those it
    /// scanned or a cache had scanned for it. `None` when the query was only
    /// planned.
    pub fn scan_q_error(&self, estimated: u64) -> Option<f64> {
        let actual = self.rows_scanned + self.rows_from_cache;
        (!self.not_run).then(|| q_error(estimated, actual))
    }

    /// Segments skipped from metadata before reading, for any reason.
    pub fn segments_pruned(&self) -> usize {
        self.segments_pruned_time
            + self.segments_pruned_keys
            + self.segments_pruned_severity
            + self.segments_pruned_bloom
            + self.segments_pruned_ngram
            + self.segments_pruned_stats
            + self.segments_pruned_cursor
    }
}

/// Rows per block handed to a [`StreamSink`].
pub const STREAM_BLOCK_ROWS: usize = 4096;

/// Memtable rows scanned as one source at most.
const MEMORY_WINDOW_ROWS: usize = 4096;

/// Receives blocks of result rows while a query runs (see
/// [`QueryOptions::stream`]).
#[derive(Clone)]
pub struct StreamSink(Arc<dyn Fn(Vec<Vec<Datum>>) -> Result<()> + Send + Sync>);

impl StreamSink {
    pub fn new(f: impl Fn(Vec<Vec<Datum>>) -> Result<()> + Send + Sync + 'static) -> Self {
        StreamSink(Arc::new(f))
    }

    pub fn send(&self, rows: Vec<Vec<Datum>>) -> Result<()> {
        (self.0)(rows)
    }
}

impl std::fmt::Debug for StreamSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StreamSink")
    }
}

/// Result of a query. `rows[i][j]` is `None` when the value is missing.
#[derive(Debug, Clone)]
pub struct QueryOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Datum>>,
    pub stats: QueryStats,
    /// Plan text for EXPLAIN / EXPLAIN ANALYZE (rows are empty then).
    pub explain: Option<String>,
}

/// Resolves the tables a query names to tenant-scoped snapshots (spec §17).
/// A bare [`Snapshot`] is a catalog of `logs` and of the system tables that
/// need no server.
pub trait Catalog {
    /// The tenant every resolved snapshot must belong to.
    fn tenant(&self) -> &TenantId;
    /// A snapshot of `table` for [`Catalog::tenant`].
    fn snapshot(&self, table: Table) -> Result<std::borrow::Cow<'_, Snapshot>>;
}

impl Catalog for Snapshot {
    fn tenant(&self) -> &TenantId {
        Snapshot::tenant(self)
    }

    fn snapshot(&self, table: Table) -> Result<std::borrow::Cow<'_, Snapshot>> {
        use std::borrow::Cow;
        match table {
            Table::Logs => Ok(Cow::Borrowed(self)),
            Table::BuildInfo => crate::systable::build_info(self.tenant()).map(Cow::Owned),
            Table::Columns => crate::systable::columns(self.tenant()).map(Cow::Owned),
            Table::Parts => {
                crate::systable::parts(self.tenant(), &[(Table::Logs, self)]).map(Cow::Owned)
            }
            t => Err(Error::unsupported(format!(
                "{} needs a running server: query it over HTTP or in Studio",
                t.name()
            ))),
        }
    }
}

/// The plan's table from `catalog`, checked to be the catalog's tenant
/// (defense in depth: a query never reads another tenant's snapshot).
fn resolve<'c, C: Catalog + ?Sized>(
    catalog: &'c C,
    plan: &Plan,
) -> Result<std::borrow::Cow<'c, Snapshot>> {
    let snap = catalog.snapshot(plan.table)?;
    if snap.tenant() != catalog.tenant() {
        return Err(Error::internal(
            "catalog returned another tenant's snapshot",
        ));
    }
    Ok(snap)
}

/// Parse, plan, and run `sql` against the tables of `catalog` (a
/// [`Snapshot`] when there is no server).
pub fn execute<C: Catalog + ?Sized>(
    catalog: &C,
    sql: &str,
    opts: &QueryOptions,
) -> Result<QueryOutput> {
    let prepared = parse(sql, opts)?.plan()?;
    execute_prepared(catalog, &prepared, opts)
}

/// A parsed query (spec IX.22.1 `PARSED`).
#[derive(Debug, Clone)]
pub struct Parsed {
    sql: String,
    stmt: crate::ast::Statement,
    parse: Duration,
    cpu: Duration,
}

/// A planned query, ready to run (spec IX.22.1 `PLANNED`).
#[derive(Debug, Clone)]
pub struct Prepared {
    sql: String,
    /// Shared: a cached prepared query is cloned per execution in O(1).
    plan: Arc<Plan>,
    parse: Duration,
    plan_time: Duration,
    /// CPU spent parsing and planning (added to the run's CPU).
    cpu: Duration,
}

impl Prepared {
    /// The result's column names (before de-duplication).
    pub fn columns(&self) -> &[String] {
        &self.plan.output_names
    }

    /// Whether pagination applies: row queries only (not aggregates, not
    /// EXPLAIN).
    pub fn paginable(&self) -> bool {
        !self.plan.aggregate && self.plan.explain == ExplainMode::None
    }

    /// This prepared query as served from a plan cache: the lookup is its
    /// parse time, it took no planning or parse CPU (spec STRATA-SYS-16-004).
    /// `sql` is the text that was looked up, which may differ from the one
    /// that was planned in white space, comments and keyword case: pagination
    /// cursors are bound to the text of the request.
    pub fn cached(&self, sql: &str, lookup: Duration) -> Prepared {
        Prepared {
            sql: sql.to_owned(),
            plan: Arc::clone(&self.plan),
            parse: lookup,
            plan_time: Duration::ZERO,
            cpu: Duration::ZERO,
        }
    }

    /// Approximate heap size, for cache budgets.
    pub fn approx_bytes(&self) -> usize {
        // The plan holds expression trees about the size of the text.
        512 + self.sql.len() * 4
    }

    /// The table the query reads.
    pub fn table(&self) -> Table {
        self.plan.table
    }

    /// The plan it runs.
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Plan-time cost estimate from metadata only (STRATA-SYS-11-003): the
    /// rows of the segments and memtable windows that survive pruning and
    /// that metadata does not answer, times the plan's per-row cost. Reads
    /// no column data; used to classify the query before admission.
    pub fn estimate(&self, catalog: &dyn Catalog) -> Result<Estimate> {
        if self.plan.table.is_built() {
            // A small query, and its rows are built once: when it runs.
            return Ok(Estimate::default());
        }
        let snapshot = catalog.snapshot(self.plan.table)?;
        let mut e = Estimate::default();
        let meta = MetaPlan::of(&self.plan, &QueryOptions::default(), false);
        let answered = |src: &dyn ScanSource| {
            meta.as_ref()
                .is_some_and(|m| m.matched(src, src.event_time_bounds()).is_some())
        };
        for seg in snapshot.sources() {
            if seg.prune(&self.plan.pruning).is_some() {
                e.segments_pruned += 1;
            } else if !answered(&*seg) {
                e.segments += 1;
                e.rows += seg.rows();
            }
        }
        // The windows the scan will see.
        for c in snapshot.memory_chunks(MEMORY_WINDOW_ROWS) {
            if c.prune(&self.plan.pruning).is_none() && !answered(&c) {
                e.memory_rows += c.rows();
            }
        }
        e.est_cpu_ms = (e.rows + e.memory_rows) as f64 * est_ns_per_row(&self.plan) / 1e6;
        Ok(e)
    }
}

/// A query's estimated work (see [`Prepared::estimate`]).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Estimate {
    /// Segments to scan: neither pruned nor answered from metadata.
    pub segments: usize,
    pub segments_pruned: usize,
    /// Rows in those segments.
    pub rows: u64,
    /// Rows in the memtable windows to scan.
    pub memory_rows: u64,
    /// Estimated single-core CPU milliseconds.
    pub est_cpu_ms: f64,
}

/// Parse `sql`; a failure here is a syntax error.
pub fn parse(sql: &str, opts: &QueryOptions) -> Result<Parsed> {
    let cpu = stratadb_common::cpu::thread_cpu_time();
    let t = Instant::now();
    let stmt = crate::parser::parse(sql, &opts.parse_limits)?;
    Ok(Parsed {
        sql: sql.to_owned(),
        stmt,
        parse: t.elapsed(),
        cpu: stratadb_common::cpu::thread_cpu_time().saturating_sub(cpu),
    })
}

impl Parsed {
    /// Bind and plan; a failure here is a semantic error.
    pub fn plan(self) -> Result<Prepared> {
        let cpu = stratadb_common::cpu::thread_cpu_time();
        let t = Instant::now();
        let plan = Plan::new(self.stmt)?;
        Ok(Prepared {
            sql: self.sql,
            plan: Arc::new(plan),
            parse: self.parse,
            plan_time: t.elapsed(),
            cpu: self.cpu + stratadb_common::cpu::thread_cpu_time().saturating_sub(cpu),
        })
    }
}

/// Run a prepared query against the tables of `catalog`.
pub fn execute_prepared<C: Catalog + ?Sized>(
    catalog: &C,
    prepared: &Prepared,
    opts: &QueryOptions,
) -> Result<QueryOutput> {
    let cpu = stratadb_common::cpu::thread_cpu_time();
    let started = Instant::now();
    let plan = &prepared.plan;
    let snapshot = resolve(catalog, plan)?;
    // Whole-result cache (opt-in per query; spec STRATA-ARCH-09-001).
    let cached = match (&opts.result_cache, opts.result_cache_ttl) {
        (Some(cache), Some(ttl))
            if plan.explain == crate::ast::ExplainMode::None && !plan.table.is_built() =>
        {
            let key: Arc<str> = Arc::from(format!(
                "v1|{}|{}|{:?}",
                catalog.tenant().as_str(),
                opts.max_rows_scanned,
                plan
            ));
            let identity = snapshot.identity();
            if let Some(hit) = cache.get(&key, &identity, ttl) {
                if hit.rows.len() > opts.max_result_rows {
                    return Err(Error::limit_exceeded(format!(
                        "result has more than {} rows; add a LIMIT or paginate",
                        opts.max_result_rows
                    )));
                }
                let stats = QueryStats {
                    result_from_cache: true,
                    result_cache_age: hit.age,
                    parse: prepared.parse,
                    plan: prepared.plan_time,
                    elapsed: started.elapsed(),
                    cpu: prepared.cpu + stratadb_common::cpu::thread_cpu_time().saturating_sub(cpu),
                    table: plan.table.name(),
                    ..hit.stats
                };
                return Ok(QueryOutput {
                    columns: hit.columns,
                    rows: hit.rows,
                    stats,
                    explain: None,
                });
            }
            Some((Arc::clone(cache), key, identity))
        }
        _ => None,
    };
    let mut res = run(&snapshot, plan, opts, None)?;
    res.output.stats.parse = prepared.parse;
    res.output.stats.plan = prepared.plan_time;
    res.output.stats.cpu +=
        prepared.cpu + stratadb_common::cpu::thread_cpu_time().saturating_sub(cpu);
    res.output.stats.cpu = res
        .output
        .stats
        .cpu
        .saturating_sub(res.output.stats.cpu_lent);
    let total = res.rows.len() + res.output.stats.rows_streamed as usize;
    if res.output.explain.is_none() && total > opts.max_result_rows {
        return Err(Error::limit_exceeded(format!(
            "result has more than {} rows; add a LIMIT or paginate",
            opts.max_result_rows
        )));
    }
    res.output.rows = res.rows.into_iter().map(|r| r.out).collect();
    // A streamed result is not whole here: never cache it.
    let cached = cached.filter(|_| res.output.stats.rows_streamed == 0);
    if let Some((cache, key, identity)) = cached {
        cache.put(
            key,
            identity,
            &res.output.columns,
            &res.output.rows,
            &res.output.stats,
        );
    }
    Ok(res.output)
}

/// One page of a row query (spec §2.3, ADR-0023).
#[derive(Debug, Clone)]
pub struct PageRequest {
    /// Maximum rows in this page (>= 1, <= `QueryOptions::max_result_rows`).
    pub page_size: usize,
    /// `next_cursor` of the previous page; `None` for the first page.
    pub cursor: Option<String>,
}

/// A page of results and the cursor for the next one.
#[derive(Debug, Clone)]
pub struct Page {
    pub output: QueryOutput,
    /// `None` when there are no more rows.
    pub next_cursor: Option<String>,
}

/// Run one page of a paginated row query with keyset semantics:
///
/// * rows are ordered by the query's `ORDER BY` keys, then by row identity
///   `(seq, idx)`; without `ORDER BY` the order is ingest (commit) order;
/// * a page returns the first `page_size` rows strictly after the cursor, so
///   pages never repeat a row;
/// * every page reads only rows visible to the *first* page's snapshot
///   (`as_of_seq` in the cursor): each row acknowledged before the first page
///   and not since removed by retention is returned exactly once, and rows
///   committed after the first page never appear;
/// * the query's `LIMIT` bounds the total across all pages.
///
/// The cursor is bound to the tenant and the query text. Aggregate and
/// `EXPLAIN` queries cannot be paginated.
pub fn execute_page<C: Catalog + ?Sized>(
    catalog: &C,
    sql: &str,
    opts: &QueryOptions,
    req: &PageRequest,
) -> Result<Page> {
    let prepared = parse(sql, opts)?.plan()?;
    execute_page_prepared(catalog, &prepared, opts, req)
}

/// [`execute_page`] for a prepared query.
pub fn execute_page_prepared<C: Catalog + ?Sized>(
    catalog: &C,
    prepared: &Prepared,
    opts: &QueryOptions,
    req: &PageRequest,
) -> Result<Page> {
    let cpu = stratadb_common::cpu::thread_cpu_time();
    let plan = &prepared.plan;
    let sql = prepared.sql.as_str();
    if plan.explain != ExplainMode::None {
        return Err(Error::invalid_input("EXPLAIN queries cannot be paginated"));
    }
    if plan.aggregate {
        return Err(Error::invalid_input(
            "aggregate queries cannot be paginated; their result size is bounded by max_rows",
        ));
    }
    if req.page_size == 0 {
        return Err(Error::invalid_input("page_size must be at least 1"));
    }
    if req.page_size > opts.max_result_rows {
        return Err(Error::limit_exceeded(format!(
            "page_size {} exceeds the result row limit {}",
            req.page_size, opts.max_result_rows
        )));
    }
    let snapshot = resolve(catalog, plan)?;
    let fp = page::fingerprint(snapshot.tenant(), sql);
    let cursor = match &req.cursor {
        None => None,
        Some(text) => {
            let c = Cursor::decode(text)?;
            if c.fingerprint != fp {
                return Err(Error::invalid_input(
                    "pagination cursor belongs to a different query or tenant",
                ));
            }
            if c.keys.len() != plan.order.len() {
                return Err(Error::invalid_input(
                    "pagination cursor does not match the query's ORDER BY",
                ));
            }
            Some(c)
        }
    };
    let returned = cursor.as_ref().map_or(0, |c| c.returned);
    let as_of = cursor
        .as_ref()
        .map_or_else(|| snapshot.max_visible_seq(), |c| c.as_of_seq);
    let remaining = plan.limit.map(|l| l.saturating_sub(returned));
    let take = remaining.map_or(req.page_size, |r| {
        req.page_size.min(usize::try_from(r).unwrap_or(usize::MAX))
    });
    if take == 0 {
        // LIMIT 0, or the LIMIT was already satisfied by earlier pages.
        return Ok(Page {
            output: QueryOutput {
                columns: plan.output_names.clone(),
                rows: Vec::new(),
                stats: QueryStats::default(),
                explain: None,
            },
            next_cursor: None,
        });
    }
    let pctx = PageCtx {
        as_of,
        after: cursor.map(|c| (c.keys, (c.seq, c.idx))),
        // One extra row tells whether another page exists.
        k: take.saturating_add(1),
    };
    let mut res = run(&snapshot, plan, opts, Some(pctx))?;
    res.output.stats.parse = prepared.parse;
    res.output.stats.plan = prepared.plan_time;
    res.output.stats.cpu +=
        prepared.cpu + stratadb_common::cpu::thread_cpu_time().saturating_sub(cpu);
    res.output.stats.cpu = res
        .output
        .stats
        .cpu
        .saturating_sub(res.output.stats.cpu_lent);
    let more = res.rows.len() > take && remaining.is_none_or(|r| (take as u64) < r);
    res.rows.truncate(take);
    let next_cursor = match (more, res.rows.last()) {
        (true, Some(last)) => Some(
            Cursor {
                fingerprint: fp,
                as_of_seq: as_of,
                // Saturating: a forged cursor can claim any count.
                returned: returned.saturating_add(res.rows.len() as u64),
                keys: last.keys.clone(),
                seq: last.id.0,
                idx: last.id.1,
            }
            .encode(),
        ),
        _ => None,
    };
    res.output.rows = res.rows.into_iter().map(|r| r.out).collect();
    Ok(Page {
        output: res.output,
        next_cursor,
    })
}

/// Pagination state for one execution.
#[derive(Debug, Clone)]
struct PageCtx {
    /// Rows with a larger WAL sequence number are invisible.
    as_of: u64,
    /// Position of the previous page's last row: (order keys, (seq, idx)).
    after: Option<(Vec<Datum>, (u64, u32))>,
    /// Rows to keep (top-k).
    k: usize,
}

/// A result row: output values, `ORDER BY` key values (one per
/// `Plan::order` entry), and the row identity `(seq, idx)` — `(0, 0)` unless
/// paginating.
#[derive(Debug, Clone)]
struct Row {
    out: Vec<Datum>,
    keys: Vec<Datum>,
    id: (u64, u32),
}

/// Total order of result rows: order keys (each ASC/DESC), then identity.
fn cmp_position(
    order: &[(SortSource, bool)],
    a: (&[Datum], (u64, u32)),
    b: (&[Datum], (u64, u32)),
) -> std::cmp::Ordering {
    for (j, (_, desc)) in order.iter().enumerate() {
        let o = eval::sort_cmp(&a.0[j], &b.0[j]);
        let o = if *desc { o.reverse() } else { o };
        if o.is_ne() {
            return o;
        }
    }
    a.1.cmp(&b.1)
}

/// Top-k selections keeping at least `1 / NORMALIZED_MIN_KEEP_DIVISOR` of
/// the rows sort through normalized keys; smaller ones select by comparison.
const NORMALIZED_MIN_KEEP_DIVISOR: usize = 4;

/// Sort `rows` by `order` and keep the first `keep`. With a bound smaller
/// than the row count this selects the top `k` (O(n + k log k)) instead of
/// sorting everything; ties are broken by the rows' current positions, so the
/// result equals a stable sort followed by truncation exactly.
fn sort_keep(
    rows: &mut Vec<Row>,
    order: &[(SortSource, bool)],
    keep: Option<usize>,
    normalized: bool,
) {
    // Normalized keys pay an encoding pass over every row; that wins when
    // most rows get sorted, not when a few are selected out of many
    // (measured: sort_kernel_ab, ADR-0043).
    if normalized
        && keep.is_none_or(|k| k.saturating_mul(NORMALIZED_MIN_KEEP_DIVISOR) >= rows.len())
    {
        let desc: Vec<bool> = order.iter().map(|(_, d)| *d).collect();
        let keys = crate::sort::NormKeys::build(rows, &desc, |r| &r.keys);
        let all: &[Row] = rows;
        let full = |a: usize, b: usize| {
            cmp_position(order, (&all[a].keys, all[a].id), (&all[b].keys, all[b].id))
        };
        // Exact keys and no row identities: equal keys are equal rows.
        let tie: Option<&dyn Fn(usize, usize) -> std::cmp::Ordering> =
            if keys.exact() && all.iter().all(|r| r.id == (0, 0)) {
                None
            } else {
                Some(&full)
            };
        let perm = crate::sort::order(&keys, tie, keep);
        let mut slots: Vec<Option<Row>> = std::mem::take(rows).into_iter().map(Some).collect();
        rows.extend(perm.iter().filter_map(|i| slots[*i as usize].take()));
        return;
    }
    let k = match keep {
        Some(k) if k < rows.len() => k,
        _ => {
            rows.sort_by(|a, b| cmp_position(order, (&a.keys, a.id), (&b.keys, b.id)));
            return;
        }
    };
    let all = std::mem::take(rows);
    rows.extend(top_k(all, k, |a, b| {
        cmp_position(order, (&a.keys, a.id), (&b.keys, b.id))
    }));
}

/// The first `k` items of `items` stably sorted by `cmp`, in that order,
/// without sorting the rest: select by (`cmp`, position), then sort the `k`.
fn top_k<T>(
    items: Vec<T>,
    k: usize,
    cmp: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> impl Iterator<Item = T> {
    let mut t: Vec<(usize, T)> = items.into_iter().enumerate().collect();
    let total = |a: &(usize, T), b: &(usize, T)| cmp(&a.1, &b.1).then(a.0.cmp(&b.0));
    if k == 0 {
        t.clear();
    } else if k < t.len() {
        t.select_nth_unstable_by(k - 1, total);
        t.truncate(k);
    }
    t.sort_unstable_by(total);
    t.into_iter().map(|(_, x)| x)
}

/// The expression of sort key `s` of a row query.
fn sort_expr<'p>(plan: &'p Plan, s: &'p SortSource) -> Result<&'p Expr> {
    match s {
        SortSource::Hidden(e) => Ok(e),
        SortSource::Output(k) => match &plan.outputs[*k] {
            OutputSource::Row(e) => Ok(e),
            _ => Err(Error::internal("non-row output in row query")),
        },
    }
}

/// Aggregate `i` of the groups `of`, when it is a count.
fn group_counts(
    groups: &crate::groups::GroupTable<AggState>,
    of: impl Iterator<Item = usize>,
    i: usize,
) -> Option<Vec<i64>> {
    of.map(|g| match groups.group(g).1.get(i) {
        Some(AggState::Count(n)) => Some(*n as i64),
        _ => None,
    })
    .collect()
}

/// Raw result of [`run`] before rows are reduced to output values.
struct RunResult {
    output: QueryOutput,
    rows: Vec<Row>,
}

// ---------------------------------------------------------------------------
// Batches

pub(crate) struct Batch<'a> {
    pub(crate) len: usize,
    pub(crate) tenant: &'a TenantId,
    pub(crate) cols: ById<ColumnData>,
    /// Shredded attribute columns read instead of whole maps (RFC-0002).
    pub(crate) shredded: ByScope<Vec<Datum>>,
    /// Shredded attribute columns kept encoded (keys used only as group
    /// keys, `Plan::raw_group_attr_keys`).
    pub(crate) raw: ByScope<RawValues>,
    /// Columns held as text instead of in `cols` and `shredded`.
    pub(crate) text: TextCols,
}

/// Columns by id. An array, since evaluating a row looks columns up.
#[derive(Debug)]
pub(crate) struct ById<V>([Option<V>; ColumnId::ALL.len() + 1]);

impl<V> Default for ById<V> {
    fn default() -> Self {
        Self(std::array::from_fn(|_| None))
    }
}

impl<V> ById<V> {
    #[inline]
    pub(crate) fn get(&self, id: ColumnId) -> Option<&V> {
        self.0.get(id as usize)?.as_ref()
    }

    fn take(&mut self, id: ColumnId) -> Option<V> {
        self.0.get_mut(id as usize)?.take()
    }
}

impl<V> Extend<(ColumnId, V)> for ById<V> {
    fn extend<I: IntoIterator<Item = (ColumnId, V)>>(&mut self, columns: I) {
        for (id, v) in columns {
            if let Some(slot) = self.0.get_mut(id as usize) {
                *slot = Some(v);
            }
        }
    }
}

impl<V> FromIterator<(ColumnId, V)> for ById<V> {
    fn from_iter<I: IntoIterator<Item = (ColumnId, V)>>(columns: I) -> Self {
        let mut out = Self::default();
        out.extend(columns);
        out
    }
}

/// Columns and attribute keys whose values are all strings.
#[derive(Debug, Default)]
pub(crate) struct TextCols {
    pub(crate) cols: ById<TextColumn>,
    pub(crate) keys: ByScope<TextColumn>,
}

/// Per-key attribute columns of a batch, looked up by `(scope, &str)`
/// without building an owned key (ADR-0053): storage hands them over keyed
/// by `(Scope, String)`, which a borrowed key cannot query, and the
/// evaluator looks one up for every row it evaluates.
#[derive(Debug)]
pub(crate) struct ByScope<V> {
    attributes: HashMap<String, V>,
    resource: HashMap<String, V>,
}

impl<V> Default for ByScope<V> {
    fn default() -> Self {
        Self {
            attributes: HashMap::new(),
            resource: HashMap::new(),
        }
    }
}

impl<V> ByScope<V> {
    /// Moves the entries in (no value copies).
    fn extend(&mut self, m: HashMap<(Scope, String), V>) {
        for ((scope, key), v) in m {
            self.insert(scope, key, v);
        }
    }

    pub(crate) fn insert(&mut self, scope: Scope, key: String, v: V) {
        self.side_mut(scope).insert(key, v);
    }

    pub(crate) fn get(&self, scope: Scope, key: &str) -> Option<&V> {
        match scope {
            Scope::Attributes => self.attributes.get(key),
            Scope::Resource => self.resource.get(key),
        }
    }

    fn side_mut(&mut self, scope: Scope) -> &mut HashMap<String, V> {
        match scope {
            Scope::Attributes => &mut self.attributes,
            Scope::Resource => &mut self.resource,
        }
    }
}

/// The severity names as group keys, by code: exactly what evaluating the
/// column per row would encode. Encoded once, not per source: a memtable
/// source can be a few hundred rows.
static SEVERITY_KEYS: LazyLock<Vec<Vec<u8>>> = LazyLock::new(|| {
    (0..=255u8)
        .map(|c| {
            let name = Severity::from_u8(c).unwrap_or_default().as_str();
            let mut e = Encoder::new();
            stratadb_schema::codec::encode_string_value(&mut e, name);
            e.into_inner()
        })
        .collect()
});

/// Where one group key's values come from in a batch — resolved once per
/// batch, so per-row encoding does no map lookups or key clones.
enum KeySrc<'b> {
    Strs(&'b StrColumn),
    Text(&'b TextColumn),
    /// A dictionary-encoded string column: each distinct value's key
    /// encoding computed once (index = code; 0 = missing).
    Dict(Vec<Vec<u8>>, &'b [u32]),
    /// A one-byte code column (severity): key encoding per code value.
    Byte(&'b [Vec<u8>], &'b [u8]),
    /// `time_bucket(width, column)`: the rows' distinct buckets.
    Bucket(TimeBuckets),
    Values(&'b [Datum]),
    /// Already encoded: copied verbatim (no decode, no allocation).
    Raw(&'b RawValues),
    Map(&'b [BTreeMap<String, Value>], &'b str),
    Eval(&'b Expr),
}

/// The time buckets of a batch's rows as codes (index = code).
struct TimeBuckets {
    encoded: Vec<Vec<u8>>,
    codes: Vec<u32>,
}

/// Most distinct buckets of a batch that are coded; with more, the bucket is
/// evaluated per row.
const MAX_BUCKET_CODES: usize = 4096;

/// Beyond [`MIN_BUCKET_CODES`] buckets, coding goes on only while this many
/// rows share a bucket on average: a code costs more than it saves when few
/// rows use it.
const ROWS_PER_BUCKET: usize = 4;
const MIN_BUCKET_CODES: usize = 64;

impl TimeBuckets {
    /// Bytes [`TimeBuckets::of`] allocates per row of the batch.
    const ROW_BYTES: usize = std::mem::size_of::<u32>();

    /// The bucket of each of `times`' rows, or of those in `kept` (the
    /// others have code 0). Rows are nearly in time order, so a bucket's
    /// rows come in long runs.
    fn of(times: &[i64], width: i64, kept: Option<&[u32]>) -> Option<Self> {
        let mut out = Self {
            encoded: Vec::new(),
            codes: vec![0; times.len()],
        };
        let mut known: HashMap<i64, u32> = HashMap::new();
        // The start and the code of `t`'s bucket; `seen`: rows coded before.
        let mut bucket = |seen: usize, t: i64| {
            // Overflow (a time next to `i64::MIN`): evaluated per row.
            let start = t.div_euclid(width).checked_mul(width)?;
            let code = match known.get(&start) {
                Some(c) => *c,
                None => {
                    let n = out.encoded.len();
                    if n == MAX_BUCKET_CODES || n >= MIN_BUCKET_CODES && n * ROWS_PER_BUCKET > seen
                    {
                        return None;
                    }
                    let mut e = Encoder::new();
                    stratadb_schema::codec::encode_value(&mut e, &Value::Timestamp(start));
                    let c = n as u32;
                    out.encoded.push(e.into_inner());
                    known.insert(start, c);
                    c
                }
            };
            Some((start, code))
        };
        let within =
            |start: i64, t: i64| t >= start && (t.wrapping_sub(start) as u64) < width as u64;
        let mut at = 0;
        match kept {
            Some(kept) => {
                while let Some(i) = kept.get(at) {
                    let (start, code) = bucket(at, times[*i as usize])?;
                    let run = kept[at..].iter().map(|i| *i as usize);
                    for i in run.take_while(|i| within(start, times[*i])) {
                        out.codes[i] = code;
                        at += 1;
                    }
                }
            }
            None => {
                while let Some(t) = times.get(at) {
                    let (start, code) = bucket(at, *t)?;
                    let run = times[at..].iter().take_while(|t| within(start, **t));
                    let end = at + run.count();
                    out.codes[at..end].fill(code);
                    at = end;
                }
            }
        }
        Some(out)
    }
}

/// Estimated heap of one aggregate state beyond its inline size (a min/max
/// string value, say); the inline part is in the table's own accounting.
const STATE_HEAP_BYTES: usize = 16;

/// Largest combined code space aggregated through a dense array.
const DENSE_GROUP_CODES: usize = 1 << 16;

impl KeySrc<'_> {
    /// The size of this key's code space when it is a dictionary or byte
    /// code column (codes index the pre-encoded keys).
    fn domain(&self) -> Option<usize> {
        match self {
            KeySrc::Dict(encoded, _) => Some(encoded.len()),
            KeySrc::Byte(encoded, _) => Some(encoded.len()),
            KeySrc::Bucket(b) => Some(b.encoded.len()),
            _ => None,
        }
    }

    /// The `eval::group_key_bytes` encoding of row `i`, where it exists.
    #[inline]
    fn encoded(&self, i: usize) -> Option<&[u8]> {
        const MISSING: &[u8] = &[eval::MISSING_KEY_TAG];
        match self {
            KeySrc::Dict(encoded, codes) => encoded.get(codes[i] as usize).map(Vec::as_slice),
            KeySrc::Byte(encoded, codes) => encoded.get(codes[i] as usize).map(Vec::as_slice),
            KeySrc::Bucket(b) => b.encoded.get(b.codes[i] as usize).map(Vec::as_slice),
            KeySrc::Text(v) => match v.span(i) {
                Some(_) => v.encoded(i),
                None => Some(MISSING),
            },
            KeySrc::Raw(r) => Some(r.bytes(i).unwrap_or(MISSING)),
            _ => None,
        }
    }

    /// Append the `eval::group_key_bytes` encoding of row `i`.
    fn encode(&self, b: &Batch<'_>, i: usize, enc: &mut Encoder) -> Result<()> {
        use stratadb_schema::codec::{encode_string_value, encode_value};
        let val = |enc: &mut Encoder, v: Option<&Value>| match v {
            Some(v) => encode_value(enc, v),
            None => enc.put_u8(eval::MISSING_KEY_TAG),
        };
        match self {
            KeySrc::Dict(encoded, codes) => enc.put_raw(&encoded[codes[i] as usize]),
            KeySrc::Byte(encoded, codes) => enc.put_raw(&encoded[codes[i] as usize]),
            KeySrc::Bucket(b) => enc.put_raw(&b.encoded[b.codes[i] as usize]),
            KeySrc::Strs(v) => match v.get(i) {
                Some(s) => encode_string_value(enc, s),
                None => enc.put_u8(eval::MISSING_KEY_TAG),
            },
            KeySrc::Text(v) => match v.get(i) {
                Some(s) => encode_string_value(enc, s),
                None => enc.put_u8(eval::MISSING_KEY_TAG),
            },
            KeySrc::Values(v) => val(enc, v[i].as_ref()),
            KeySrc::Raw(r) => match r.bytes(i) {
                Some(bytes) => enc.put_raw(bytes),
                None => enc.put_u8(eval::MISSING_KEY_TAG),
            },
            KeySrc::Map(m, k) => val(enc, crate::kernels::attribute(&m[i], k)),
            // Encoded from the borrowed value: a string (the tenant, say)
            // is not copied into a `Value` first.
            KeySrc::Eval(e) => match eval_ref(e, b, i)? {
                ArgRef::Str(s) => encode_string_value(enc, s),
                ArgRef::Val(v) => encode_value(enc, v),
                ArgRef::Owned(v) => encode_value(enc, &v),
                ArgRef::Missing => enc.put_u8(eval::MISSING_KEY_TAG),
            },
        }
        Ok(())
    }
}

/// The column and width of `time_bucket` over a time column.
fn bucketed(e: &Expr) -> Option<(ColumnId, i64)> {
    let Expr::TimeBucket { width_ns, expr } = e else {
        return None;
    };
    let id = match **expr {
        Expr::Column(ColumnRef::EventTime) => ColumnId::EventTime,
        Expr::Column(ColumnRef::IngestTime) => ColumnId::IngestTime,
        _ => return None,
    };
    (*width_ns > 0).then_some((id, *width_ns))
}

impl<'t> Batch<'t> {
    /// A batch of `len` rows with no columns yet.
    fn empty(len: usize, tenant: &'t TenantId) -> Self {
        Self {
            len,
            tenant,
            cols: ById::default(),
            shredded: ByScope::default(),
            raw: ByScope::default(),
            text: TextCols::default(),
        }
    }
}

impl Batch<'_> {
    pub(crate) fn col(&self, id: ColumnId) -> Result<&ColumnData> {
        self.cols
            .get(id)
            .ok_or_else(|| Error::internal(format!("column {id:?} not loaded")))
    }

    /// Append the group-key encoding of `e` at row `i` to `enc`: identical to
    /// `eval::group_key_bytes(&eval_expr(e, self, i)?)`, but column
    /// references are encoded from the batch by reference (no value clone).
    #[cfg(test)]
    pub(crate) fn group_key_into(&self, e: &Expr, i: usize, enc: &mut Encoder) -> Result<()> {
        self.key_source(e, None)?.encode(self, i, enc)
    }

    /// Resolve where the values of group key `e` come from in this batch,
    /// for the rows in `kept` (`None`: all).
    fn key_source<'b>(&'b self, e: &'b Expr, kept: Option<&[u32]>) -> Result<KeySrc<'b>> {
        let Expr::Column(c) = e else {
            return Ok(match bucketed(e) {
                Some((id, width)) => match self.col(id)? {
                    ColumnData::Ints(v) => {
                        TimeBuckets::of(v, width, kept).map_or(KeySrc::Eval(e), KeySrc::Bucket)
                    }
                    _ => return Err(Error::internal("expected int column")),
                },
                None => KeySrc::Eval(e),
            });
        };
        Ok(match c {
            ColumnRef::Service
            | ColumnRef::SeverityText
            | ColumnRef::TraceId
            | ColumnRef::SpanId
            | ColumnRef::EventId => {
                let id = match c {
                    ColumnRef::Service => ColumnId::Service,
                    ColumnRef::SeverityText => ColumnId::SeverityText,
                    ColumnRef::TraceId => ColumnId::TraceId,
                    ColumnRef::SpanId => ColumnId::SpanId,
                    _ => ColumnId::EventId,
                };
                if let Some(t) = self.text.cols.get(id) {
                    return Ok(KeySrc::Text(t));
                }
                match self.col(id)? {
                    ColumnData::Strs(v) => match v.dict() {
                        Some((dict, codes)) => {
                            use stratadb_schema::codec::encode_string_value;
                            let mut encoded = Vec::with_capacity(dict.len() + 1);
                            encoded.push(vec![eval::MISSING_KEY_TAG]);
                            for s in dict {
                                let mut e = Encoder::new();
                                encode_string_value(&mut e, s);
                                encoded.push(e.into_inner());
                            }
                            KeySrc::Dict(encoded, codes)
                        }
                        None => KeySrc::Strs(v),
                    },
                    _ => return Err(Error::internal("expected string column")),
                }
            }
            ColumnRef::Attr(k) | ColumnRef::Resource(k) | ColumnRef::Field(k, _) => {
                let (scope, id) = if !matches!(c, ColumnRef::Resource(_)) {
                    (Scope::Attributes, ColumnId::Attributes)
                } else {
                    (Scope::Resource, ColumnId::ResourceAttributes)
                };
                if let Some(t) = self.text.keys.get(scope, k) {
                    KeySrc::Text(t)
                } else if let Some(col) = self.shredded.get(scope, k) {
                    KeySrc::Values(col)
                } else if let Some(r) = self.raw.get(scope, k) {
                    KeySrc::Raw(r)
                } else {
                    match self.col(id)? {
                        ColumnData::Maps(v) => KeySrc::Map(v, k),
                        _ => return Err(Error::internal("expected map column")),
                    }
                }
            }
            ColumnRef::Body => match self.text.cols.get(ColumnId::Body) {
                Some(t) => KeySrc::Text(t),
                None => match self.col(ColumnId::Body)? {
                    ColumnData::Values(v) => KeySrc::Values(v),
                    _ => return Err(Error::internal("expected value column")),
                },
            },
            ColumnRef::Severity => match self.col(ColumnId::Severity)? {
                ColumnData::U8s(v) => KeySrc::Byte(&SEVERITY_KEYS, v),
                _ => return Err(Error::internal("expected severity column")),
            },
            // Cheap scalars (no heap) and whole maps: evaluate normally.
            _ => KeySrc::Eval(e),
        })
    }

    /// Row identity `(seq, idx)`; requires the Seq and Idx columns.
    fn id(&self, i: usize) -> Result<(u64, u32)> {
        match (self.col(ColumnId::Seq)?, self.col(ColumnId::Idx)?) {
            (ColumnData::Ints(s), ColumnData::Ints(x)) => Ok((
                u64::try_from(s[i]).map_err(|_| Error::internal("negative seq"))?,
                u32::try_from(x[i]).map_err(|_| Error::internal("idx out of range"))?,
            )),
            _ => Err(Error::internal("expected int identity columns")),
        }
    }

    /// Row `i` of column `c`, borrowed from the batch where it can be
    /// (strings, attribute values, body) — the single definition of what a
    /// column reference evaluates to (ADR-0053).
    pub(crate) fn datum_ref<'s>(&'s self, c: &'s ColumnRef, i: usize) -> Result<ArgRef<'s>> {
        let ints = |id| -> Result<i64> {
            match self.col(id)? {
                ColumnData::Ints(v) => Ok(v[i]),
                _ => Err(Error::internal("expected int column")),
            }
        };
        let strs = |id| -> Result<ArgRef<'s>> {
            if let Some(t) = self.text.cols.get(id) {
                return Ok(t.get(i).map_or(ArgRef::Missing, ArgRef::Str));
            }
            match self.col(id)? {
                ColumnData::Strs(v) => Ok(v.get(i).map_or(ArgRef::Missing, ArgRef::Str)),
                _ => Err(Error::internal("expected string column")),
            }
        };
        let maps = |id| -> Result<&'s BTreeMap<String, Value>> {
            match self.col(id)? {
                ColumnData::Maps(v) => Ok(&v[i]),
                _ => Err(Error::internal("expected map column")),
            }
        };
        let sev = || -> Result<u8> {
            match self.col(ColumnId::Severity)? {
                ColumnData::U8s(v) => Ok(v[i]),
                _ => Err(Error::internal("expected u8 column")),
            }
        };
        let owned = ArgRef::Owned;
        Ok(match c {
            ColumnRef::EventTime => owned(Value::Timestamp(ints(ColumnId::EventTime)?)),
            ColumnRef::IngestTime => owned(Value::Timestamp(ints(ColumnId::IngestTime)?)),
            ColumnRef::SchemaVersion => owned(Value::Int(ints(ColumnId::SchemaVersion)?)),
            ColumnRef::Service => strs(ColumnId::Service)?,
            ColumnRef::SeverityText => strs(ColumnId::SeverityText)?,
            ColumnRef::TraceId => strs(ColumnId::TraceId)?,
            ColumnRef::SpanId => strs(ColumnId::SpanId)?,
            ColumnRef::EventId => strs(ColumnId::EventId)?,
            ColumnRef::Severity => {
                ArgRef::Str(Severity::from_u8(sev()?).unwrap_or_default().as_str())
            }
            ColumnRef::SeverityNumber => owned(Value::Int(i64::from(sev()?))),
            ColumnRef::Body => match self.text.cols.get(ColumnId::Body) {
                Some(t) => t.get(i).map_or(ArgRef::Missing, ArgRef::Str),
                None => match self.col(ColumnId::Body)? {
                    ColumnData::Values(v) => v[i].as_ref().map_or(ArgRef::Missing, ArgRef::Val),
                    _ => return Err(Error::internal("expected value column")),
                },
            },
            ColumnRef::TenantId => ArgRef::Str(self.tenant.as_str()),
            ColumnRef::Attributes => owned(Value::Map(maps(ColumnId::Attributes)?.clone())),
            ColumnRef::ResourceAttributes => {
                owned(Value::Map(maps(ColumnId::ResourceAttributes)?.clone()))
            }
            ColumnRef::Attr(k) | ColumnRef::Resource(k) | ColumnRef::Field(k, _) => {
                let (scope, id) = if !matches!(c, ColumnRef::Resource(_)) {
                    (Scope::Attributes, ColumnId::Attributes)
                } else {
                    (Scope::Resource, ColumnId::ResourceAttributes)
                };
                if let Some(t) = self.text.keys.get(scope, k) {
                    return Ok(t.get(i).map_or(ArgRef::Missing, ArgRef::Str));
                }
                match (self.shredded.get(scope, k), self.raw.get(scope, k)) {
                    (Some(col), _) => col[i].as_ref().map_or(ArgRef::Missing, ArgRef::Val),
                    (None, Some(r)) => ArgRef::from_datum(r.value(i)?),
                    (None, None) => {
                        crate::kernels::attribute(maps(id)?, k).map_or(ArgRef::Missing, ArgRef::Val)
                    }
                }
            }
        })
    }
}

fn truth_datum(t: Truth) -> Datum {
    Some(t.map_or(Value::Null, Value::Bool))
}

/// Where an expression gets its values from: the rows of a batch, or a
/// finished group (`crate::having`).
pub(crate) trait Leaves {
    fn column<'s>(&'s self, c: &'s ColumnRef, i: usize) -> Result<ArgRef<'s>>;
    fn computed(&self, from: Slot) -> Result<ArgRef<'_>>;
}

impl Leaves for Batch<'_> {
    #[inline]
    fn column<'s>(&'s self, c: &'s ColumnRef, i: usize) -> Result<ArgRef<'s>> {
        self.datum_ref(c, i)
    }

    fn computed(&self, _: Slot) -> Result<ArgRef<'_>> {
        Err(Error::internal("value of a group read per row"))
    }
}

pub(crate) fn eval_expr<B: Leaves>(e: &Expr, b: &B, i: usize) -> Result<Datum> {
    Ok(eval_ref(e, b, i)?.into_value())
}

/// [`eval_expr`], borrowing column values and literals instead of copying
/// them (ADR-0053); predicates are evaluated on the borrowed values.
pub(crate) fn eval_ref<'s, B: Leaves>(e: &'s Expr, b: &'s B, i: usize) -> Result<ArgRef<'s>> {
    Ok(match e {
        Expr::Column(c) => b.column(c, i)?,
        Expr::Computed { from, .. } => b.computed(*from)?,
        Expr::Literal(v) => ArgRef::Val(v),
        Expr::TimeBucket { width_ns, expr } => match eval_ref(expr, b, i)? {
            ArgRef::Missing => ArgRef::Missing,
            a => match a.value() {
                Some(Value::Timestamp(t)) => {
                    ArgRef::Owned(Value::Timestamp(t.div_euclid(*width_ns) * width_ns))
                }
                _ => ArgRef::Owned(Value::Null),
            },
        },
        Expr::Agg { .. } => return Err(Error::internal("aggregate evaluated per row")),
        _ => ArgRef::from_datum(truth_datum(eval_truth(e, b, i)?)),
    })
}

pub(crate) fn eval_truth<B: Leaves>(e: &Expr, b: &B, i: usize) -> Result<Truth> {
    Ok(match e {
        Expr::Cmp(l, op, r) => {
            let ord = crate::args::compare(&eval_ref(l, b, i)?, &eval_ref(r, b, i)?);
            ord.map(|o| match op {
                CmpOp::Eq => o.is_eq(),
                CmpOp::Ne => o.is_ne(),
                CmpOp::Lt => o.is_lt(),
                CmpOp::Le => o.is_le(),
                CmpOp::Gt => o.is_gt(),
                CmpOp::Ge => o.is_ge(),
            })
        }
        Expr::And(v) => {
            let mut t = Some(true);
            for x in v {
                t = eval::and(t, eval_truth(x, b, i)?);
                if t == Some(false) {
                    break;
                }
            }
            t
        }
        Expr::Or(v) => {
            let mut t = Some(false);
            for x in v {
                t = eval::or(t, eval_truth(x, b, i)?);
                if t == Some(true) {
                    break;
                }
            }
            t
        }
        Expr::Not(x) => eval::not(eval_truth(x, b, i)?),
        Expr::IsNull { expr, negated } => {
            Some(matches!(eval_ref(expr, b, i)?.value(), Some(Value::Null)) != *negated)
        }
        Expr::IsMissing { expr, negated } => {
            Some(matches!(eval_ref(expr, b, i)?, ArgRef::Missing) != *negated)
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let d = eval_ref(expr, b, i)?;
            let mut unknown = false;
            let mut found = false;
            for v in list {
                match crate::args::compare(&d, &ArgRef::Val(v)) {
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
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => eval_ref(expr, b, i)?
            .str_value()
            .map(|s| eval::like(s, pattern, *case_insensitive) != *negated),
        other => eval::truth_of(&eval_expr(other, b, i)?),
    })
}

// ---------------------------------------------------------------------------
// Aggregation

#[derive(Debug, Clone)]
pub(crate) enum AggState {
    Count(u64),
    Sum {
        int: i128,
        float: f64,
        saw_float: bool,
        any: bool,
    },
    Avg {
        sum: f64,
        n: u64,
    },
    Min(Datum),
    Max(Datum),
    Distinct(crate::distinct::DistinctSketch),
    /// `approx_quantile(x, q)`: `q` and the values' sketch (ADR-0056).
    Quantile(f64, crate::quantile::QuantileSketch),
    /// `count(DISTINCT x)`: the values themselves (ADR-0064).
    Values(crate::values::DistinctSet),
    /// `approx_top_k(x, k)`: values with their counters (ADR-0065).
    TopK(crate::topk::TopK),
}

impl AggState {
    /// Heap bytes beyond the inline state that grow with the data (distinct
    /// sketches; min/max values are covered by a fixed allowance).
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            AggState::Distinct(s) => s.heap_bytes(),
            AggState::Quantile(_, s) => s.heap_bytes(),
            AggState::Values(s) => s.heap_bytes(),
            AggState::TopK(s) => s.heap_bytes(),
            _ => 0,
        }
    }

    /// The final value will be an estimate, not an exact count.
    fn is_estimate(&self) -> bool {
        matches!(self, AggState::Distinct(s) if s.is_estimate())
    }

    /// The final value will be an estimated quantile (ADR-0056).
    fn is_quantile_estimate(&self) -> bool {
        matches!(self, AggState::Quantile(_, s) if s.is_estimate())
    }

    fn new(f: AggFunc) -> Self {
        match f {
            AggFunc::Count => AggState::Count(0),
            AggFunc::Sum => AggState::Sum {
                int: 0,
                float: 0.0,
                saw_float: false,
                any: false,
            },
            AggFunc::Avg => AggState::Avg { sum: 0.0, n: 0 },
            AggFunc::Min => AggState::Min(None),
            AggFunc::Max => AggState::Max(None),
            AggFunc::ApproxCountDistinct => AggState::Distinct(Default::default()),
            AggFunc::ApproxQuantile(q) => AggState::Quantile(q.get(), Default::default()),
            AggFunc::CountDistinct => AggState::Values(Default::default()),
            AggFunc::ApproxTopK(k) => AggState::TopK(crate::topk::TopK::new(k)),
        }
    }

    /// Fold one evaluated value in (`star`: `count(*)`); returns the heap
    /// growth in bytes (to account).
    fn update(&mut self, star: bool, d: Datum) -> Result<usize> {
        if star {
            self.update_count(1);
            return Ok(0);
        }
        self.update_ref(ArgRef::from_datum(d))
    }

    /// Fold one argument value in, borrowed or owned: the single definition
    /// of every aggregate's semantics (ADR-0051/0052). Returns the heap
    /// growth in bytes (to account).
    #[inline]
    fn update_ref(&mut self, a: ArgRef<'_>) -> Result<usize> {
        if !a.present() {
            return Ok(0);
        }
        match self {
            AggState::Count(n) => *n += 1,
            AggState::Sum {
                int,
                float,
                saw_float,
                any,
            } => {
                *any = true;
                match a.value() {
                    Some(Value::Int(v)) => *int += i128::from(*v),
                    Some(Value::UInt(v)) => *int += i128::from(*v),
                    Some(Value::Float(v)) => {
                        *float += v;
                        *saw_float = true;
                    }
                    _ => return Err(type_err("sum", a.type_name())),
                }
            }
            AggState::Avg { sum, n } => {
                *sum += match a.value() {
                    Some(Value::Int(v)) => *v as f64,
                    Some(Value::UInt(v)) => *v as f64,
                    Some(Value::Float(v)) => *v,
                    _ => return Err(type_err("avg", a.type_name())),
                };
                *n += 1;
            }
            AggState::Min(cur) => min_max(cur, a, true)?,
            AggState::Max(cur) => min_max(cur, a, false)?,
            AggState::Distinct(_) => {
                // Null, NaN, lists and maps have no hash: not counted.
                let h = match &a {
                    ArgRef::Str(s) => Some(stratadb_storage::scan::str_hash(s)),
                    other => other.value().and_then(stratadb_storage::scan::value_hash),
                };
                if let Some(h) = h {
                    return Ok(self.insert_hash(h));
                }
            }
            AggState::Quantile(_, s) => {
                let x = match a.value() {
                    Some(Value::Int(v)) => *v as f64,
                    Some(Value::UInt(v)) => *v as f64,
                    Some(Value::Float(v)) => *v,
                    _ => return Err(type_err("approx_quantile", a.type_name())),
                };
                return Ok(s.insert(x));
            }
            AggState::Values(_) | AggState::TopK(_) => {
                return Ok(self.hold(&a, &mut |_| Ok(()))?.0);
            }
        }
        Ok(0)
    }

    /// Insert a value hash into a distinct sketch; returns the heap growth.
    fn insert_hash(&mut self, h: u64) -> usize {
        match self {
            AggState::Distinct(s) => s.insert(h),
            _ => 0,
        }
    }

    /// Add `n` to a count.
    fn update_count(&mut self, n: u64) {
        if let AggState::Count(c) = self {
            *c += n;
        }
    }

    /// Combine a partial state of the same function (parallel scans). `room`
    /// is asked before a state that holds values grows.
    fn merge(&mut self, other: &AggState, room: &mut crate::values::Room<'_>) -> Result<()> {
        match (self, other) {
            (AggState::Count(a), AggState::Count(b)) => *a += b,
            (
                AggState::Sum {
                    int,
                    float,
                    saw_float,
                    any,
                },
                AggState::Sum {
                    int: i2,
                    float: f2,
                    saw_float: s2,
                    any: a2,
                },
            ) => {
                *int += i2;
                *float += f2;
                *saw_float |= s2;
                *any |= a2;
            }
            (AggState::Avg { sum, n }, AggState::Avg { sum: s2, n: n2 }) => {
                *sum += s2;
                *n += n2;
            }
            (AggState::Min(cur), AggState::Min(d)) => {
                if let Some(v) = d {
                    min_max(cur, ArgRef::Val(v), true)?;
                }
            }
            (AggState::Max(cur), AggState::Max(d)) => {
                if let Some(v) = d {
                    min_max(cur, ArgRef::Val(v), false)?;
                }
            }
            (AggState::Distinct(a), AggState::Distinct(b)) => a.merge(b),
            (AggState::Quantile(_, a), AggState::Quantile(_, b)) => a.merge(b),
            (AggState::Values(a), AggState::Values(b)) => a.merge(b, room)?,
            (AggState::TopK(a), AggState::TopK(b)) => a.merge(b, room)?,
            _ => return Err(Error::internal("merging different aggregate states")),
        }
        Ok(())
    }

    pub(crate) fn finish(&self) -> Datum {
        Some(match self {
            AggState::Count(n) => Value::Int(*n as i64),
            AggState::Sum { any: false, .. } => Value::Null,
            AggState::Sum {
                int,
                float,
                saw_float,
                ..
            } => {
                if *saw_float {
                    Value::Float(*int as f64 + float)
                } else if let Ok(v) = i64::try_from(*int) {
                    Value::Int(v)
                } else if let Ok(v) = u64::try_from(*int) {
                    Value::UInt(v)
                } else {
                    Value::Float(*int as f64)
                }
            }
            AggState::Avg { n: 0, .. } => Value::Null,
            AggState::Avg { sum, n } => Value::Float(sum / *n as f64),
            AggState::Min(d) | AggState::Max(d) => return d.clone().or(Some(Value::Null)),
            AggState::Distinct(s) => Value::Int(i64::try_from(s.count()).unwrap_or(i64::MAX)),
            AggState::Quantile(q, s) => s.quantile(*q).map_or(Value::Null, Value::Float),
            AggState::Values(s) => Value::Int(i64::try_from(s.count()).unwrap_or(i64::MAX)),
            AggState::TopK(s) => s.finish(),
        })
    }
}

/// Keep the smaller (`is_min`) or larger of `cur` and `d`, cloning `d`
/// only when it replaces `cur`.
fn min_max(cur: &mut Datum, d: ArgRef<'_>, is_min: bool) -> Result<()> {
    let replace = match cur.as_ref() {
        None => true,
        Some(c) => {
            // A string column's value against a string: compared as `str`
            // (what `compare_ref` does for two strings), without a `Value`.
            let ord = match (c, &d) {
                (Value::String(x), ArgRef::Str(y)) => Some(x.as_str().cmp(y)),
                (_, ArgRef::Str(_)) => None, // strings compare only with strings
                _ => eval::compare_ref(Some(c), d.value()),
            };
            match ord {
                Some(o) => (is_min && o.is_gt()) || (!is_min && o.is_lt()),
                None => {
                    return Err(Error::invalid_input(format!(
                        "{} over incomparable values ({} and {})",
                        if is_min { "min" } else { "max" },
                        c.type_name(),
                        d.type_name()
                    )))
                }
            }
        }
    };
    if replace {
        *cur = d.into_value();
    }
    Ok(())
}

fn type_err(f: &str, type_name: &str) -> Error {
    Error::invalid_input(format!("{f} requires numeric values, found {type_name}"))
}

pub(crate) fn datum_size(d: &Datum) -> usize {
    d.as_ref().map_or(8, Value::approx_size)
}

// ---------------------------------------------------------------------------
// Execution

/// Group tables are sized from the estimate only above this many groups:
/// below it, growing costs a few small rehashes.
const PRESIZE_MIN_GROUPS: usize = 1024;
/// At most this many groups are reserved ahead, whatever the estimate.
const PRESIZE_MAX_GROUPS: usize = 1 << 22;
/// A presized table reserves at most `1 / PRESIZE_MEMORY_SHARE` of the
/// query's memory limit; an overestimate wastes no more than that.
const PRESIZE_MEMORY_SHARE: usize = 8;

/// The aggregation's estimated groups among its estimated matched rows,
/// out of the rows scanned (ADR-0049): a source of `n` rows is expected to
/// hold `distinct_after_filter(groups, scanned, n)` of them.
#[derive(Debug, Clone, Copy)]
struct GroupHint {
    groups: f64,
    matched: f64,
    scanned: f64,
}

impl GroupHint {
    /// Groups expected among a source's `rows` rows.
    fn for_rows(&self, rows: u64) -> f64 {
        if self.scanned <= 0.0 {
            return 0.0;
        }
        let m = self.matched * (rows as f64 / self.scanned).min(1.0);
        crate::estimate::distinct_after_filter(self.groups, self.matched, m)
    }
}

/// See [`Ctx::memory_error`].
fn memory_error(opts: &QueryOptions, e: Error) -> Error {
    let msg = format!(
        "{} (query limit {} bytes)",
        e.to_string().trim_start_matches("resource_exhausted: "),
        opts.max_memory_bytes
    );
    if e.is_retryable() {
        Error::resource_exhausted(msg)
    } else {
        Error::limit_exceeded(msg)
    }
}

struct Ctx<'a> {
    plan: &'a Plan,
    opts: &'a QueryOptions,
    deadline: Instant,
    stats: QueryStats,
    mem: usize,
    rows: Vec<Row>,
    /// The first `sorted_rows` of `rows` are in final order (merged sorted
    /// runs); rows are only ever appended after them or truncated.
    sorted_rows: usize,
    /// This worker's copy of the top-k bound and the shared version it
    /// reflects.
    bound: Option<Arc<Bound>>,
    bound_version: u64,
    groups: crate::groups::GroupTable<AggState>,
    page: Option<PageCtx>,
    /// Scratch buffer for group keys (reused across rows).
    key_buf: Vec<u8>,
    /// Compiled vectorized filter (`None`: no filter or vectorization off).
    vfilter: Option<crate::vector::Filter>,
    /// Read sources in stages (`None`: every column at once, with `vfilter`).
    late: Option<late::Stages>,
    /// Rows to keep after sorting (top-k): the page size + 1 when paginating,
    /// else the query's LIMIT.
    keep: Option<usize>,
    /// Query-wide budget shared with parallel workers.
    budget: Arc<SharedBudget>,
    /// Rows and memory already added to `budget`.
    reported_rows: u64,
    reported_mem: i64,
    /// This worker's reservation on the query's memory tracker.
    acct: Accountant,
    /// Estimated bytes of the column batch being scanned.
    batch_mem: u64,
    /// Set when sources can be answered from metadata (see [`MetaPlan`]).
    meta: Option<MetaPlan>,
    /// Ordered scans: the position of the source being read in the default
    /// scan order, so a row's identity `(pos, row)` breaks ties exactly as
    /// the default (position) order would.
    pos_base: Option<u64>,
    /// The estimated groups, for sizing group tables (ADR-0055).
    group_hint: Option<GroupHint>,
    /// Scratch: the rows of a chunk and their groups.
    at: Vec<(u32, u32)>,
    /// Scratch: the combined key codes of a chunk's rows.
    codes: Vec<u32>,
    /// Per output, the attribute maps of the batch being processed when
    /// they can be moved into the result ([`Ctx::take_maps`]).
    maps: Vec<Option<Vec<BTreeMap<String, Value>>>>,
    /// State that does not fit in memory goes to disk (`None`: it fails).
    spill: Option<spill::Local>,
}

/// A global aggregate answerable from source metadata: every aggregate is
/// `count(*)`, `count(event_time)`, `min(event_time)` or `max(event_time)`,
/// and the filter is a [`MetaFilter`] (STRATA-SYS-09-006/007).
#[derive(Debug, Clone)]
struct MetaPlan {
    filter: crate::plan::MetaFilter,
    aggs: Vec<MetaAgg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaAgg {
    Count,
    MinTime,
    MaxTime,
}

impl MetaPlan {
    fn of(plan: &Plan, opts: &QueryOptions, paged: bool) -> Option<Self> {
        if !opts.enable_metadata_aggregates
            || !plan.aggregate
            || !plan.group_by.is_empty()
            || plan.aggregates.is_empty()
            || paged
        {
            return None;
        }
        let et = |a: &Option<Expr>| matches!(a, Some(Expr::Column(ColumnRef::EventTime)));
        let aggs = plan
            .aggregates
            .iter()
            .map(|(f, a)| match f {
                AggFunc::Count if a.is_none() || et(a) => Some(MetaAgg::Count),
                AggFunc::Min if et(a) => Some(MetaAgg::MinTime),
                AggFunc::Max if et(a) => Some(MetaAgg::MaxTime),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            filter: crate::plan::MetaFilter::of(plan.filter.as_ref())?,
            aggs,
        })
    }

    /// The rows of `src` that pass the filter, when its metadata alone gives
    /// its contribution: all its times lie inside the filter's bounds
    /// (`times` covers them), and with a severity filter its exact
    /// per-severity counts are known. `min`/`max(event_time)` need every row
    /// to match or none.
    fn matched(&self, src: &dyn ScanSource, times: (i64, i64)) -> Option<u64> {
        let rows = src.rows();
        if rows == 0 {
            return Some(0);
        }
        if !self.filter.covers_time(times) {
            return None;
        }
        let Some(set) = &self.filter.severities else {
            return Some(rows);
        };
        let counts = src.severity_counts()?;
        let n = counts
            .iter()
            .filter(|(k, _)| set.contains(k))
            .map(|(_, n)| n)
            .sum();
        let any = n == 0 || n == rows || self.aggs.iter().all(|a| *a == MetaAgg::Count);
        any.then_some(n)
    }
}

/// Rows scanned and memory held across all workers of one query, so budgets
/// stay query-wide under parallel scans; `stop` makes workers give up after
/// another worker failed.
#[derive(Debug)]
struct SharedBudget {
    rows: std::sync::atomic::AtomicU64,
    mem: std::sync::atomic::AtomicI64,
    stop: AtomicBool,
    /// The best (smallest) k-th row position any worker has held, and a
    /// version bumped on every improvement so workers re-read it only
    /// when it changed (STRATA-SYS-14-003).
    topk: Mutex<Option<Arc<Bound>>>,
    topk_version: std::sync::atomic::AtomicU64,
    /// The query's node in the memory hierarchy (limit `max_memory_bytes`).
    tracker: Arc<MemoryTracker>,
}

/// A row position (order keys, identity) that `k` held rows sort at or
/// before: any row sorting strictly after it cannot be in the top `k`.
type Bound = (Vec<Datum>, (u64, u32));

impl SharedBudget {
    /// Offer `b` as the query-wide bound; kept when it is tighter.
    fn offer_bound(&self, order: &[(SortSource, bool)], b: &Arc<Bound>) {
        let mut cur = self.topk.lock().unwrap_or_else(|e| e.into_inner());
        let tighter = cur.as_ref().is_none_or(|c| {
            cmp_position(order, (&b.0, b.1), (&c.0, c.1)) == std::cmp::Ordering::Less
        });
        if tighter {
            *cur = Some(Arc::clone(b));
            self.topk_version.fetch_add(1, AtomicOrdering::Release);
        }
    }

    fn new(opts: &QueryOptions) -> Self {
        let limit = opts.max_memory_bytes as u64;
        Self {
            rows: Default::default(),
            mem: Default::default(),
            stop: Default::default(),
            topk: Mutex::new(None),
            topk_version: Default::default(),
            tracker: match &opts.memory {
                Some(parent) => parent.child("exec", limit),
                None => MemoryTracker::root("query", limit),
            },
        }
    }
}

impl<'a> Ctx<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        plan: &'a Plan,
        opts: &'a QueryOptions,
        deadline: Instant,
        page: Option<PageCtx>,
        keep: Option<usize>,
        vfilter: Option<crate::vector::Filter>,
        budget: Arc<SharedBudget>,
    ) -> Self {
        Self {
            plan,
            opts,
            deadline,
            stats: QueryStats::default(),
            mem: 0,
            rows: Vec::new(),
            sorted_rows: 0,
            bound: None,
            bound_version: 0,
            groups: crate::groups::GroupTable::new(plan.aggregates.len()),
            page,
            keep,
            key_buf: Vec::new(),
            vfilter,
            late: None,
            at: Vec::new(),
            codes: Vec::new(),
            maps: Vec::new(),
            acct: Accountant::new(
                Some(Arc::clone(&budget.tracker)),
                DEFAULT_BATCH_BYTES,
                opts.memory_wait,
            ),
            budget,
            reported_rows: 0,
            reported_mem: 0,
            batch_mem: 0,
            // Set by `run` on its top-level context only: it answers
            // segments before any worker starts.
            meta: None,
            pos_base: None,
            group_hint: None,
            spill: None,
        }
    }
}

fn check_cancel(opts: &QueryOptions) -> Result<()> {
    let set = |c: &Arc<AtomicBool>| c.load(AtomicOrdering::Relaxed);
    if opts.cancel.as_ref().is_some_and(set) {
        return Err(Error::new(ErrorKind::Cancelled, "query cancelled"));
    }
    Ok(())
}

fn check_deadline(opts: &QueryOptions, deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(Error::new(
            ErrorKind::Timeout,
            format!("query exceeded its {:?} time limit", opts.timeout),
        ));
    }
    Ok(())
}

/// A state may not grow; whoever asked for the room knows what to do.
fn no_room() -> Error {
    Error::internal("no room for a value")
}

fn worker_failed() -> Error {
    Error::new(ErrorKind::Cancelled, "another scan worker failed")
}

/// The group [`Ctx::group_index`] returned; `None` for a row that was put
/// aside for the disk.
fn held_group(g: usize) -> Result<Option<u32>> {
    if g == spill::NOT_HELD {
        return Ok(None);
    }
    let g = u32::try_from(g).map_err(|_| Error::internal("too many groups"))?;
    Ok(Some(g))
}

/// Count the groups' results that are estimates, and the values held by
/// `count(DISTINCT x)`: of all groups, also those `HAVING` drops.
fn note_estimates(s: &mut QueryStats, plan: &Plan, groups: &crate::groups::GroupTable<AggState>) {
    let states = || (0..groups.len()).flat_map(|g| groups.group(g).1);
    let uses = |f: fn(&AggFunc) -> bool| plan.aggregates.iter().any(|(a, _)| f(a));
    if uses(|f| *f == AggFunc::ApproxCountDistinct) {
        s.distinct_estimated += states().filter(|s| s.is_estimate()).count() as u64;
    }
    if uses(|f| matches!(f, AggFunc::ApproxQuantile(_))) {
        for st in states() {
            if st.is_quantile_estimate() {
                s.quantile_estimated += 1;
            }
            if matches!(st, AggState::Quantile(_, q) if q.collapsed()) {
                s.quantile_folded += 1;
            }
        }
    }
    if uses(held::holds_values) {
        for st in states() {
            match st {
                AggState::Values(v) => s.distinct_values_held += v.count(),
                AggState::TopK(t) => s.top_k_estimated += u64::from(t.is_estimate()),
                _ => {}
            }
        }
    }
}

impl Ctx<'_> {
    /// Size this context's group table for `groups` expected groups
    /// (ADR-0055). Bounded by [`PRESIZE_MAX_GROUPS`] and a share of the
    /// memory limit; charged before allocation and skipped, never failed,
    /// when the reservation does not fit.
    fn presize_groups(&mut self, groups: f64) {
        if !self.opts.enable_group_presize || !self.plan.aggregate || self.plan.group_by.is_empty()
        {
            return;
        }
        // `as` saturates; NaN becomes 0.
        let mut n = (groups.ceil() as usize).min(PRESIZE_MAX_GROUPS);
        if n < PRESIZE_MIN_GROUPS {
            return;
        }
        let mut cap = self.opts.max_memory_bytes / PRESIZE_MEMORY_SHARE;
        if let Some(s) = &self.spill {
            cap = cap.min(s.presize_cap());
        }
        let bytes = self.groups.reserve_bytes(n);
        if bytes > cap {
            n = (n as u128 * cap as u128 / bytes as u128) as usize;
            if n < PRESIZE_MIN_GROUPS {
                return;
            }
        }
        let bytes = self.groups.reserve_bytes(n);
        if !self
            .acct
            .try_set_usage(self.mem as u64 + bytes as u64 + self.batch_mem)
        {
            return;
        }
        let before = self.groups.heap_bytes();
        self.groups.reserve(n);
        self.mem += self.groups.heap_bytes().saturating_sub(before);
        self.stats.groups_presized += n as u64;
    }

    fn check_budget(&mut self) -> Result<()> {
        check_cancel(self.opts)?;
        if self.budget.stop.load(AtomicOrdering::Relaxed) {
            return Err(worker_failed());
        }
        check_deadline(self.opts, self.deadline)?;
        let b = &self.budget;
        let rows = b.rows.fetch_add(
            self.stats.rows_scanned - self.reported_rows,
            AtomicOrdering::Relaxed,
        ) + (self.stats.rows_scanned - self.reported_rows);
        self.reported_rows = self.stats.rows_scanned;
        let dm = self.mem as i64 - self.reported_mem;
        let mem = (b.mem.fetch_add(dm, AtomicOrdering::Relaxed) + dm).max(0) as usize;
        self.reported_mem = self.mem as i64;
        if rows > self.opts.max_rows_scanned {
            return Err(Error::limit_exceeded(format!(
                "query scanned more than {} rows; narrow the time range or add filters",
                self.opts.max_rows_scanned
            )));
        }
        self.stats.peak_memory_bytes = self.stats.peak_memory_bytes.max(mem);
        self.reserve_batch()
    }

    /// Reserve this worker's operator state plus the batch it holds on the
    /// query tracker (and so on every ancestor pool).
    fn reserve_batch(&mut self) -> Result<()> {
        if self.spill.is_some() {
            self.fit_batch()?;
        }
        self.acct
            .set_usage(self.mem as u64 + self.batch_mem)
            .map_err(|e| self.memory_error(e))
    }

    /// A reservation failure, with the query's own limit spelled out;
    /// retryable when the memory is held by others.
    fn memory_error(&self, e: Error) -> Error {
        memory_error(self.opts, e)
    }

    /// Add `src`'s contribution from its metadata alone, when that gives it
    /// ([`MetaPlan::matched`]). Returns false when the source must be read.
    fn answer_from_metadata(&mut self, src: &dyn ScanSource) -> Result<bool> {
        let Some(m) = &self.meta else {
            return Ok(false);
        };
        if src.rows() == 0 {
            return Ok(true);
        }
        let range = src.event_time_range();
        let Some(n) = m.matched(src, range) else {
            return Ok(false);
        };
        let aggs = m.aggs.clone();
        self.stats.sources_from_metadata += 1;
        self.stats.rows_matched += n;
        if n == 0 {
            return Ok(true);
        }
        let h = self.groups.hash(&[]);
        let idx = match self.groups.find(h, &[]) {
            Some(g) => g,
            None => {
                self.mem += 64 + 48 * self.plan.aggregates.len();
                let states = self.plan.aggregates.iter().map(|(f, _)| AggState::new(*f));
                self.groups.insert(h, &[], states)
            }
        };
        for (st, a) in self.groups.states_mut(idx).iter_mut().zip(aggs) {
            match a {
                MetaAgg::Count => st.update_count(n),
                MetaAgg::MinTime => {
                    st.update(false, Some(Value::Timestamp(range.0)))?;
                }
                MetaAgg::MaxTime => {
                    st.update(false, Some(Value::Timestamp(range.1)))?;
                }
            }
        }
        Ok(true)
    }

    /// Read `src` (reserving its estimated batch memory first,
    /// STRATA-SYS-05-005) and process its rows, unless metadata answers it.
    /// Returns whether the source was read.
    fn scan(
        &mut self,
        src: &dyn ScanSource,
        needed: &[ColumnId],
        tenant: &TenantId,
        projection: bool,
    ) -> Result<bool> {
        if self.answer_from_metadata(src)? {
            return Ok(false);
        }
        self.batch_mem = 0;
        let r = match self.late.take() {
            Some(mut late) => {
                let r = self.scan_late(src, tenant, projection, &mut late);
                self.late = Some(late);
                r
            }
            None => self.scan_whole(src, needed, tenant, projection),
        };
        self.batch_mem = 0;
        self.maps.clear();
        r.map(|()| true)
    }

    /// Read every needed column of `src`, then process its rows.
    fn scan_whole(
        &mut self,
        src: &dyn ScanSource,
        needed: &[ColumnId],
        tenant: &TenantId,
        projection: bool,
    ) -> Result<()> {
        let rows = usize::try_from(src.rows())
            .map_err(|_| Error::internal("source row count exceeds usize"))?;
        let mut batch = Batch::empty(rows, tenant);
        let req = column_request(self.plan, needed, projection);
        self.read_into(src, &req, None, &mut batch)?;
        if self.plan.filter.is_none() && self.keep.is_none() {
            self.take_maps(&mut batch, rows);
        }
        self.process(&batch, None)
    }

    /// Take the whole attribute maps that a row query returns and nothing
    /// else reads out of `b`: every row is built at most once, so its maps
    /// can be moved instead of copied. The filter has been evaluated; `kept`
    /// rows are left.
    ///
    /// Not when most of the maps read belong to other rows (the memtable
    /// returns all of them): moving a few would leave the result scattered
    /// among freed memory, which costs more than copying them out.
    fn take_maps(&mut self, b: &mut Batch<'_>, kept: usize) {
        self.maps.clear();
        let plan = self.plan;
        if plan.aggregate {
            return;
        }
        let output = |i: usize| match plan.outputs.get(i) {
            Some(OutputSource::Row(e)) => Some(e),
            _ => None,
        };
        let sorted = plan.order.iter().filter_map(|(s, _)| match s {
            SortSource::Output(i) => output(*i),
            SortSource::Hidden(e) => Some(e),
        });
        let outputs = (0..plan.outputs.len()).filter_map(output);
        let mut reads: HashMap<ColumnId, usize> = HashMap::new();
        for e in outputs.chain(sorted) {
            e.walk(&mut |x| {
                if let Expr::Column(c) = x {
                    if let Some(id) = crate::plan::column_id(c) {
                        *reads.entry(id).or_default() += 1;
                    }
                }
            });
        }
        self.maps = plan
            .outputs
            .iter()
            .map(|o| {
                let id = match o {
                    OutputSource::Row(Expr::Column(ColumnRef::Attributes)) => ColumnId::Attributes,
                    OutputSource::Row(Expr::Column(ColumnRef::ResourceAttributes)) => {
                        ColumnId::ResourceAttributes
                    }
                    _ => return None,
                };
                if reads.get(&id) != Some(&1) {
                    return None;
                }
                match b.cols.take(id)? {
                    ColumnData::Maps(m)
                        if m.iter().filter(|m| !m.is_empty()).count() <= 2 * kept =>
                    {
                        // Shared with the column cache: copied.
                        Arc::try_unwrap(m)
                            .map_err(|m| b.cols.extend([(id, ColumnData::Maps(m))]))
                            .ok()
                    }
                    other => {
                        b.cols.extend([(id, other)]);
                        None
                    }
                }
            })
            .collect();
    }

    /// Read `req` into `batch`, for the rows in `sel` (`None`: all),
    /// reserving its estimated memory first (STRATA-SYS-05-005).
    fn read_into(
        &mut self,
        src: &dyn ScanSource,
        req: &ColumnRequest<'_>,
        sel: Option<&[u32]>,
        batch: &mut Batch<'_>,
    ) -> Result<()> {
        self.batch_mem += src.estimated_read_bytes(req);
        self.reserve_batch()?;
        let hint = ReadHint {
            rows: sel,
            text: self.opts.enable_text_columns,
        };
        let b = src.read_with(batch.tenant, req, &hint)?;
        if b.rows != batch.len {
            return Err(Error::internal("source returned another number of rows"));
        }
        self.stats.bytes_read += b.bytes_read;
        self.stats.shredded_reads += b.dedicated_key_reads;
        self.stats.column_cache_hits += b.cached_columns;
        batch.cols.extend(b.columns);
        batch.shredded.extend(b.keys);
        batch.raw.extend(b.raw);
        batch.text.cols.extend(b.texts);
        batch.text.keys.extend(b.key_texts);
        Ok(())
    }

    /// Rows are sorted before output (explicit ORDER BY or pagination).
    fn sorted(&self) -> bool {
        !self.plan.order.is_empty() || self.page.is_some()
    }

    /// Times this worker's filters changed their evaluation order.
    fn filter_reorders(&self) -> u64 {
        self.vfilter.as_ref().map_or(0, |f| f.reorders())
            + self.late.as_ref().map_or(0, |l| l.reorders())
    }

    fn limit_reached(&self) -> bool {
        !self.plan.aggregate
            && !self.sorted()
            && self
                .keep
                .is_some_and(|l| self.rows.len() + self.stats.rows_streamed as usize >= l)
    }

    /// Hand a full block of rows to the stream sink (unsorted row queries
    /// only; spec STRATA-SYS-06-002). The result row bound applies to rows
    /// streamed so far.
    fn emit_ready(&mut self) -> Result<()> {
        let Some(sink) = self.opts.stream.clone() else {
            return Ok(());
        };
        if self.plan.aggregate || self.sorted() {
            return Ok(());
        }
        while self.rows.len() >= STREAM_BLOCK_ROWS {
            let streamed = self.stats.rows_streamed as usize;
            // Never past the LIMIT (rows beyond it are not kept anyway).
            let room = self.keep.unwrap_or(usize::MAX).saturating_sub(streamed);
            let take = STREAM_BLOCK_ROWS.min(room);
            if take == 0 {
                return Ok(());
            }
            if streamed + take > self.opts.max_result_rows {
                return Err(Error::limit_exceeded(format!(
                    "result has more than {} rows; add a LIMIT or paginate",
                    self.opts.max_result_rows
                )));
            }
            let block: Vec<Vec<Datum>> = self.rows.drain(..take).map(|r| r.out).collect();
            self.mem = self.rows.iter().map(row_size).sum();
            self.stats.rows_streamed += block.len() as u64;
            sink.send(block)?;
        }
        Ok(())
    }

    /// Sort and keep the first `keep` rows. With a bound smaller than the
    /// row count this selects the top `k` (O(n + k log k)) instead of sorting
    /// everything; ties are broken by the rows' current positions, so the
    /// result equals the stable sort followed by truncation exactly.
    fn sort_keep(&mut self) {
        let normalized = self.opts.enable_normalized_sort;
        let p = self.sorted_rows.min(self.rows.len());
        if p == self.rows.len() {
            // Already in order (merged runs): only the bound applies.
            if let Some(k) = self.keep {
                self.rows.truncate(k);
            }
        } else if p > 0 && normalized {
            // A sorted prefix (merged runs) and an unsorted tail (memtable
            // rows): sort the tail and merge the two, stably.
            let mut tail = self.rows.split_off(p);
            sort_keep(&mut tail, &self.plan.order, self.keep, true);
            let head = std::mem::take(&mut self.rows);
            let order = &self.plan.order;
            self.rows = crate::sort::merge_runs(vec![head, tail], self.keep, |a, b| {
                cmp_position(order, (&a.keys, a.id), (&b.keys, b.id))
            });
        } else {
            sort_keep(&mut self.rows, &self.plan.order, self.keep, normalized);
        }
        self.sorted_rows = self.rows.len();
        self.note_bound();
    }

    /// Whether rows can be skipped against a top-k bound.
    fn uses_bound(&self) -> bool {
        self.opts.enable_topk_bound
            && !self.plan.aggregate
            && self.sorted()
            && self.keep.is_some_and(|k| k > 0)
    }

    /// After sorting: with `k` rows held, the k-th is a bound for this
    /// worker and, when tighter, for the whole query.
    fn note_bound(&mut self) {
        let Some(k) = self.keep else { return };
        if !self.uses_bound() || self.rows.len() < k {
            return;
        }
        let kth = &self.rows[k - 1];
        let order = &self.plan.order;
        let tighter = self.bound.as_ref().is_none_or(|c| {
            cmp_position(order, (&kth.keys, kth.id), (&c.0, c.1)) == std::cmp::Ordering::Less
        });
        if tighter {
            let b = Arc::new((kth.keys.clone(), kth.id));
            self.budget.offer_bound(order, &b);
            self.bound = Some(b);
        }
    }

    /// The first `k` rows held: the last of them in sort order is a bound
    /// already (`k` rows sort at or before it), found in one pass instead of
    /// waiting for the first compaction.
    fn first_bound(&mut self) {
        if !self.uses_bound() {
            return;
        }
        let order = &self.plan.order;
        let last = self
            .rows
            .iter()
            .max_by(|a, b| cmp_position(order, (&a.keys, a.id), (&b.keys, b.id)));
        if let Some(r) = last {
            let b = Arc::new((r.keys.clone(), r.id));
            self.budget.offer_bound(order, &b);
            self.bound = Some(b);
        }
    }

    /// Whether row `i` of `b` sorts strictly after the top-k `bound`, by
    /// [`cmp_position`]'s order with the row's keys read in place (`srcs`:
    /// where the key columns are in `b`, if resolved). Every key is
    /// evaluated, as when they were collected, so a key that fails to
    /// evaluate fails the query whichever key decides the order.
    fn after_bound(
        &self,
        b: &Batch<'_>,
        i: usize,
        id: (u64, u32),
        bound: &(Vec<Datum>, (u64, u32)),
        srcs: &[Option<crate::args::ArgSrc<'_>>],
    ) -> Result<bool> {
        let mut ord = std::cmp::Ordering::Equal;
        for (j, (s, desc)) in self.plan.order.iter().enumerate() {
            let key = match srcs.get(j) {
                Some(Some(src)) if src.in_place() => src.get(b, i)?,
                _ => eval_ref(sort_expr(self.plan, s)?, b, i)?,
            };
            if ord.is_eq() {
                let bk = bound
                    .0
                    .get(j)
                    .ok_or_else(|| Error::internal("top-k bound has too few keys"))?;
                let o = crate::args::sort_cmp(&key, bk);
                ord = if *desc { o.reverse() } else { o };
            }
        }
        Ok(ord.then(id.cmp(&bound.1)) == std::cmp::Ordering::Greater)
    }

    /// Whether every row of `src` sorts strictly after the top-k bound by its
    /// first key alone, judged from metadata (spec STRATA-SYS-14-003): such
    /// a source is not read. Its best possible first key sorts after the
    /// bound's, so each of its rows has `k` rows ahead of it whatever the
    /// later keys and row ids.
    fn bound_excludes(&mut self, src: &dyn ScanSource) -> bool {
        if !self.uses_bound() {
            return false;
        }
        self.refresh_bound();
        let (Some(bound), Some((field, desc))) = (&self.bound, first_sort_field(self.plan)) else {
            return false;
        };
        let (Some(first), Some(best)) = (bound.0.first(), src.best_key(&field, desc)) else {
            return false;
        };
        let o = eval::sort_cmp(&best, first);
        let o = if desc { o.reverse() } else { o };
        o == std::cmp::Ordering::Greater
    }

    /// Adopt a tighter query-wide bound published by another worker.
    fn refresh_bound(&mut self) {
        if !self.uses_bound() {
            return;
        }
        let v = self.budget.topk_version.load(AtomicOrdering::Acquire);
        if v == self.bound_version {
            return;
        }
        self.bound_version = v;
        let shared = self
            .budget
            .topk
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(s) = shared {
            let order = &self.plan.order;
            let tighter = self.bound.as_ref().is_none_or(|c| {
                cmp_position(order, (&s.0, s.1), (&c.0, c.1)) == std::cmp::Ordering::Less
            });
            if tighter {
                self.bound = Some(s);
            }
        }
    }

    /// Keep memory bounded for sorted queries with a row bound (top-k).
    fn maybe_compact(&mut self) {
        if let (true, Some(k)) = (self.sorted(), self.keep) {
            // With a top-k bound, compacting tightens it and rows reaching
            // this point are rare, so compact early; without one, batch the
            // work.
            let floor = if self.bound.is_some() { 64 } else { 1024 };
            if self.rows.len() > k.saturating_mul(2).max(floor) {
                self.sort_keep();
                self.mem = self.rows.iter().map(row_size).sum();
            }
        }
    }

    /// Whether every row of a batch is kept (no filter, no page bound): the
    /// selection is then the dense range, never materialized.
    fn keeps_all(&self) -> bool {
        self.plan.filter.is_none() && self.page.is_none()
    }

    /// The rows of `b[start..end)` that the query keeps: visible to the
    /// page (`seq <= as_of`) and matching the filter. A selection, not a
    /// compacted copy: later work reads only these rows (spec
    /// STRATA-ARCH-03-006).
    fn select(
        &mut self,
        b: &Batch<'_>,
        start: usize,
        end: usize,
        sel: &mut Vec<u32>,
    ) -> Result<()> {
        sel.clear();
        let truth = match (&self.plan.filter, &mut self.vfilter) {
            (Some(_), Some(vf)) => Some(vf.eval(b, start, end)?),
            _ => None,
        };
        if let (None, Some(t)) = (&self.page, &truth) {
            // Common case: vectorized filter, no page bound.
            crate::kernels::push_true(t, start, sel);
            return Ok(());
        }
        for i in start..end {
            if let Some(p) = &self.page {
                if b.id(i)?.0 > p.as_of {
                    continue; // committed after the first page
                }
            }
            let keep = match (&self.plan.filter, &truth) {
                (None, _) => true,
                (Some(_), Some(t)) => t[i - start] == Some(true),
                (Some(f), None) => eval_truth(f, b, i)? == Some(true),
            };
            if keep {
                sel.push(i as u32);
            }
        }
        Ok(())
    }

    /// Whether the plan is a global `count(*)`-only aggregate: counted from
    /// selection sizes, without visiting rows.
    fn count_only(&self) -> bool {
        let p = self.plan;
        p.aggregate
            && p.group_by.is_empty()
            && !p.aggregates.is_empty()
            && p.aggregates
                .iter()
                .all(|(f, a)| *f == AggFunc::Count && a.is_none())
    }

    /// The group of row `i` (created on first sight, keeping first-seen
    /// order): its key bytes, built in a reused buffer straight from the
    /// batch, are hashed and probed.
    #[inline]
    fn group_index(&mut self, b: &Batch<'_>, i: usize, key_srcs: &[KeySrc<'_>]) -> Result<usize> {
        if let [src] = key_srcs {
            // A key that is there in its encoded form is looked up as it is.
            if let Some(g) = src.encoded(i).and_then(|k| self.groups.find_single(k)) {
                return Ok(g);
            }
        }
        // Per key a u32 length then its group_key_bytes.
        let mut enc = Encoder::from_vec(std::mem::take(&mut self.key_buf));
        for src in key_srcs {
            if let Some(k) = src.encoded(i) {
                enc.put_bytes_u32(k);
                continue;
            }
            let at = enc.len();
            enc.put_u32(0);
            src.encode(b, i, &mut enc)?;
            let n = (enc.len() - at - 4) as u32;
            let mut buf = enc.into_inner();
            buf[at..at + 4].copy_from_slice(&n.to_le_bytes());
            enc = Encoder::from_vec(buf);
        }
        let mut kb = enc.into_inner();
        let h = self.groups.hash(&kb);
        let idx = match self.groups.find(h, &kb) {
            Some(g) => g,
            None => self.new_group(i, h, &kb)?,
        };
        kb.clear();
        self.key_buf = kb;
        Ok(idx)
    }

    /// Add the group of row `i`, whose key bytes are `kb`, or put the row aside
    /// for the disk ([`spill::NOT_HELD`]).
    ///
    /// Only the key bytes are stored; key values are decoded from them once, at
    /// output. Growth of the table or its arrays is reserved before it is
    /// allocated (STRATA-SYS-09-002); then the actual heap change is charged,
    /// plus the states' own heap (estimated).
    #[inline]
    fn new_group(&mut self, i: usize, h: u64, kb: &[u8]) -> Result<usize> {
        let grow = self.groups.growth_bytes(kb.len());
        if self.spill.is_some() && !self.admits_group(grow)? {
            self.hold_row(i, h, kb);
            return Ok(spill::NOT_HELD);
        }
        let states = self.plan.aggregates.iter().map(|(f, _)| AggState::new(*f));
        self.mem += STATE_HEAP_BYTES * self.plan.aggregates.len();
        if grow == 0 {
            // Fits what is allocated: the heap does not change.
            return Ok(self.groups.insert(h, kb, states));
        }
        self.acct
            .set_usage(self.mem as u64 + grow as u64 + self.batch_mem)
            .map_err(|e| self.memory_error(e))?;
        let before = self.groups.heap_bytes();
        let g = self.groups.insert(h, kb, states);
        self.mem += self.groups.heap_bytes().saturating_sub(before);
        Ok(g)
    }

    /// Process the rows of `b`: those in `kept` (already filtered, counted as
    /// scanned and cut to an unsorted `LIMIT`), or all of them.
    fn process(&mut self, b: &Batch<'_>, kept: Option<&[u32]>) -> Result<()> {
        let plan = self.plan;
        if plan.aggregate {
            let coded = plan.group_by.iter().filter_map(bucketed).count();
            if coded > 0 {
                self.batch_mem += (coded * TimeBuckets::ROW_BYTES * b.len) as u64;
                self.reserve_batch()?;
            }
        }
        let key_srcs: Vec<KeySrc<'_>> = if plan.aggregate {
            plan.group_by
                .iter()
                .map(|g| b.key_source(g, kept))
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        // Aggregation on codes (STRATA-SYS-09-008): when every key is a
        // dictionary or byte code column and their combined code space is
        // small, a dense array maps a row's combined code to its group, so
        // each distinct key is hashed and probed once per batch. With only
        // `count(*)`, rows are counted per code and added at the end.
        let domains: Option<Vec<usize>> =
            (plan.aggregate && !key_srcs.is_empty() && self.opts.enable_dense_groups)
                .then(|| {
                    key_srcs
                        .iter()
                        .map(KeySrc::domain)
                        .collect::<Option<Vec<_>>>()
                })
                .flatten()
                .filter(|d| {
                    d.iter()
                        .try_fold(1usize, |acc, x| acc.checked_mul(*x))
                        .is_some_and(|n| n <= DENSE_GROUP_CODES)
                });
        let star_only = plan
            .aggregates
            .iter()
            .all(|(f, a)| *f == AggFunc::Count && a.is_none());
        let space = domains.as_ref().map_or(0, |d| d.iter().product());
        let mut dense_group: Vec<u32> = vec![u32::MAX; space];
        let mut dense_count: Vec<u64> = if star_only {
            vec![0; space]
        } else {
            Vec::new()
        };
        if space > 0 {
            self.stats.dense_group_batches += 1;
        }
        // Arguments read in place (ADR-0051); `None` = evaluate per row.
        let mut arg_srcs: Vec<Option<crate::args::ArgSrc<'_>>> =
            if plan.aggregate && self.opts.enable_arg_refs {
                plan.aggregates
                    .iter()
                    .map(|(f, a)| match (f, a) {
                        (AggFunc::ApproxCountDistinct, Some(a)) => b.arg_source(a, true).map(Some),
                        (AggFunc::CountDistinct | AggFunc::ApproxTopK(_), Some(a)) => {
                            b.arg_source(a, false).map(|s| Some(s.with_code_cache()))
                        }
                        (_, Some(a)) => b.arg_source(a, false).map(Some),
                        (_, None) => Ok(None),
                    })
                    .collect::<Result<_>>()?
            } else if self.uses_bound() && self.opts.enable_arg_refs {
                // The sort keys, compared with the bound for every row.
                plan.order
                    .iter()
                    .map(|(s, _)| b.arg_source(sort_expr(plan, s)?, false).map(Some))
                    .collect::<Result<_>>()?
            } else {
                Vec::new()
            };
        if plan.aggregate {
            self.stats.args_in_place +=
                arg_srcs.iter().flatten().filter(|a| a.in_place()).count() as u64;
        }
        // The hash caches live for this batch: charged while it runs.
        let arg_bytes: usize = arg_srcs.iter().flatten().map(|a| a.heap_bytes()).sum();
        self.mem += arg_bytes;
        let r = self.process_rows(
            b,
            &key_srcs,
            &mut arg_srcs,
            domains.as_deref(),
            &mut dense_group,
            &mut dense_count,
            kept,
        );
        self.mem = self.mem.saturating_sub(arg_bytes);
        // Counts per code into their groups.
        for (c, n) in dense_count.iter().enumerate() {
            if *n > 0 {
                let g = dense_group[c] as usize;
                for st in self.groups.states_mut(g) {
                    st.update_count(*n);
                }
            }
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn process_rows(
        &mut self,
        b: &Batch<'_>,
        key_srcs: &[KeySrc<'_>],
        arg_srcs: &mut [Option<crate::args::ArgSrc<'_>>],
        domains: Option<&[usize]>,
        dense_group: &mut [u32],
        dense_count: &mut [u64],
        kept: Option<&[u32]>,
    ) -> Result<()> {
        let count_only = self.count_only();
        if let Some(kept) = kept {
            for rows in kept.chunks(crate::vector::CHUNK) {
                if self.spill.is_some() {
                    self.make_room(dense_group, dense_count)?;
                }
                self.check_budget()?;
                self.refresh_bound();
                self.emit_ready()?;
                if count_only {
                    self.count_rows(rows.len());
                    continue;
                }
                self.process_chunk(
                    b,
                    key_srcs,
                    arg_srcs,
                    domains,
                    dense_group,
                    dense_count,
                    Selected::Rows(rows.iter()),
                )?;
            }
            return Ok(());
        }
        let mut sel: Vec<u32> = Vec::with_capacity(crate::vector::CHUNK);
        let mut start = 0usize;
        while start < b.len {
            let end = (start + crate::vector::CHUNK).min(b.len);
            if self.spill.is_some() {
                self.make_room(dense_group, dense_count)?;
            }
            self.check_budget()?;
            self.refresh_bound();
            self.emit_ready()?;
            if self.limit_reached() {
                self.stats.early_stop = true;
                return Ok(());
            }
            let dense = self.keeps_all();
            if !dense {
                self.select(b, start, end, &mut sel)?;
            }
            let selected = if dense { end - start } else { sel.len() };
            if count_only {
                self.stats.rows_scanned += (end - start) as u64;
                self.count_rows(selected);
                start = end;
                continue;
            }
            let rows = if dense {
                Selected::Dense(start..end)
            } else {
                Selected::Rows(sel.iter())
            };
            let stopped = self.process_chunk(
                b,
                key_srcs,
                arg_srcs,
                domains,
                dense_group,
                dense_count,
                rows,
            )?;
            // Count rows up to the stopping point, as a row-at-a-time scan
            // would.
            let scanned_to = stopped.unwrap_or(end);
            self.stats.rows_scanned += (scanned_to - start) as u64;
            if stopped.is_some() {
                self.stats.early_stop = true;
                return Ok(());
            }
            start = end;
        }
        Ok(())
    }

    /// Fold `n` matching rows into a global `count(*)`-only aggregate.
    fn count_rows(&mut self, n: usize) {
        self.stats.rows_matched += n as u64;
        if n == 0 {
            return;
        }
        let aggs = &self.plan.aggregates;
        let h = self.groups.hash(&[]);
        let idx = match self.groups.find(h, &[]) {
            Some(g) => g,
            None => {
                self.mem += 64 + 48 * aggs.len();
                let states = aggs.iter().map(|(f, _)| AggState::new(*f));
                self.groups.insert(h, &[], states)
            }
        };
        for st in self.groups.states_mut(idx) {
            st.update_count(n as u64);
        }
    }

    /// Fold `rows` into their groups, one aggregate after the other.
    #[allow(clippy::too_many_arguments)]
    fn fold_chunk(
        &mut self,
        b: &Batch<'_>,
        key_srcs: &[KeySrc<'_>],
        arg_srcs: &mut [Option<crate::args::ArgSrc<'_>>],
        domains: Option<&[usize]>,
        dense_group: &mut [u32],
        dense_count: &mut [u64],
        rows: Selected<'_>,
    ) -> Result<()> {
        let mut at = std::mem::take(&mut self.at);
        at.clear();
        let mut codes = std::mem::take(&mut self.codes);
        if domains.is_some_and(|d| coded::combine(key_srcs, d, &rows, &mut codes)) {
            self.group_codes(
                b,
                key_srcs,
                &rows,
                &codes,
                dense_group,
                dense_count,
                &mut at,
            )?;
        } else {
            for i in rows {
                self.stats.rows_matched += 1;
                let g = match at.last() {
                    // Without keys every row is in the one group.
                    Some((_, g)) if key_srcs.is_empty() => *g,
                    _ => match held_group(self.group_index(b, i, key_srcs)?)? {
                        Some(g) => g,
                        None => continue,
                    },
                };
                at.push((i as u32, g));
            }
        }
        self.codes = codes;
        // The first error in row order is the query's: once an aggregate
        // failed, the others are folded only up to that row.
        let mut rows = &at[..];
        let mut failed = None;
        // Set when a state has no room for a value and may go to disk instead.
        let (spills, mut full) = (self.spill.is_some(), false);
        for (j, (f, arg)) in self.plan.aggregates.iter().enumerate() {
            use crate::args::ArgSrc;
            let src = arg_srcs.get_mut(j).and_then(Option::as_mut);
            let fold = Fold {
                groups: &mut self.groups,
                j,
                rows,
            };
            let (grown, err) = match (f, src, arg) {
                (AggFunc::Count, _, None) => fold.each(|st, _| {
                    st.update_count(1);
                    Ok(0)
                }),
                (AggFunc::Count, Some(src), _) => fold.count(b, src),
                (AggFunc::ApproxCountDistinct, Some(src), _) => fold.distinct(b, src),
                (AggFunc::CountDistinct | AggFunc::ApproxTopK(_), src, Some(a)) => {
                    let used = self.mem as u64 + self.batch_mem;
                    let (acct, opts) = (&mut self.acct, self.opts);
                    fold.hold(b, src, a, &mut |n| {
                        let usage = used + n as u64;
                        if spills {
                            full = !acct.try_set_usage(usage);
                            return if full { Err(no_room()) } else { Ok(()) };
                        }
                        acct.set_usage(usage).map_err(|e| memory_error(opts, e))
                    })
                }
                // Borrowed; cloned only into a new min/max.
                (_, Some(ArgSrc::Values(v)), _) => fold.values(|i| v[i].as_ref()),
                (_, Some(ArgSrc::Map(m, k)), _) => {
                    fold.values(|i| crate::kernels::attribute(&m[i], k))
                }
                (AggFunc::Min | AggFunc::Max, Some(src), _) => fold.extreme(b, src),
                (_, Some(src), _) => fold.each(|st, i| st.update_ref(src.get(b, i)?)),
                (_, None, Some(a)) => fold.each(|st, i| st.update(false, eval_expr(a, b, i)?)),
                (_, None, None) => fold.each(|st, _| st.update(true, None)),
            };
            self.mem += grown;
            if let Some((n, e)) = err {
                if full {
                    self.put_aside(rows, n, j)?;
                    dense_group.fill(u32::MAX);
                    break;
                }
                failed = Some((rows[n].0, e));
                rows = &rows[..n];
            }
        }
        self.at = at;
        if self.spill.is_some() {
            return self.spill_rows(b, arg_srcs, failed);
        }
        failed.map_or(Ok(()), |(_, e)| Err(e))
    }

    /// Fold `rows` into the query's groups or result rows. Returns the row
    /// an unsorted `LIMIT` stopped at, if it did.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn process_chunk(
        &mut self,
        b: &Batch<'_>,
        key_srcs: &[KeySrc<'_>],
        arg_srcs: &mut [Option<crate::args::ArgSrc<'_>>],
        domains: Option<&[usize]>,
        dense_group: &mut [u32],
        dense_count: &mut [u64],
        rows: Selected<'_>,
    ) -> Result<Option<usize>> {
        if self.plan.aggregate {
            self.fold_chunk(
                b,
                key_srcs,
                arg_srcs,
                domains,
                dense_group,
                dense_count,
                rows,
            )?;
            return Ok(None);
        }
        for i in rows {
            if self.limit_reached() {
                return Ok(Some(i));
            }
            let id = match (&self.page, self.pos_base) {
                (Some(_), _) => b.id(i)?,
                (None, Some(base)) => (base, i as u32),
                (None, None) => (0, 0),
            };
            self.stats.rows_matched += 1;
            if let Some(bound) = &self.bound {
                // Keys first: a row sorting strictly after the
                // bound has `k` rows ahead of it in any order of
                // ties, so its outputs are never built. The keys
                // are read in place (ADR-0054): most rows lose to
                // the bound and are never copied.
                if self.after_bound(b, i, id, bound, arg_srcs)? {
                    self.stats.topk_rows_skipped += 1;
                    continue;
                }
            }
            let maps = &mut self.maps;
            let out: Vec<Datum> = self
                .plan
                .outputs
                .iter()
                .enumerate()
                .map(|(j, o)| match (maps.get_mut(j), o) {
                    (Some(Some(m)), _) => Ok(Some(Value::Map(std::mem::take(&mut m[i])))),
                    (_, OutputSource::Row(e)) => eval_expr(e, b, i),
                    _ => Err(Error::internal("non-row output in row query")),
                })
                .collect::<Result<_>>()?;
            let keys: Vec<Datum> = self
                .plan
                .order
                .iter()
                .map(|(s, _)| match s {
                    SortSource::Hidden(e) => eval_expr(e, b, i),
                    SortSource::Output(j) => Ok(out[*j].clone()),
                })
                .collect::<Result<_>>()?;
            if let Some((ak, aid)) = self.page.as_ref().and_then(|p| p.after.as_ref()) {
                if cmp_position(&self.plan.order, (&keys, id), (ak, *aid)).is_le() {
                    continue; // at or before the cursor: returned already
                }
            }
            let r = Row { out, keys, id };
            self.mem += row_size(&r);
            self.rows.push(r);
            if self.bound.is_none() && self.keep == Some(self.rows.len()) {
                self.first_bound();
            }
            self.maybe_compact();
        }
        Ok(None)
    }
}

/// One aggregate (`j`) of the groups of `rows` (row, group).
struct Fold<'f> {
    groups: &'f mut crate::groups::GroupTable<AggState>,
    j: usize,
    rows: &'f [(u32, u32)],
}

impl Fold<'_> {
    /// Run `f` on every row's state. Returns the heap growth `f` reported
    /// and, if it failed, the position in `rows` it failed at.
    #[inline]
    fn each(
        self,
        mut f: impl FnMut(&mut AggState, usize) -> Result<usize>,
    ) -> (usize, Option<(usize, Error)>) {
        let mut grown = 0;
        let (states, n_aggs) = self.groups.all_states_mut();
        for (n, (i, g)) in self.rows.iter().enumerate() {
            let st = &mut states[*g as usize * n_aggs + self.j];
            match f(st, *i as usize) {
                Ok(x) => grown += x,
                Err(e) => return (grown, Some((n, e))),
            }
        }
        (grown, None)
    }
}

fn row_size(r: &Row) -> usize {
    64 + r
        .out
        .iter()
        .chain(r.keys.iter())
        .map(datum_size)
        .sum::<usize>()
}

/// The first `ORDER BY` key when it is a plain column a source can bound
/// from metadata, with its direction (`true`: descending).
fn first_sort_field(plan: &Plan) -> Option<(stratadb_storage::scan::SortField, bool)> {
    use stratadb_storage::scan::SortField;
    let (src, desc) = plan.order.first()?;
    let e = match src {
        SortSource::Hidden(e) => e,
        SortSource::Output(i) => match plan.outputs.get(*i)? {
            OutputSource::Row(e) => e,
            _ => return None,
        },
    };
    let Expr::Column(c) = e else {
        return None;
    };
    let f = match c {
        ColumnRef::EventTime => SortField::EventTime,
        other => SortField::Field(crate::plan::stat_field(other)?),
    };
    Some((f, *desc))
}

/// True when the first `ORDER BY` key is the plain `event_time` column.
fn first_key_is_event_time(plan: &Plan) -> bool {
    let is_et = |e: &Expr| matches!(e, Expr::Column(ColumnRef::EventTime));
    match plan.order.first() {
        Some((SortSource::Hidden(e), _)) => is_et(e),
        Some((SortSource::Output(i), _)) => {
            matches!(plan.outputs.get(*i), Some(OutputSource::Row(e)) if is_et(e))
        }
        None => false,
    }
}

/// Whether the pagination state excludes every row of `seg`. Sound because a
/// row is returned only if `seq <= as_of` and its position sorts strictly
/// after the cursor, which requires (ingest order) `seq >= cursor seq`, or
/// (first key `event_time`) `event_time` on the far side of the cursor's.
fn cursor_prunes(seg: &dyn ScanSource, plan: &Plan, p: &PageCtx) -> bool {
    let (min_seq, max_seq) = seg.seq_range();
    if min_seq > p.as_of {
        return true;
    }
    let Some((keys, (seq, _))) = &p.after else {
        return false;
    };
    if plan.order.is_empty() {
        return max_seq < *seq;
    }
    if let (true, Some(Some(Value::Timestamp(t)))) = (first_key_is_event_time(plan), keys.first()) {
        let (min_t, max_t) = seg.event_time_range();
        let desc = plan.order[0].1;
        return if desc { min_t > *t } else { max_t < *t };
    }
    false
}

/// What a plan needs from a source. Attribute scopes the plan references
/// only through specific keys are requested per key.
fn column_request<'p>(
    plan: &'p Plan,
    needed: &'p [ColumnId],
    projection: bool,
) -> ColumnRequest<'p> {
    ColumnRequest {
        columns: needed,
        attr_keys: &plan.attr_keys,
        whole_attributes: plan.whole_attributes,
        resource_keys: &plan.resource_keys,
        whole_resource: plan.whole_resource,
        raw_attr_keys: &plan.raw_group_attr_keys,
        raw_resource_keys: &plan.raw_group_resource_keys,
        projection,
    }
}

/// The rows of a chunk that a query keeps (spec STRATA-ARCH-03-006): the
/// whole range when nothing filters, otherwise the selected indices. Rows
/// are never copied or compacted.
enum Selected<'a> {
    Dense(std::ops::Range<usize>),
    Rows(std::slice::Iter<'a, u32>),
}

impl Selected<'_> {
    /// The `n`-th of the rows. Panics if there are no more than `n`.
    fn row(&self, n: usize) -> usize {
        match self {
            Selected::Dense(r) => r.start + n,
            Selected::Rows(it) => it.as_slice()[n] as usize,
        }
    }
}

impl Iterator for Selected<'_> {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        match self {
            Selected::Dense(r) => r.next(),
            Selected::Rows(it) => it.next().map(|&i| i as usize),
        }
    }
}

/// Result of scanning one segment in a parallel work item.
struct Partial {
    stats: QueryStats,
    /// A cached partial used instead of `groups` (partial cache hit).
    cached: Option<Arc<crate::partial_cache::CachedPartial>>,
    rows: Vec<Row>,
    /// Groups in first-seen order: (key bytes, key values, states).
    groups: crate::groups::GroupTable<AggState>,
    mem: usize,
    /// The worker's reservation for `rows` and `groups`, handed over with
    /// them.
    acct: Accountant,
}

/// What a cached per-segment partial depends on, besides the segment
/// (spec STRATA-ARCH-09-002; see `partial_cache`).
struct PartialKey {
    /// Tenant, table, `GROUP BY`, aggregates and the non-time conjuncts.
    canon: Arc<str>,
    split: crate::plan::TimeSplit,
}

impl PartialKey {
    /// `Some` for aggregate queries with a partial cache (not EXPLAIN, not
    /// paginated).
    fn of(plan: &Plan, opts: &QueryOptions, paged: bool, tenant: &TenantId) -> Option<Self> {
        opts.partial_cache.as_ref()?;
        if !plan.aggregate || paged || plan.explain != crate::ast::ExplainMode::None {
            return None;
        }
        let split = crate::plan::TimeSplit::of(plan.filter.as_ref());
        let canon = format!(
            "v1|{}|{:?}|{:?}|{:?}|{:?}",
            tenant.as_str(),
            plan.table,
            plan.group_by,
            plan.aggregates,
            split.residual
        );
        Some(PartialKey {
            canon: Arc::from(canon),
            split,
        })
    }
}

/// Everything a scan task needs, owned so tasks can run on the shared pool
/// (`'static`) and outlive the query harmlessly: a late task finds `next`
/// past the end and returns.
struct ScanShared {
    plan: Plan,
    opts: QueryOptions,
    deadline: Instant,
    page: Option<PageCtx>,
    keep: Option<usize>,
    vfilter: Option<crate::vector::Filter>,
    late: Option<late::Stages>,
    budget: Arc<SharedBudget>,
    hasher: ahash::RandomState,
    group_hint: Option<GroupHint>,
    segs: Vec<Arc<dyn ScanSource>>,
    needed: Vec<ColumnId>,
    tenant: TenantId,
    /// Default-order positions of `segs` (ordered scans), see `Ctx::pos_base`.
    positions: Option<Vec<u64>>,
    /// The query's partial cache key, when its partials can be cached.
    partial_key: Option<PartialKey>,
    /// With the place of the first of `segs` in scan order.
    spill: Option<(Arc<spill::Spill>, u64)>,
    /// Next segment index to claim.
    next: std::sync::atomic::AtomicUsize,
    /// Workers that claimed at least one segment.
    participants: std::sync::atomic::AtomicUsize,
    /// Per-segment results; every claimed index is filled exactly once.
    slots: std::sync::Mutex<(usize, Vec<Option<Result<Partial>>>)>,
    filled: std::sync::Condvar,
}

impl ScanShared {
    /// Every segment has been claimed by some worker.
    fn all_claimed(&self) -> bool {
        self.next.load(AtomicOrdering::Relaxed) >= self.segs.len()
    }

    /// Sleep until a segment result is filled in or `max` passes.
    fn wait_progress(&self, max: Duration) {
        let st = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let before = st.0;
        let _ = self
            .filled
            .wait_timeout_while(st, max, |s| s.0 == before)
            .unwrap_or_else(|e| e.into_inner());
    }

    /// Claim and scan one segment (one morsel). Returns false when no
    /// segment is left or the query stopped. `helper`: running on a pool
    /// worker, whose CPU time is recorded in its partial results (the
    /// calling thread measures its own).
    fn step(&self, helper: bool, first: &mut bool) -> bool {
        {
            if self.budget.stop.load(AtomicOrdering::Relaxed) {
                return false;
            }
            let i = self.next.fetch_add(1, AtomicOrdering::Relaxed);
            if i >= self.segs.len() {
                return false;
            }
            if std::mem::take(first) {
                self.participants.fetch_add(1, AtomicOrdering::Relaxed);
            }
            // From here slot `i` must be filled, whatever happens (a panic
            // fills it through the guard).
            let mut guard = SlotGuard {
                shared: self,
                i,
                done: false,
            };
            let cpu = helper.then(stratadb_common::cpu::thread_cpu_time);
            let mut r = self.scan_one(i);
            if let (Some(c), Ok(p)) = (cpu, r.as_mut()) {
                p.stats.cpu = stratadb_common::cpu::thread_cpu_time().saturating_sub(c);
            }
            if r.is_err() {
                self.budget.stop.store(true, AtomicOrdering::Relaxed);
            }
            guard.fill(r);
        }
        self.next.load(AtomicOrdering::Relaxed) < self.segs.len()
    }

    fn scan_one(&self, i: usize) -> Result<Partial> {
        let seg = &self.segs[i];
        let cacheable = match (&self.opts.partial_cache, &self.partial_key, seg.identity()) {
            (Some(cache), Some(key), Some(uid)) => {
                let time = if key.split.covers(seg.event_time_range()) {
                    None
                } else {
                    Some((key.split.lo, key.split.hi))
                };
                Some((cache, key, time, uid))
            }
            _ => None,
        };
        if let Some((cache, key, time, uid)) = &cacheable {
            // Storage re-checks ownership on every read; a cache hit reads
            // nothing, so check it here.
            if !seg.owned_by(&self.tenant) {
                return Err(Error::internal("segment of another tenant in a scan"));
            }
            if let Some(hit) = cache.get(&key.canon, *time, *uid) {
                let stats = QueryStats {
                    partials_from_cache: 1,
                    rows_from_cache: hit.rows_scanned,
                    ..QueryStats::default()
                };
                return Ok(Partial {
                    stats,
                    mem: hit.bytes,
                    cached: Some(hit),
                    rows: Vec::new(),
                    groups: crate::groups::GroupTable::new(0),
                    acct: Accountant::new(None, DEFAULT_BATCH_BYTES, Duration::ZERO),
                });
            }
        }
        let mut p = Ctx::new(
            &self.plan,
            &self.opts,
            self.deadline,
            self.page.clone(),
            self.keep,
            self.vfilter.clone(),
            Arc::clone(&self.budget),
        );
        p.late = self.late.clone();
        p.pos_base = self.positions.as_ref().and_then(|v| v.get(i).copied());
        p.groups =
            crate::groups::GroupTable::with_hasher(self.plan.aggregates.len(), self.hasher.clone());
        if let Some((s, first)) = &self.spill {
            p.join_spill(s, first + i as u64);
        }
        if let Some(h) = self.group_hint {
            p.presize_groups(h.for_rows(seg.rows()));
        }
        p.check_budget()?;
        if p.bound_excludes(&*self.segs[i]) {
            p.stats.sources_skipped_by_bound += 1;
        } else if p.scan(
            &*self.segs[i],
            &self.needed,
            &self.tenant,
            self.opts.enable_map_projection,
        )? {
            p.stats.segments_scanned += 1;
        }
        p.check_budget()?;
        p.stats.filter_reorders = p.filter_reorders();
        if p.sorted() && p.opts.enable_normalized_sort && !p.rows.is_empty() {
            // Sort this segment's rows here, on the scan worker; the query
            // thread only merges the sorted runs (STRATA-SYS-14-001).
            p.sort_keep();
            p.mem = p.rows.iter().map(row_size).sum();
        }
        // The batch is gone; the partial waits for its merge holding only
        // what it uses (1 MiB of slack per parked partial would exhaust the
        // query limit over ~256 segments).
        p.batch_mem = 0;
        let spilled = p.finish_partial()?;
        p.acct.trim(p.mem as u64);
        let empty = crate::groups::GroupTable::new(0);
        if let Some((cache, key, time, uid)) = cacheable.filter(|_| !spilled) {
            // Partials answered from metadata are cheaper than a cache hit.
            if p.stats.sources_from_metadata == 0 && cache.accepts(&key.canon, &p.groups) {
                if let Some(frozen) = p.groups.freeze() {
                    cache.put(&key.canon, time, uid, frozen, p.stats.rows_scanned);
                }
            }
        }
        Ok(Partial {
            stats: std::mem::take(&mut p.stats),
            cached: None,
            rows: std::mem::take(&mut p.rows),
            groups: std::mem::replace(&mut p.groups, empty),
            mem: p.mem,
            acct: std::mem::replace(
                &mut p.acct,
                Accountant::new(None, DEFAULT_BATCH_BYTES, Duration::ZERO),
            ),
        })
    }
}

/// Fills a claimed slot exactly once, also when the scan panics.
struct SlotGuard<'s> {
    shared: &'s ScanShared,
    i: usize,
    done: bool,
}

impl SlotGuard<'_> {
    fn fill(&mut self, r: Result<Partial>) {
        let mut st = self.shared.slots.lock().unwrap_or_else(|e| e.into_inner());
        st.1[self.i] = Some(r);
        st.0 += 1;
        self.done = true;
        self.shared.filled.notify_all();
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.shared.budget.stop.store(true, AtomicOrdering::Relaxed);
            self.fill(Err(Error::internal("scan task panicked")));
        }
    }
}

/// Estimated single-core scan cost per row scanned, by query shape.
/// Calibrated on HW-REF-7 (performance cores, one worker; report
/// 2026-11-26-scan-pool): filters 34–49 ns, GROUP BY 48–72 ns, LIKE 63 ns per
/// row. Sorting an aggregate's groups is negligible next to the scan; row
/// queries with ORDER BY pay for sort keys of matched rows. The VIII.12 cost
/// model replaces this.
fn est_ns_per_row(plan: &Plan) -> f64 {
    let mut ns = 30.0;
    if !plan.group_by.is_empty() {
        ns += 40.0;
    }
    if plan.filter.as_ref().is_some_and(contains_like) {
        ns += 30.0;
    }
    if !plan.aggregate && !plan.order.is_empty() {
        ns += 100.0;
    }
    ns
}

fn contains_like(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        if matches!(x, Expr::Like { .. }) {
            found = true;
        }
    });
    found
}

/// The query's class cell (`normal` when none was given).
fn query_class(opts: &QueryOptions) -> Arc<stratadb_common::workload::ClassCell> {
    opts.class.clone().unwrap_or_else(|| {
        Arc::new(stratadb_common::workload::ClassCell::new(
            stratadb_common::workload::WorkClass::Normal,
        ))
    })
}

/// The k-th kept row's first sort key once `k` rows are kept (rows sorted).
fn kth_key(ctx: &mut Ctx<'_>, k: usize) -> Option<Datum> {
    if ctx.rows.len() < k || k == 0 {
        return None;
    }
    ctx.sort_keep();
    ctx.mem = ctx.rows.iter().map(row_size).sum();
    ctx.rows.get(k - 1).and_then(|r| r.keys.first()).cloned()
}

/// `ORDER BY key [ASC|DESC] ... LIMIT k` for any key sources can bound from
/// metadata (`event_time` from footers and memtable windows, other columns
/// from column statistics; STRATA-SYS-14-003/004, ADR-0040, ADR-0048):
/// visit sources (segments, then memtable windows, in the default scan
/// order numbered as positions) best-first by their best possible key
/// (`ScanSource::best_key`), sources without one first. Segments are read
/// in waves of 1, 2, 4, ... up to `workers` on the pool. Before each
/// source, once `k` rows are kept, a source whose best key sorts strictly
/// after the k-th kept row's cannot contribute, and neither can any later
/// one: the scan stops. Rows carry their default-order position, so
/// ties break exactly as in the default scan, and the result is identical.
#[allow(clippy::too_many_arguments)]
fn scan_ordered(
    ctx: &mut Ctx<'_>,
    snapshot: &Snapshot,
    to_scan: &[&Arc<dyn ScanSource>],
    needed: &[ColumnId],
    tenant: &TenantId,
    workers: usize,
    pool: &crate::pool::ScanPool,
) -> Result<()> {
    let plan = ctx.plan;
    let opts = ctx.opts;
    let Some((field, desc)) = first_sort_field(plan) else {
        return Err(Error::internal("ordered scan without a bounded sort key"));
    };
    let k = ctx.keep.unwrap_or(usize::MAX);
    let mut chunks = Vec::new();
    for chunk in snapshot.memory_chunks(MEMORY_WINDOW_ROWS) {
        if !chunk.owned_by(tenant) {
            return Err(Error::internal("snapshot contains another tenant's row"));
        }
        if opts.enable_pruning && chunk.prune(&plan.pruning).is_some() {
            ctx.stats.memory_chunks_pruned += 1;
            continue;
        }
        chunks.push(chunk);
    }
    // (position, best first key, segment index or memtable chunk index)
    enum Src {
        Seg(usize),
        Mem(usize),
    }
    let n = to_scan.len();
    let mut order: Vec<(u64, Option<Datum>, Src)> = to_scan
        .iter()
        .enumerate()
        .map(|(i, s)| (i as u64, s.best_key(&field, desc), Src::Seg(i)))
        .chain(
            chunks
                .iter()
                .enumerate()
                .map(|(j, c)| ((n + j) as u64, c.best_key(&field, desc), Src::Mem(j))),
        )
        .collect();
    // Sources without a bound first (never skipped), then best-first; ties
    // by position. Positions become row identities, so ties between rows
    // resolve as in the default order whatever order sources are read in.
    let dir = |a: &Datum, b: &Datum| {
        let o = eval::sort_cmp(a, b);
        if desc {
            o.reverse()
        } else {
            o
        }
    };
    order.sort_by(|a, b| match (&a.1, &b.1) {
        (None, None) => a.0.cmp(&b.0),
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(x), Some(y)) => dir(x, y).then(a.0.cmp(&b.0)),
    });
    // Every row of a source whose best key sorts after the k-th row's key
    // sorts after the k-th row; later sources are no better.
    let hopeless = |best: &Option<Datum>, kth: &Datum| {
        best.as_ref()
            .is_some_and(|b| dir(b, kth) == std::cmp::Ordering::Greater)
    };
    let mut kth = None;
    let mut i = 0;
    let mut used_workers = 0usize;
    // Waves grow 1, 2, 4, ... up to `workers`: the first sources usually
    // settle the k-th row, and harder cases still reach full parallelism.
    let mut wave_cap = 1usize;
    // Rows of the memtable windows read since `kth` was computed.
    let mut unsorted = 0u64;
    while i < order.len() {
        ctx.check_budget()?;
        if kth.as_ref().is_some_and(|t| hopeless(&order[i].1, t)) {
            ctx.stats.sources_skipped_by_order += (order.len() - i) as u64;
            ctx.stats.early_stop = true;
            break;
        }
        match order[i].2 {
            Src::Mem(j) => {
                ctx.pos_base = Some(order[i].0);
                let c = &chunks[j];
                if ctx.scan(c, needed, tenant, false)? {
                    ctx.stats.memory_rows_scanned += c.rows();
                }
                ctx.pos_base = None;
                used_workers = used_workers.max(1);
                unsorted += c.rows();
                i += 1;
            }
            Src::Seg(_) => {
                // A wave of consecutive segments still worth reading.
                let mut wave: Vec<&Arc<dyn ScanSource>> = Vec::new();
                let mut pos: Vec<u64> = Vec::new();
                while i < order.len() && wave.len() < wave_cap.min(workers.max(1)) {
                    let Src::Seg(si) = order[i].2 else { break };
                    if kth.as_ref().is_some_and(|t| hopeless(&order[i].1, t)) {
                        break;
                    }
                    wave.push(to_scan[si]);
                    pos.push(order[i].0);
                    i += 1;
                }
                if wave.len() > 1 {
                    scan_parallel(ctx, &wave, needed, tenant, wave.len(), pool, Some(&pos))?;
                    used_workers = used_workers.max(ctx.stats.scan_workers);
                } else {
                    for (s, p) in wave.iter().zip(&pos) {
                        ctx.pos_base = Some(*p);
                        if ctx.scan(&***s, needed, tenant, opts.enable_map_projection)? {
                            ctx.stats.segments_scanned += 1;
                        }
                        ctx.pos_base = None;
                    }
                    used_workers = used_workers.max(1);
                }
                wave_cap = wave_cap.saturating_mul(2);
            }
        }
        // Finding the k-th key sorts the kept rows. Memtable windows can be
        // much smaller than `k`: then several are read in between.
        let read_on = match order.get(i) {
            Some((_, _, Src::Mem(j))) => unsorted + chunks[*j].rows() <= k.min(4096) as u64,
            _ => false,
        };
        if !read_on {
            kth = kth_key(ctx, k).or(kth);
            unsorted = 0;
        }
    }
    ctx.stats.scan_workers = used_workers;
    Ok(())
}

/// Per-worker CPU target for interactive queries (STRATA-SYS-11-008).
pub const TARGET_MS_PER_WORKER: f64 = 5.0;

/// Below this estimated CPU time a query never uses more than
/// [`SMALL_QUERY_MAX_WORKERS`] workers (STRATA-SYS-01-006).
pub const SMALL_QUERY_MS: f64 = 2.0;
pub const SMALL_QUERY_MAX_WORKERS: usize = 4;

/// Degree of parallelism for scanning `segs`, given `idle_workers` (pool
/// workers not running or holding queued tasks).
///
/// * Base (STRATA-SYS-11-008): `ceil(est_cpu_ms / target_ms_per_worker)`,
///   clamped to `1..=min(parallelism, segments)`. This is what a query gets
///   when the pool is busy, so concurrent queries share workers instead of
///   each fanning out.
/// * When workers are idle, a query may also use them, up to
///   `min(parallelism, segments)`. Queries under 2 ms of estimated work stay
///   at no more than 4 workers (STRATA-SYS-01-006). On this engine fan-out
///   costs little extra CPU and cuts latency 2–4× for 1–5 ms queries, which
///   the base formula alone would scan on one worker (report
///   2026-11-26-scan-pool; ADR-0006).
///
/// `target_ms_per_worker = 0` always uses `min(parallelism, segments)`.
pub(crate) fn scan_dop(
    plan: &Plan,
    segs: &[&Arc<dyn ScanSource>],
    opts: &QueryOptions,
    idle_workers: usize,
) -> (usize, f64) {
    let rows: u64 = segs.iter().map(|s| s.rows()).sum();
    let est_ms = rows as f64 * est_ns_per_row(plan) / 1e6;
    let max = opts.parallelism.max(1).min(segs.len().max(1));
    if opts.target_ms_per_worker <= 0.0 {
        return (max, est_ms);
    }
    let base = ((est_ms / opts.target_ms_per_worker).ceil() as usize).clamp(1, max);
    let cap = if est_ms < SMALL_QUERY_MS {
        SMALL_QUERY_MAX_WORKERS.min(max)
    } else {
        max
    };
    let idle = (1 + idle_workers).min(cap);
    (base.max(idle).min(max), est_ms)
}

/// Scan `segs` with up to `workers` workers: this thread plus up to
/// `workers - 1` tasks on the shared pool (fewer when the pool is busy;
/// STRATA-SYS-11-008). One partial result per segment is merged into `ctx`
/// **in segment order**, so result rows (after a stable sort) and group
/// order are exactly those of a sequential scan. The first failing segment
/// (lowest index) determines the error.
fn scan_parallel(
    ctx: &mut Ctx<'_>,
    segs: &[&Arc<dyn ScanSource>],
    needed: &[ColumnId],
    tenant: &TenantId,
    workers: usize,
    pool: &crate::pool::ScanPool,
    positions: Option<&[u64]>,
) -> Result<()> {
    let n = segs.len();
    let shared = Arc::new(ScanShared {
        spill: ctx.begin_scan()?,
        partial_key: PartialKey::of(ctx.plan, ctx.opts, ctx.page.is_some(), tenant),
        positions: positions.map(<[u64]>::to_vec),
        plan: ctx.plan.clone(),
        opts: ctx.opts.clone(),
        deadline: ctx.deadline,
        page: ctx.page.clone(),
        keep: ctx.keep,
        vfilter: ctx.vfilter.clone(),
        late: ctx.late.clone(),
        budget: Arc::clone(&ctx.budget),
        hasher: ctx.groups.hasher(),
        group_hint: ctx.group_hint,
        segs: segs.iter().map(|s| Arc::clone(*s)).collect(),
        needed: needed.to_vec(),
        tenant: tenant.clone(),
        next: std::sync::atomic::AtomicUsize::new(0),
        participants: std::sync::atomic::AtomicUsize::new(0),
        slots: std::sync::Mutex::new((0, (0..n).map(|_| None).collect())),
        filled: std::sync::Condvar::new(),
    });
    let tag = crate::pool::Tag {
        class: query_class(ctx.opts),
        tenant: crate::pool::tenant_key(tenant),
        est_step_ns: (ctx.stats.est_cpu_ms * 1e6 / n.max(1) as f64).max(1e4),
    };
    let helpers = workers
        .saturating_sub(1)
        .min(pool.free_slots_for(tag.class.get()));
    let mut queued = 0;
    for _ in 0..helpers {
        let s = Arc::clone(&shared);
        let mut first = true;
        let task: crate::pool::Task = Box::new(move || {
            if s.step(true, &mut first) {
                crate::pool::Step::Again
            } else {
                crate::pool::Step::Done
            }
        });
        match pool.try_submit_task(tag.clone(), task) {
            Ok(()) => queued += 1,
            Err(_) => break, // saturated: this thread does the rest
        }
    }
    // This thread's share, preempted at its morsel boundaries by
    // higher-class work (spec VIII.11.1):
    // - a waiting higher-class morsel runs here first (CPU lent);
    // - while higher-class work is busy in the pool and this query's own
    //   helper tasks hold its scan, this thread sleeps instead of scanning,
    //   so the rest of the scan runs at its class's weighted share of the
    //   pool. A query without helpers always scans itself (progress).
    let mut first = true;
    let mut lent = Duration::ZERO;
    loop {
        let class = tag.class.get();
        if let Some(d) = pool.help_higher(class) {
            lent += d;
            continue;
        }
        if queued > 0 && !shared.all_claimed() && pool.higher_busy(class) {
            ctx.stats.scan_yields += 1;
            shared.wait_progress(Duration::from_millis(2));
            continue;
        }
        if !shared.step(false, &mut first) {
            break;
        }
    }
    ctx.stats.cpu_lent += lent;
    // No index is claimed after this; every claimed index gets filled.
    let claimed = shared.next.fetch_max(n, AtomicOrdering::Relaxed).min(n);
    let results: Vec<Option<Result<Partial>>> = {
        let mut st = shared.slots.lock().unwrap_or_else(|e| e.into_inner());
        while st.0 < claimed {
            st = shared.filled.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        std::mem::take(&mut st.1)
    };
    ctx.stats.scan_workers = shared.participants.load(AtomicOrdering::Relaxed).max(1);
    ctx.stats.scan_tasks_queued = queued;
    // Report the first real error in segment order; a "worker failed"
    // cancellation is only a symptom of another worker's error.
    let user_cancel = ctx
        .opts
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(AtomicOrdering::Relaxed));
    let err_at = |real_only: bool| {
        results.iter().position(|r| match r {
            Some(Err(e)) => !real_only || e.kind() != ErrorKind::Cancelled || user_cancel,
            _ => false,
        })
    };
    if let Some(i) = err_at(true).or_else(|| err_at(false)) {
        let mut results = results;
        if let Some(Err(e)) = results.swap_remove(i) {
            return Err(e);
        }
        return Err(Error::internal("parallel scan error vanished"));
    }
    let merge = ctx.sorted() && ctx.opts.enable_normalized_sort;
    let mut runs: Vec<Vec<Row>> = Vec::new();
    if merge && !ctx.rows.is_empty() {
        // Rows already held come first in the concatenation order.
        ctx.sort_keep();
        runs.push(std::mem::take(&mut ctx.rows));
    }
    for (i, p) in results.into_iter().flatten().enumerate() {
        let mut p = p?;
        let s = &mut ctx.stats;
        s.segments_scanned += p.stats.segments_scanned;
        s.sources_from_metadata += p.stats.sources_from_metadata;
        s.dense_group_batches += p.stats.dense_group_batches;
        s.filter_reorders += p.stats.filter_reorders;
        s.column_cache_hits += p.stats.column_cache_hits;
        s.topk_rows_skipped += p.stats.topk_rows_skipped;
        s.sources_skipped_by_bound += p.stats.sources_skipped_by_bound;
        s.partials_from_cache += p.stats.partials_from_cache;
        s.args_in_place += p.stats.args_in_place;
        s.groups_presized += p.stats.groups_presized;
        s.rows_from_cache += p.stats.rows_from_cache;
        s.rows_materialized += p.stats.rows_materialized;
        s.rows_scanned += p.stats.rows_scanned;
        s.rows_matched += p.stats.rows_matched;
        s.bytes_read += p.stats.bytes_read;
        s.shredded_reads += p.stats.shredded_reads;
        s.cpu += p.stats.cpu;
        s.peak_memory_bytes = s.peak_memory_bytes.max(p.stats.peak_memory_bytes);
        if ctx.spill_partial(i, &mut p)? {
            continue;
        }
        ctx.mem += p.mem;
        ctx.acct.absorb(p.acct);
        if merge {
            if !p.rows.is_empty() {
                runs.push(p.rows);
            }
        } else {
            ctx.rows.extend(p.rows);
            ctx.maybe_compact();
        }
        // Partial groups in their first-seen order → global first-seen order.
        // A merged distinct sketch can outgrow both inputs (two exact lists
        // becoming a HyperLogLog): account the growth. The heap of a state
        // merged into another one is gone.
        let (mut grown, mut freed) = (0usize, 0usize);
        // A query that spills has reserved all this already.
        let ready = ctx.spill.is_some();
        let (used, opts, acct) = (ctx.mem, ctx.opts, &mut ctx.acct);
        if p.cached.is_some() && !ready {
            // No worker reserved what is about to be copied out of the cache.
            acct.set_usage(used as u64)
                .map_err(|e| memory_error(opts, e))?;
        }
        let mut merge_state = |a: &mut AggState, b: &AggState| -> Result<()> {
            let before = a.heap_bytes();
            a.merge(b, &mut |n| {
                if ready {
                    return Ok(());
                }
                acct.set_usage((used + grown + n).saturating_sub(freed) as u64)
                    .map_err(|e| memory_error(opts, e))
            })?;
            grown += a.heap_bytes().saturating_sub(before);
            freed += b.heap_bytes();
            Ok(())
        };
        match &p.cached {
            Some(c) => c.groups.merge_into(&mut ctx.groups, merge_state)?,
            None => p
                .groups
                .merge_into(&mut ctx.groups, |a, b| merge_state(a, &b))?,
        }
        ctx.mem = (ctx.mem + grown).saturating_sub(freed);
        ctx.merged_partial(i)?;
    }
    ctx.segments_done(n)?;
    if merge && !runs.is_empty() {
        // Row queries only (aggregates hold groups, not rows).
        ctx.stats.sort_runs_merged += runs.len() as u64;
        let order = &ctx.plan.order;
        ctx.rows = crate::sort::merge_runs(runs, ctx.keep, |a, b| {
            cmp_position(order, (&a.keys, a.id), (&b.keys, b.id))
        });
        ctx.sorted_rows = ctx.rows.len();
        ctx.mem = ctx.rows.iter().map(row_size).sum();
        ctx.note_bound();
    }
    // The merged context now owns the workers' rows/groups: rebase the
    // shared accounting on it before the memtable is processed.
    ctx.reported_rows = ctx.stats.rows_scanned;
    ctx.budget
        .rows
        .store(ctx.stats.rows_scanned, AtomicOrdering::Relaxed);
    ctx.budget
        .mem
        .store(ctx.mem as i64, AtomicOrdering::Relaxed);
    ctx.reported_mem = ctx.mem as i64;
    ctx.check_budget()
}

fn run(
    snapshot: &Snapshot,
    plan: &Plan,
    opts: &QueryOptions,
    page: Option<PageCtx>,
) -> Result<RunResult> {
    let spill = std::cell::OnceCell::new();
    let r = run_with(snapshot, plan, opts, page, &spill);
    let Some(spill) = spill.get() else {
        return r;
    };
    let r = r.map_err(|e| spill.earlier_error(plan, opts, e));
    spill.clear();
    r
}

/// [`run`]; `spilling` is set when the query may continue on disk.
fn run_with(
    snapshot: &Snapshot,
    plan: &Plan,
    opts: &QueryOptions,
    page: Option<PageCtx>,
    spilling: &std::cell::OnceCell<Arc<spill::Spill>>,
) -> Result<RunResult> {
    let started = Instant::now();
    let keep = match &page {
        Some(p) => Some(p.k),
        None => plan.limit.map(|l| usize::try_from(l).unwrap_or(usize::MAX)),
    };
    let late = late::Stages::of(plan, opts, page.is_some(), keep);
    let mut ctx = Ctx::new(
        plan,
        opts,
        started + opts.timeout,
        page,
        keep,
        plan.filter
            .as_ref()
            .filter(|_| opts.enable_vectorized && late.is_none())
            .map(crate::vector::Filter::new),
        Arc::new(SharedBudget::new(opts)),
    );
    ctx.late = late;
    ctx.stats.table = plan.table.name();
    ctx.meta = MetaPlan::of(plan, opts, ctx.page.is_some());
    // The rows of a built system table count against the query's memory.
    let built = snapshot.built_bytes();
    let _built = (built > 0)
        .then(|| Reservation::new(&ctx.budget.tracker, built, opts.memory_wait))
        .transpose()?;
    let tenant = snapshot.tenant();
    let sources = snapshot.sources();
    let mut to_scan = Vec::new();
    for seg in &sources {
        ctx.stats.segments_total += 1;
        if !seg.owned_by(tenant) {
            return Err(Error::internal(
                "snapshot contains another tenant's segment",
            ));
        }
        if ctx
            .page
            .as_ref()
            .is_some_and(|p| cursor_prunes(&**seg, plan, p))
        {
            ctx.stats.segments_pruned_cursor += 1;
            continue;
        }
        let why = opts
            .enable_pruning
            .then(|| seg.prune(&plan.pruning))
            .flatten();
        match why {
            Some(Pruned::Time) => ctx.stats.segments_pruned_time += 1,
            Some(Pruned::Keys) => ctx.stats.segments_pruned_keys += 1,
            Some(Pruned::Severity) => ctx.stats.segments_pruned_severity += 1,
            Some(Pruned::Equals(_)) => ctx.stats.segments_pruned_bloom += 1,
            Some(Pruned::Like(_)) => ctx.stats.segments_pruned_ngram += 1,
            Some(Pruned::Stats(_)) => ctx.stats.segments_pruned_stats += 1,
            None => to_scan.push(seg),
        }
        if let Some(name) = why.and_then(|w| plan.pruning.index_name(w)) {
            if !ctx.stats.indexes_used.contains(&name) {
                ctx.stats.indexes_used.push(name);
            }
        }
    }
    // Segments the metadata answers are never read (STRATA-SYS-09-006/007).
    let mut answered_rows = 0;
    if ctx.meta.is_some() {
        let mut rest = Vec::with_capacity(to_scan.len());
        for seg in to_scan {
            if ctx.answer_from_metadata(&**seg)? {
                answered_rows += seg.rows();
            } else {
                rest.push(seg);
            }
        }
        to_scan = rest;
    }
    // A built table has no statistics to estimate from.
    if opts.enable_estimates && !plan.table.is_built() {
        let t = Instant::now();
        let chunks: Vec<_> = snapshot
            .memory_chunks(MEMORY_WINDOW_ROWS)
            .filter(|c| !(opts.enable_pruning && c.prune(&plan.pruning).is_some()))
            .collect();
        let srcs: Vec<&dyn ScanSource> = to_scan.iter().map(|s| &***s).collect();
        let mem: Vec<&dyn ScanSource> = chunks.iter().map(|c| c as &dyn ScanSource).collect();
        let est = crate::estimate::estimate(plan, &srcs, &mem);
        // The matching rows of the segments answered above are counted, not
        // estimated.
        ctx.stats.est_rows_matched =
            Some((est.rows_matched.round() as u64).saturating_add(ctx.stats.rows_matched));
        ctx.stats.est_groups = est.groups.map(|g| g.round() as u64);
        if let Some(g) = est.groups {
            ctx.group_hint = Some(GroupHint {
                groups: g,
                matched: est.rows_matched,
                scanned: est.rows_scanned as f64,
            });
        }
        let (scan, known) = (est.rows_scanned as f64, answered_rows as f64);
        ctx.stats.est_coverage = if known > 0.0 {
            (est.coverage * scan + known) / (scan + known)
        } else {
            est.coverage
        };
        if opts.enable_filter_priors {
            if let Some(f) = ctx.vfilter.as_mut() {
                f.set_priors(&est.conjuncts);
            }
            if let Some(l) = ctx.late.as_mut() {
                l.set_priors(&est.conjuncts);
            }
        }
        ctx.stats.estimate_time = t.elapsed();
    }
    if plan.explain == ExplainMode::Plan {
        ctx.stats.not_run = true;
        ctx.stats.elapsed = started.elapsed();
        let late = ctx.late.as_ref();
        let text = explain_text(plan, snapshot, &ctx.stats, late, to_scan.len(), false);
        return Ok(RunResult {
            output: QueryOutput {
                columns: vec!["plan".into()],
                rows: Vec::new(),
                stats: ctx.stats,
                explain: Some(text),
            },
            rows: Vec::new(),
        });
    }
    let mut needed: Vec<ColumnId> = plan.columns.iter().copied().collect();
    if ctx.page.is_some() {
        for id in [ColumnId::Seq, ColumnId::Idx] {
            if !needed.contains(&id) {
                needed.push(id);
            }
        }
    }
    // Parallel scans only where every row must be seen anyway (sorted or
    // aggregate queries); unsorted LIMIT queries keep sequential early stop.
    let pool = crate::pool::scan_pool();
    // Count this query as executing in its class while it scans, so lower
    // classes yield to it at their morsel boundaries (spec VIII.11.1).
    let _executing = pool.enter(query_class(opts));
    let idle = pool.free_slots().saturating_sub(pool.workers());
    let (dop, est_ms) = scan_dop(plan, &to_scan, opts, idle);
    ctx.stats.est_cpu_ms = est_ms;
    let workers = ctx.enable_spill(&to_scan, &needed, dop);
    if let Some(s) = ctx.spill_shared() {
        let _ = spilling.set(s);
    }
    let ordered = opts.enable_ordered_scan
        && !plan.aggregate
        && ctx.page.is_none()
        && ctx.keep.is_some()
        && first_sort_field(plan).is_some();
    // As without spilling, which may take workers away but never changes how
    // partial results are cut.
    let parallel = dop > 1 || opts.partial_cache.is_some();
    if ordered {
        scan_ordered(&mut ctx, snapshot, &to_scan, &needed, tenant, workers, pool)?;
    } else if held::in_waves(plan, parallel) && !to_scan.is_empty() {
        held::scan_waves(&mut ctx, &to_scan, &needed, tenant, workers, pool)?;
    } else if (dop > 1 && (plan.aggregate || ctx.sorted()))
        || (plan.aggregate && opts.partial_cache.is_some() && !to_scan.is_empty())
    {
        scan_parallel(&mut ctx, &to_scan, &needed, tenant, workers, pool, None)?;
    } else {
        if !to_scan.is_empty() {
            ctx.stats.scan_workers = 1;
        }
        // Sequential: every group lands in this table (ADR-0055). With
        // workers, only their partials are sized: a full-size merge
        // destination allocated before the scan would sit beside every
        // parked partial and raise the peak.
        if let Some(h) = ctx.group_hint {
            ctx.presize_groups(h.groups);
        }
        for seg in to_scan {
            if ctx.limit_reached() {
                ctx.stats.early_stop = true;
                break;
            }
            ctx.check_budget()?;
            if ctx.bound_excludes(&**seg) {
                ctx.stats.sources_skipped_by_bound += 1;
                continue;
            }
            if ctx.scan(&**seg, &needed, tenant, opts.enable_map_projection)? {
                ctx.stats.segments_scanned += 1;
            }
        }
    }
    for chunk in snapshot
        .memory_chunks(MEMORY_WINDOW_ROWS)
        .filter(|_| !ordered)
    {
        if ctx.limit_reached() {
            ctx.stats.early_stop = true;
            break;
        }
        ctx.check_budget()?;
        if !chunk.owned_by(tenant) {
            return Err(Error::internal("snapshot contains another tenant's row"));
        }
        if opts.enable_pruning && chunk.prune(&plan.pruning).is_some() {
            ctx.stats.memory_chunks_pruned += 1;
            continue;
        }
        if ctx.scan(&chunk, &needed, tenant, false)? {
            ctx.stats.memory_rows_scanned += chunk.rows();
        }
    }
    ctx.check_budget()?;
    ctx.stats.filter_reorders += ctx.filter_reorders();

    let spilled = ctx.finish_spilled()?;
    if plan.aggregate && !spilled {
        if ctx.groups.is_empty() && plan.group_by.is_empty() {
            let states = plan.aggregates.iter().map(|(f, _)| AggState::new(*f));
            let h = ctx.groups.hash(&[]);
            ctx.groups.insert(h, &[], states);
        }
        let t = ctx.groups.stats();
        ctx.stats.group_table = Some(HashTableStats {
            variant: if ctx.stats.dense_group_batches > 0 {
                "dense codes over serialized-key SwissTable"
            } else {
                "serialized-key SwissTable"
            },
            groups: t.groups,
            capacity: t.capacity,
            resizes: t.resizes,
            bytes: t.bytes,
            dense_batches: ctx.stats.dense_group_batches,
        });
        let groups = std::mem::replace(&mut ctx.groups, crate::groups::GroupTable::new(0));
        note_estimates(&mut ctx.stats, plan, &groups);
        let sort_keys = |out: &[Datum]| -> Vec<Datum> {
            plan.order
                .iter()
                .map(|(s, _)| match s {
                    SortSource::Output(j) => out[*j].clone(),
                    // The planner rejects hidden sort keys in aggregate queries.
                    SortSource::Hidden(_) => None,
                })
                .collect()
        };
        let output = |g: usize, keys: &[Datum]| -> Vec<Datum> {
            let states = groups.group(g).1;
            plan.outputs
                .iter()
                .map(|o| match o {
                    OutputSource::Group(i) => keys[*i].clone(),
                    OutputSource::Agg(i) => states[*i].finish(),
                    OutputSource::Row(_) => None,
                })
                .collect()
        };
        // HAVING: only these groups take part in the sort and the LIMIT.
        let kept = match &plan.having {
            Some(h) => {
                let lists = held::having_bytes(plan, &groups);
                ctx.mem = ctx.mem.saturating_add(lists);
                let check = || ctx.check_budget();
                let kept = having::kept(h, &groups, plan.group_by.len(), check)?;
                ctx.mem -= lists;
                Some(kept)
            }
            None => None,
        };
        let n_groups = kept.as_ref().map_or(groups.len(), Vec::len);
        let nth = |n: usize| kept.as_ref().map_or(n, |k| k[n]);
        // Top-k by aggregate values only (e.g. `ORDER BY count(*) DESC LIMIT
        // 10`): rank groups on their states, then decode keys and build rows
        // only for the k selected — not for every group.
        let by_aggs_only = plan.order.iter().all(|(s, _)| match s {
            SortSource::Output(j) => !matches!(plan.outputs[*j], OutputSource::Group(_)),
            SortSource::Hidden(_) => true,
        });
        let counts = match plan.order.as_slice() {
            [(SortSource::Output(j), desc)] if ctx.keep.is_some() => match plan.outputs.get(*j) {
                Some(OutputSource::Agg(i)) => {
                    group_counts(&groups, (0..n_groups).map(nth), *i).map(|c| (c, *desc))
                }
                _ => None,
            },
            _ => None,
        };
        let selected: Vec<usize> = match (ctx.keep, counts) {
            (Some(k), Some((counts, desc))) if k < n_groups => {
                let first = crate::sort::first_k(&counts, desc, k);
                first.into_iter().map(nth).collect()
            }
            (Some(k), _) if ctx.sorted() && by_aggs_only && k < n_groups => {
                held::reserve_lists(&mut ctx, &groups, (0..n_groups).map(nth), false)?;
                // The groups' sort keys side by side: no row is built to
                // rank one.
                let width = plan.order.len();
                let mut keys: Vec<Datum> = Vec::with_capacity(n_groups * width);
                for g in (0..n_groups).map(nth) {
                    let states = groups.group(g).1;
                    keys.extend(plan.order.iter().map(|(s, _)| match s {
                        SortSource::Output(j) => match &plan.outputs[*j] {
                            OutputSource::Agg(i) => states[*i].finish(),
                            _ => None,
                        },
                        SortSource::Hidden(_) => None,
                    }));
                }
                let of = |g: u32| (&keys[g as usize * width..][..width], (0, 0));
                top_k((0..n_groups as u32).collect(), k, |a, b| {
                    cmp_position(&plan.order, of(*a), of(*b))
                })
                .map(|n| nth(n as usize))
                .collect()
            }
            _ => (0..n_groups).map(nth).collect(),
        };
        held::reserve_lists(&mut ctx, &groups, selected.iter().copied(), true)?;
        for g in selected {
            let keys = crate::groups::decode_keys(groups.group(g).0, plan.group_by.len())?;
            let out = output(g, &keys);
            let keys = sort_keys(&out);
            ctx.rows.push(Row {
                out,
                keys,
                id: (0, 0),
            });
        }
    }
    if ctx.sorted() && !spilled {
        ctx.sort_keep();
    }
    if let Some(k) = ctx.keep {
        ctx.rows
            .truncate(k.saturating_sub(ctx.stats.rows_streamed as usize));
    }
    ctx.stats.peak_memory_bytes = ctx.stats.peak_memory_bytes.max(ctx.mem);
    ctx.stats.memory_reserved_peak = ctx.budget.tracker.peak();
    ctx.stats.elapsed = started.elapsed();
    if plan.explain == ExplainMode::Analyze {
        let (s, late) = (&ctx.stats, ctx.late.as_ref());
        let text = explain_text(plan, snapshot, s, late, s.segments_scanned, true);
        return Ok(RunResult {
            output: QueryOutput {
                columns: vec!["plan".into()],
                rows: Vec::new(),
                stats: ctx.stats,
                explain: Some(text),
            },
            rows: Vec::new(),
        });
    }
    Ok(RunResult {
        output: QueryOutput {
            columns: plan.output_names.clone(),
            rows: Vec::new(),
            stats: ctx.stats,
            explain: None,
        },
        rows: ctx.rows,
    })
}

/// `max(est/act, act/est)` with both floored at 1 (STRATA-SYS-12-004).
pub fn q_error(estimated: u64, actual: u64) -> f64 {
    let (e, a) = (estimated.max(1) as f64, actual.max(1) as f64);
    (e / a).max(a / e)
}

fn explain_text(
    plan: &Plan,
    snap: &Snapshot,
    s: &QueryStats,
    late: Option<&late::Stages>,
    to_scan: usize,
    analyzed: bool,
) -> String {
    let mut t = String::new();
    let fmt_t = |v: Option<i64>| {
        v.map_or(
            "unbounded".to_owned(),
            stratadb_common::time::format_rfc3339,
        )
    };
    if let Some(l) = plan.limit {
        let _ = writeln!(t, "Limit: {l}");
    }
    if !plan.order.is_empty() {
        let keys: Vec<String> = plan
            .order
            .iter()
            .map(|(src, desc)| {
                let k = match src {
                    SortSource::Output(i) => plan.output_names[*i].clone(),
                    SortSource::Hidden(e) => e.to_string(),
                };
                format!("{k} {}", if *desc { "DESC" } else { "ASC" })
            })
            .collect();
        let _ = writeln!(
            t,
            "Sort: {}{}",
            keys.join(", "),
            if plan.limit.is_some() { " (top-k)" } else { "" }
        );
    }
    if let Some(h) = &plan.having {
        let _ = writeln!(t, "Having: {h}");
    }
    if plan.aggregate {
        let g: Vec<String> = plan.group_by.iter().map(ToString::to_string).collect();
        let a: Vec<String> = plan
            .aggregates
            .iter()
            .map(|(f, e)| {
                Expr::Agg {
                    func: *f,
                    arg: e.clone().map(Box::new),
                }
                .to_string()
            })
            .collect();
        let _ = writeln!(
            t,
            "Aggregate: group by [{}] compute [{}]",
            g.join(", "),
            a.join(", ")
        );
    }
    let _ = writeln!(t, "Project: {}", plan.output_names.join(", "));
    if let Some(f) = &plan.filter {
        let _ = writeln!(t, "Filter: {f}");
    }
    let cols: Vec<&str> = if plan.table.is_built() {
        plan.attr_keys.iter().map(String::as_str).collect()
    } else {
        plan.columns.iter().map(|c| c.name()).collect()
    };
    let table = plan.table.name();
    let _ = writeln!(t, "Scan: {table} (tenant scoped by authentication)");
    let _ = writeln!(t, "  columns read: [{}]", cols.join(", "));
    if let Some(l) = late {
        let _ = writeln!(t, "  read in stages: {}", l.describe(plan.table.is_built()));
    }
    let p = &plan.pruning;
    let _ = writeln!(
        t,
        "  time range: [{}, {}]",
        fmt_t(p.time_lo),
        fmt_t(p.time_hi)
    );
    if !p.required_attrs.is_empty() || !p.required_resource.is_empty() {
        let _ = writeln!(
            t,
            "  required keys: attributes {:?}, resource {:?}",
            p.required_attrs, p.required_resource
        );
    }
    if let Some(sv) = &p.severities {
        let names: Vec<&str> = sv
            .iter()
            .map(|c| Severity::from_u8(*c).map_or("<none>", Severity::as_str))
            .collect();
        let _ = writeln!(t, "  severity in: {names:?}");
    }
    let _ = writeln!(
        t,
        "  segments: {} total, pruned {} by time, {} by keys, {} by severity, {} by bloom, {} by ngram, {} by column stats, {} to scan",
        s.segments_total,
        s.segments_pruned_time,
        s.segments_pruned_keys,
        s.segments_pruned_severity,
        s.segments_pruned_bloom,
        s.segments_pruned_ngram,
        s.segments_pruned_stats,
        to_scan
    );
    let _ = writeln!(
        t,
        "  memtable rows: {}, chunk windows pruned: {}",
        snap.memory_row_count(),
        s.memory_chunks_pruned
    );
    if s.sources_from_metadata > 0 {
        let _ = writeln!(
            t,
            "  answered from metadata (no columns read): {} source(s)",
            s.sources_from_metadata
        );
    }
    if p.has_index_candidates() {
        let _ = writeln!(
            t,
            "  index candidates: [{}]",
            p.index_candidates().join(", ")
        );
    }
    let _ = writeln!(
        t,
        "  indexes used: {}",
        if s.indexes_used.is_empty() {
            "none".to_owned()
        } else {
            s.indexes_used.join(", ")
        }
    );
    if plan
        .aggregates
        .iter()
        .any(|(f, _)| *f == AggFunc::ApproxCountDistinct)
    {
        let _ = write!(
            t,
            "Approximate: approx_count_distinct exact up to {} distinct values, then \
             HyperLogLog (precision {}, standard error {:.2}%, {} bytes per state)",
            crate::distinct::EXACT_MAX,
            crate::distinct::PRECISION,
            crate::distinct::RSE * 100.0,
            1usize << crate::distinct::PRECISION,
        );
        if analyzed {
            let _ = write!(t, "; {} results estimated", s.distinct_estimated);
        }
        t.push('\n');
    }
    if plan
        .aggregates
        .iter()
        .any(|(f, _)| matches!(f, AggFunc::ApproxQuantile(_)))
    {
        let _ = write!(
            t,
            "Approximate: approx_quantile exact up to {} values, then DDSketch \
             (relative error {}%, at most {} bins per sign)",
            crate::quantile::EXACT_MAX,
            crate::quantile::ALPHA * 100.0,
            crate::quantile::MAX_BINS,
        );
        if analyzed {
            let _ = write!(
                t,
                "; {} results estimated, {} with folded bins",
                s.quantile_estimated, s.quantile_folded
            );
        }
        t.push('\n');
    }
    held::explain(plan, s, analyzed, &mut t);
    if let Some(m) = s.est_rows_matched {
        let groups = s
            .est_groups
            .map_or(String::new(), |g| format!(", groups {g}"));
        let _ = writeln!(
            t,
            "Estimate: rows matched {m}{groups} ({:.0}% of rows from their own statistics, {:?})",
            s.est_coverage * 100.0,
            s.estimate_time
        );
        if analyzed {
            let actual_groups = s
                .group_table
                .as_ref()
                .map(|h| h.groups as u64)
                .filter(|_| s.est_groups.is_some());
            let mut line = format!(
                "Estimate vs actual: rows matched {m} vs {} (q-error {:.2})",
                s.rows_matched,
                q_error(m, s.rows_matched)
            );
            if let (Some(e), Some(a)) = (s.est_groups, actual_groups) {
                let _ = write!(line, ", groups {e} vs {a} (q-error {:.2})", q_error(e, a));
            }
            if s.early_stop || s.sources_skipped_by_order > 0 || s.topk_rows_skipped > 0 {
                line.push_str(" [actual cut short by LIMIT]");
            }
            let _ = writeln!(t, "{line}");
        }
    }
    if analyzed {
        let _ = writeln!(
            t,
            "Actual: rows scanned {}, matched {}, segment bytes read {}, peak memory ~{} B, early stop {}, elapsed {:?}",
            s.rows_scanned, s.rows_matched, s.bytes_read, s.peak_memory_bytes, s.early_stop, s.elapsed
        );
        if late.is_some() {
            let _ = writeln!(
                t,
                "Late materialization: {} of {} row(s) read in full",
                s.rows_materialized, s.rows_scanned
            );
        }
        let _ = writeln!(
            t,
            "Parallelism: estimated scan CPU {:.3} ms, {} scan worker(s), {} pool task(s) requested",
            s.est_cpu_ms, s.scan_workers, s.scan_tasks_queued
        );
        if s.sources_skipped_by_order > 0 {
            let _ = writeln!(
                t,
                "Ordered scan: {} source(s) skipped (their time range cannot beat the k-th row)",
                s.sources_skipped_by_order
            );
        }
        if s.sort_runs_merged > 0 || s.topk_rows_skipped > 0 || s.sources_skipped_by_bound > 0 {
            let _ = writeln!(
                t,
                "Sort: {} sorted segment run(s) merged, {} row(s) and {} source(s) skipped by the top-k bound",
                s.sort_runs_merged, s.topk_rows_skipped, s.sources_skipped_by_bound
            );
        }
        if let Some(line) = spill::describe(s) {
            let _ = writeln!(t, "{line}");
        }
        if s.filter_reorders > 0 {
            let _ = writeln!(
                t,
                "Filter: conjunction order adapted {} time(s) from observed cost and selectivity",
                s.filter_reorders
            );
        }
        if let Some(h) = &s.group_table {
            let _ = writeln!(
                t,
                "Hash table: {}, {} group(s), capacity {}, {} resize(s), ~{} B, {} dense batch(es), {} spilled partitions",
                h.variant, h.groups, h.capacity, h.resizes, h.bytes, h.dense_batches, s.spill_partitions
            );
            if s.groups_presized > 0 {
                // ADR-0055: compare with the groups found above.
                let _ = writeln!(
                    t,
                    "Presized: {} group(s) reserved from the estimate",
                    s.groups_presized
                );
            }
        }
    }
    t
}

#[cfg(test)]
mod parallel_budget_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use stratadb_schema::Event;
    use stratadb_storage::{Durability, Engine, EngineOptions};

    /// Workers must stop soon after the query-wide row budget is exceeded,
    /// not scan every segment and fail at the end.
    #[test]
    fn row_budget_stops_parallel_workers_early() {
        let dir = tempfile::tempdir().unwrap();
        let t = TenantId::new("b").unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.wal.durability = Durability::Async;
        let e = Engine::open(o).unwrap();
        for s in 0..40i64 {
            let evs: Vec<Event> = (0..150)
                .map(|j| Event::new(t.clone(), 1_795_170_600_000_000_000 + s * 150 + j, 1))
                .collect();
            e.write_batch(&t, evs).unwrap();
            e.flush().unwrap();
        }
        let snap = e.snapshot(&t);
        let opts = QueryOptions {
            max_rows_scanned: 1000,
            parallelism: 4,
            // Scan every segment (metadata would answer this count).
            enable_metadata_aggregates: false,
            ..QueryOptions::default()
        };
        let plan = Plan::new(
            crate::parser::parse("SELECT count(*) FROM logs", &opts.parse_limits).unwrap(),
        )
        .unwrap();
        let budget = Arc::new(SharedBudget::new(&opts));
        let mut ctx = Ctx::new(
            &plan,
            &opts,
            Instant::now() + opts.timeout,
            None,
            None,
            None,
            Arc::clone(&budget),
        );
        let srcs = snap.sources();
        let segs: Vec<&Arc<dyn ScanSource>> = srcs.iter().collect();
        assert_eq!(segs.len(), 40);
        let needed: Vec<ColumnId> = plan.columns.iter().copied().collect();
        let err = scan_parallel(
            &mut ctx,
            &segs,
            &needed,
            &t,
            4,
            crate::pool::scan_pool(),
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ResourceExhausted);
        let scanned = budget.rows.load(AtomicOrdering::Relaxed);
        // Budget + at most one in-flight segment per worker (plus slack).
        assert!(
            scanned <= 1000 + 4 * 150 + 150,
            "scanned {scanned} of 6000 rows"
        );
    }
}

#[cfg(test)]
mod pool_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use stratadb_schema::Event;
    use stratadb_storage::{Durability, Engine, EngineOptions};

    fn engine(dir: &std::path::Path, segments: i64, rows: i64) -> (Engine, TenantId) {
        let t = TenantId::new("p").unwrap();
        let mut o = EngineOptions::new(dir);
        o.background = false;
        o.wal.durability = Durability::Async;
        let e = Engine::open(o).unwrap();
        for s in 0..segments {
            let evs: Vec<Event> = (0..rows)
                .map(|j| {
                    let mut ev = Event::new(t.clone(), 1_795_170_600_000_000_000 + s * rows + j, 1);
                    ev.service = Some(format!("svc{}", j % 7));
                    ev
                })
                .collect();
            e.write_batch(&t, evs).unwrap();
            e.flush().unwrap();
        }
        (e, t)
    }

    fn plan(sql: &str) -> Plan {
        Plan::new(crate::parser::parse(sql, &Default::default()).unwrap()).unwrap()
    }

    #[test]
    fn cpu_time_includes_pool_workers_and_tables_resolve_through_the_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let (e, t) = engine(dir.path(), 8, 4000);
        let snap = e.snapshot(&t);
        let sql = "SELECT service, count(*) FROM logs GROUP BY service ORDER BY service";
        let seq = execute(
            &snap,
            sql,
            &QueryOptions {
                parallelism: 1,
                ..QueryOptions::default()
            },
        )
        .unwrap();
        let par = execute(
            &snap,
            sql,
            &QueryOptions {
                parallelism: 4,
                target_ms_per_worker: 0.0,
                ..QueryOptions::default()
            },
        )
        .unwrap();
        assert_eq!(seq.rows, par.rows);
        assert_eq!(seq.stats.table, "logs");
        assert!(seq.stats.cpu > Duration::ZERO);
        // Work done by pool helpers is counted: the same scan costs about the
        // same CPU however it is split. Without helper accounting, a 4-way
        // scan would report about a quarter of it.
        assert!(par.stats.scan_workers >= 1);
        assert!(
            par.stats.cpu.as_secs_f64() >= 0.4 * seq.stats.cpu.as_secs_f64(),
            "parallel {:?} vs sequential {:?} (workers {})",
            par.stats.cpu,
            seq.stats.cpu,
            par.stats.scan_workers
        );
        // A bare snapshot only holds `logs`.
        let err = execute(
            &snap,
            "SELECT count(*) FROM system.query_log",
            &QueryOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported, "{err}");
        // A catalog must not hand out another tenant's snapshot.
        struct Wrong<'a>(&'a Snapshot, TenantId);
        impl Catalog for Wrong<'_> {
            fn tenant(&self) -> &TenantId {
                &self.1
            }
            fn snapshot(&self, _: Table) -> Result<std::borrow::Cow<'_, Snapshot>> {
                Ok(std::borrow::Cow::Borrowed(self.0))
            }
        }
        let other = TenantId::new("other").unwrap();
        let err = execute(&Wrong(&snap, other), sql, &QueryOptions::default()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Internal, "{err}");
    }

    #[test]
    fn degree_of_parallelism_follows_estimated_work_and_idle_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let (e, t) = engine(dir.path(), 8, 1000);
        let snap = e.snapshot(&t);
        let srcs = snap.sources();
        let segs: Vec<&Arc<dyn ScanSource>> = srcs.iter().collect();
        let opts = |par: usize, target: f64| QueryOptions {
            parallelism: par,
            target_ms_per_worker: target,
            ..QueryOptions::default()
        };
        let count = plan("SELECT count(*) FROM logs");
        let group = plan("SELECT service, count(*) AS n FROM logs GROUP BY service ORDER BY n");
        let rows = plan("SELECT event_id FROM logs ORDER BY event_time");
        // Shape-dependent cost per row: group-by > filter; row sort > both.
        let est = |p: &Plan| scan_dop(p, &segs, &opts(8, 5.0), 0).1;
        assert!(est(&count) < est(&group) && est(&group) < est(&rows));
        // Busy pool (no idle workers): the base formula. 8,000 rows is far
        // below 5 ms, so one worker.
        assert!(est(&count) < SMALL_QUERY_MS);
        assert_eq!(scan_dop(&count, &segs, &opts(8, 5.0), 0).0, 1);
        // ceil(est / target), capped by parallelism and segment count.
        let e_rows = est(&rows);
        assert_eq!(scan_dop(&rows, &segs, &opts(8, e_rows / 3.0), 0).0, 3);
        assert_eq!(
            scan_dop(&rows, &segs, &opts(2, e_rows / 3.0), 0).0,
            2,
            "parallelism caps"
        );
        assert_eq!(
            scan_dop(&rows, &segs[..2], &opts(8, e_rows / 9.0), 0).0,
            2,
            "segments cap"
        );
        // Idle workers: fan out, but a < 2 ms query never beyond 4
        // (STRATA-SYS-01-006) ...
        assert_eq!(
            scan_dop(&count, &segs, &opts(8, 5.0), 100).0,
            SMALL_QUERY_MAX_WORKERS
        );
        assert_eq!(
            scan_dop(&count, &segs, &opts(8, 5.0), 1).0,
            2,
            "only as many as are idle"
        );
        // ... while a query above 2 ms may use every idle worker up to the
        // caps (24,000 rows of a sorted row query).
        let dir2 = tempfile::tempdir().unwrap();
        let (e2, t2) = engine(dir2.path(), 8, 3000);
        let snap2 = e2.snapshot(&t2);
        let srcs2 = snap2.sources();
        let segs2: Vec<&Arc<dyn ScanSource>> = srcs2.iter().collect();
        let (d, est2) = scan_dop(&rows, &segs2, &opts(8, 5.0), 100);
        assert!(est2 >= SMALL_QUERY_MS, "{est2}");
        assert_eq!(d, 8);
        assert_eq!(
            scan_dop(&rows, &segs2, &opts(8, 5.0), 0).0,
            1,
            "busy: base formula"
        );
        // 0 = no estimate: always min(parallelism, segments).
        assert_eq!(scan_dop(&count, &segs, &opts(6, 0.0), 0).0, 6);
        assert_eq!(scan_dop(&count, &[], &opts(6, 5.0), 100).0, 1);
        // End to end: reported in stats.
        let scan_all = QueryOptions {
            enable_metadata_aggregates: false,
            ..QueryOptions::default()
        };
        let out = execute(&snap, "SELECT count(*) FROM logs", &scan_all).unwrap();
        assert!((1..=SMALL_QUERY_MAX_WORKERS).contains(&out.stats.scan_workers));
        assert!(out.stats.est_cpu_ms > 0.0);
    }

    #[test]
    fn saturated_pool_degrades_to_caller_runs_without_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let (e, t) = engine(dir.path(), 12, 500);
        let snap = e.snapshot(&t);
        let opts = QueryOptions {
            parallelism: 8,
            target_ms_per_worker: 0.0,
            ..QueryOptions::default()
        };
        let p = plan("SELECT service, count(*) FROM logs GROUP BY service");
        // A private pool (the global one is shared with concurrent tests),
        // saturated with blocked tasks: 1 running + 1 queued for 1 worker.
        let pool = crate::pool::ScanPool::start(1);
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let deadline = Instant::now() + Duration::from_secs(10);
        // Saturated for the scan's class (`normal`: 3/4 of 2 × workers).
        while pool.free_slots_for(stratadb_common::workload::WorkClass::Normal) > 0 {
            assert!(Instant::now() < deadline, "pool never saturated");
            let g = Arc::clone(&gate);
            let _ = pool.try_submit(Box::new(move || {
                let (m, cv) = &*g;
                let mut open = m.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
            }));
        }
        let srcs = snap.sources();
        let segs: Vec<&Arc<dyn ScanSource>> = srcs.iter().collect();
        let needed: Vec<ColumnId> = p.columns.iter().copied().collect();
        let budget = Arc::new(SharedBudget::new(&opts));
        let mut ctx = Ctx::new(
            &p,
            &opts,
            Instant::now() + opts.timeout,
            None,
            None,
            None,
            budget,
        );
        // The scan completes on this thread alone: no wait on the pool.
        scan_parallel(&mut ctx, &segs, &needed, &t, 8, &pool, None).unwrap();
        assert_eq!(ctx.stats.scan_workers, 1);
        assert_eq!(ctx.stats.scan_tasks_queued, 0);
        assert_eq!(ctx.stats.segments_scanned, 12);
        assert_eq!(ctx.stats.rows_scanned, 12 * 500);
        assert_eq!(ctx.groups.len(), 7, "every service group");
        let (m, cv) = &*gate;
        *m.lock().unwrap() = true;
        cv.notify_all();
    }

    #[test]
    fn concurrent_queries_share_a_fixed_set_of_threads() {
        let dir = tempfile::tempdir().unwrap();
        let (e, t) = engine(dir.path(), 10, 300);
        let e = Arc::new(e);
        let workers = crate::pool::scan_pool().workers();
        let attempts = |s: crate::pool::PoolStats| s.submitted + s.rejected;
        let before = attempts(crate::pool::scan_pool().stats());
        let opts = QueryOptions {
            parallelism: 8,
            target_ms_per_worker: 0.0,
            ..QueryOptions::default()
        };
        let sql = "SELECT service, count(*) FROM logs GROUP BY service ORDER BY service";
        let want = execute(&e.snapshot(&t), sql, &opts).unwrap().rows;
        std::thread::scope(|s| {
            for _ in 0..8 {
                let (e, t, opts, want) = (&e, &t, &opts, &want);
                s.spawn(move || {
                    for _ in 0..25 {
                        let out = execute(&e.snapshot(t), sql, opts).unwrap();
                        assert_eq!(&out.rows, want);
                    }
                });
            }
        });
        let st = crate::pool::scan_pool().stats();
        assert_eq!(st.workers, workers, "no threads created per query");
        // Tasks were offered to the pool (another test may hold it saturated
        // for a moment, in which case the offers were declined).
        assert!(attempts(st) > before, "pool used");
        assert_eq!(st.panicked, 0);
    }
}

#[cfg(test)]
mod sort_keep_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use proptest::prelude::*;

    /// Sort kernel timing, comparison vs normalized keys. Run with `cargo
    /// test --release -p stratadb-query --lib sort_kernel_ab -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "timing measurement"]
    fn sort_kernel_ab() {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        type Gen<'a> = &'a mut dyn FnMut(&mut dyn FnMut() -> u64) -> Vec<Datum>;
        let mut ts =
            |r: &mut dyn FnMut() -> u64| vec![Some(Value::Timestamp((r() % 3_600_000_000) as i64))];
        let mut st = |r: &mut dyn FnMut() -> u64| {
            vec![Some(Value::String(format!(
                "GET /api/v1/items/{}",
                r() % 100_000
            )))]
        };
        let mut two = |r: &mut dyn FnMut() -> u64| {
            let x = r();
            vec![
                Some(Value::String(format!("svc-{:02}", x % 40))),
                Some(Value::Timestamp((x >> 8) as i64 % 3_600_000)),
            ]
        };
        let mut int = |r: &mut dyn FnMut() -> u64| vec![Some(Value::Int((r() % 10_000) as i64))];
        let cases: [(&str, Gen<'_>, Vec<bool>); 4] = [
            ("timestamp", &mut ts, vec![false]),
            ("string", &mut st, vec![true]),
            ("str+time", &mut two, vec![false, true]),
            ("int", &mut int, vec![false]),
        ];
        for (name, gen, desc) in cases {
            for n in [2_000usize, 12_000, 100_000] {
                let rows: Vec<Row> = (0..n)
                    .map(|i| Row {
                        out: vec![Some(Value::UInt(i as u64))],
                        keys: gen(&mut next),
                        id: (0, 0),
                    })
                    .collect();
                let order: Vec<(SortSource, bool)> = desc
                    .iter()
                    .enumerate()
                    .map(|(j, d)| (SortSource::Output(j), *d))
                    .collect();
                for keep in [None, Some(100), Some(n / 8), Some(n / 2)] {
                    let mut t = [Vec::new(), Vec::new()];
                    for round in 0..11 {
                        for k in 0..2 {
                            let normalized = (round + k) % 2 == 0;
                            let mut v = rows.clone();
                            let started = std::time::Instant::now();
                            sort_keep(&mut v, &order, keep, normalized);
                            t[usize::from(normalized)]
                                .push(started.elapsed().as_secs_f64() * 1e6 / n as f64);
                            std::hint::black_box(v.len());
                        }
                    }
                    for v in &mut t {
                        v.sort_by(f64::total_cmp);
                    }
                    println!(
                        "{name:9} n={n:6} keep={keep:?}: cmp {:6.1} ns/row, normalized {:6.1} ns/row ({:.2}x)",
                        t[0][5] * 1e3,
                        t[1][5] * 1e3,
                        t[0][5] / t[1][5]
                    );
                }
            }
        }
    }

    proptest! {
        /// Top-k selection equals a stable full sort followed by truncation,
        /// including the order of ties (small key domains force many ties)
        /// and mixed ASC/DESC keys with missing values.
        #[test]
        fn top_k_equals_stable_sort_then_truncate(
            rows in proptest::collection::vec(
                (proptest::collection::vec(proptest::option::of(0i64..4), 2), 0u64..3),
                0..80),
            desc in proptest::collection::vec(any::<bool>(), 2),
            keep in proptest::option::of(0usize..90),
        ) {
            let order: Vec<(SortSource, bool)> =
                desc.iter().enumerate().map(|(j, d)| (SortSource::Output(j), *d)).collect();
            let make = || -> Vec<Row> {
                rows.iter()
                    .enumerate()
                    .map(|(n, (k, id))| Row {
                        out: vec![Some(Value::UInt(n as u64))],
                        keys: k.iter().map(|x| x.map(Value::Int)).collect(),
                        id: (*id, 0),
                    })
                    .collect()
            };
            let mut want = make();
            want.sort_by(|a, b| cmp_position(&order, (&a.keys, a.id), (&b.keys, b.id)));
            if let Some(k) = keep {
                want.truncate(k);
            }
            let mut got = make();
            sort_keep(&mut got, &order, keep, false);
            let ids = |v: &[Row]| v.iter().map(|r| r.out.clone()).collect::<Vec<_>>();
            prop_assert_eq!(ids(&got), ids(&want));
            let mut norm = make();
            sort_keep(&mut norm, &order, keep, true);
            prop_assert_eq!(ids(&norm), ids(&want));
        }
    }
}

#[cfg(test)]
mod min_max_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// Borrowed string-column values follow `compare_ref`: they compare
    /// only with strings, and a replacement stores an owned copy.
    #[test]
    fn borrowed_strings_compare_like_values() {
        let mut cur = Some(Value::String("m".into()));
        min_max(&mut cur, ArgRef::Str("a"), true).unwrap();
        assert_eq!(cur, Some(Value::String("a".into())));
        min_max(&mut cur, ArgRef::Str("z"), true).unwrap();
        assert_eq!(cur, Some(Value::String("a".into())));
        min_max(&mut cur, ArgRef::Str("z"), false).unwrap();
        assert_eq!(cur, Some(Value::String("z".into())));
        // Empty strings are values.
        min_max(&mut cur, ArgRef::Str(""), true).unwrap();
        assert_eq!(cur, Some(Value::String(String::new())));
        // Against a non-string: incomparable, as `compare_ref` says.
        let mut n = Some(Value::Int(1));
        let err = min_max(&mut n, ArgRef::Str("a"), true).unwrap_err();
        let reference = min_max(
            &mut n.clone(),
            ArgRef::Owned(Value::String("a".into())),
            true,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), reference.to_string());
        assert!(
            err.to_string()
                .contains("min over incomparable values (int"),
            "{err}"
        );
        assert_eq!(n, Some(Value::Int(1)));
        // The first value is taken as is.
        let mut none = None;
        min_max(&mut none, ArgRef::Str("q"), false).unwrap();
        assert_eq!(none, Some(Value::String("q".into())));
    }
}

#[cfg(test)]
mod eval_ref_tests {
    //! The borrowed evaluator (ADR-0053) against the owned evaluator it
    //! replaced, kept here verbatim as the reference: every expression over
    //! every column kind gives the same value and truth.
    #![allow(clippy::unwrap_used)]
    use super::*;
    use proptest::prelude::*;
    use std::sync::Arc;

    // ---- reference: the evaluator before ADR-0053 ----
    fn ref_datum(b: &Batch<'_>, c: &ColumnRef, i: usize) -> Result<Datum> {
        let ints = |id| -> Result<i64> {
            match b.col(id)? {
                ColumnData::Ints(v) => Ok(v[i]),
                _ => Err(Error::internal("expected int column")),
            }
        };
        let strs = |id| -> Result<Datum> {
            match b.col(id)? {
                ColumnData::Strs(v) => Ok(v.get(i).map(|s| Value::String(s.to_owned()))),
                _ => Err(Error::internal("expected string column")),
            }
        };
        let maps = |id| -> Result<&BTreeMap<String, Value>> {
            match b.col(id)? {
                ColumnData::Maps(v) => Ok(&v[i]),
                _ => Err(Error::internal("expected map column")),
            }
        };
        let sev = || -> Result<u8> {
            match b.col(ColumnId::Severity)? {
                ColumnData::U8s(v) => Ok(v[i]),
                _ => Err(Error::internal("expected u8 column")),
            }
        };
        Ok(match c {
            ColumnRef::EventTime => Some(Value::Timestamp(ints(ColumnId::EventTime)?)),
            ColumnRef::IngestTime => Some(Value::Timestamp(ints(ColumnId::IngestTime)?)),
            ColumnRef::SchemaVersion => Some(Value::Int(ints(ColumnId::SchemaVersion)?)),
            ColumnRef::Service => strs(ColumnId::Service)?,
            ColumnRef::SeverityText => strs(ColumnId::SeverityText)?,
            ColumnRef::TraceId => strs(ColumnId::TraceId)?,
            ColumnRef::SpanId => strs(ColumnId::SpanId)?,
            ColumnRef::EventId => strs(ColumnId::EventId)?,
            ColumnRef::Severity => {
                let s = Severity::from_u8(sev()?).unwrap_or_default();
                Some(Value::String(s.as_str().to_owned()))
            }
            ColumnRef::SeverityNumber => Some(Value::Int(i64::from(sev()?))),
            ColumnRef::Body => match b.col(ColumnId::Body)? {
                ColumnData::Values(v) => v[i].clone(),
                _ => return Err(Error::internal("expected value column")),
            },
            ColumnRef::TenantId => Some(Value::String(b.tenant.as_str().to_owned())),
            ColumnRef::Attributes => Some(Value::Map(maps(ColumnId::Attributes)?.clone())),
            ColumnRef::ResourceAttributes => {
                Some(Value::Map(maps(ColumnId::ResourceAttributes)?.clone()))
            }
            ColumnRef::Attr(k) | ColumnRef::Resource(k) | ColumnRef::Field(k, _) => {
                let (scope, id) = if !matches!(c, ColumnRef::Resource(_)) {
                    (Scope::Attributes, ColumnId::Attributes)
                } else {
                    (Scope::Resource, ColumnId::ResourceAttributes)
                };
                match (b.shredded.get(scope, k), b.raw.get(scope, k)) {
                    (Some(col), _) => col[i].clone(),
                    (None, Some(r)) => r.value(i)?,
                    (None, None) => maps(id)?.get(k).cloned(),
                }
            }
        })
    }

    fn ref_expr(e: &Expr, b: &Batch<'_>, i: usize) -> Result<Datum> {
        Ok(match e {
            Expr::Column(c) => ref_datum(b, c, i)?,
            Expr::Literal(v) => Some(v.clone()),
            Expr::TimeBucket { width_ns, expr } => match ref_expr(expr, b, i)? {
                Some(Value::Timestamp(t)) => {
                    Some(Value::Timestamp(t.div_euclid(*width_ns) * width_ns))
                }
                Some(_) => Some(Value::Null),
                None => None,
            },
            Expr::Agg { .. } => return Err(Error::internal("aggregate evaluated per row")),
            _ => truth_datum(ref_truth(e, b, i)?),
        })
    }

    fn ref_truth(e: &Expr, b: &Batch<'_>, i: usize) -> Result<Truth> {
        Ok(match e {
            Expr::Cmp(l, op, r) => {
                let ord = eval::compare(&ref_expr(l, b, i)?, &ref_expr(r, b, i)?);
                ord.map(|o| match op {
                    CmpOp::Eq => o.is_eq(),
                    CmpOp::Ne => o.is_ne(),
                    CmpOp::Lt => o.is_lt(),
                    CmpOp::Le => o.is_le(),
                    CmpOp::Gt => o.is_gt(),
                    CmpOp::Ge => o.is_ge(),
                })
            }
            // Without short cuts: the result must not depend on them.
            Expr::And(v) => {
                let mut t = Some(true);
                for x in v {
                    t = eval::and(t, ref_truth(x, b, i)?);
                }
                t
            }
            Expr::Or(v) => {
                let mut t = Some(false);
                for x in v {
                    t = eval::or(t, ref_truth(x, b, i)?);
                }
                t
            }
            Expr::Not(x) => eval::not(ref_truth(x, b, i)?),
            Expr::IsNull { expr, negated } => {
                Some(matches!(ref_expr(expr, b, i)?, Some(Value::Null)) != *negated)
            }
            Expr::IsMissing { expr, negated } => Some(ref_expr(expr, b, i)?.is_none() != *negated),
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let d = ref_expr(expr, b, i)?;
                let mut unknown = false;
                let mut found = false;
                for v in list {
                    match eval::compare(&d, &Some(v.clone())) {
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
            Expr::Like {
                expr,
                pattern,
                negated,
                case_insensitive,
            } => match ref_expr(expr, b, i)? {
                Some(Value::String(s)) => {
                    Some(eval::like(&s, pattern, *case_insensitive) != *negated)
                }
                _ => None,
            },
            other => eval::truth_of(&ref_expr(other, b, i)?),
        })
    }

    // ---- generated batches and expressions ----
    /// Strings that order between and around the generated column values,
    /// the tenant (`t`) and severity names.
    const STRS: [&str; 9] = ["", "a", "ab", "b", "B%", "t", "t2", "INFO", "WARN"];

    fn value(k: u8) -> Option<Value> {
        Some(match k % 12 {
            0 => return None,
            1 => Value::Null,
            2 => Value::Int(i64::from(k % 5)),
            3 => Value::Float(f64::from(k % 5)),
            4 => Value::Float(f64::NAN),
            5 => Value::Bool(k.is_multiple_of(2)),
            6 => Value::Timestamp(i64::from(k) * 1000),
            7 => Value::UInt(u64::from(k % 5)),
            8 => Value::Bytes(vec![k % 3]),
            9 => Value::List(vec![Value::Int(1)]),
            _ => Value::String(STRS[usize::from(k / 12) % STRS.len()].to_owned()),
        })
    }

    fn batch<'t>(t: &'t TenantId, rows: &[(u8, u8, u8, bool)]) -> Batch<'t> {
        let n = rows.len();
        let mut cols = HashMap::new();
        let ints: Vec<i64> = rows.iter().map(|r| i64::from(r.0) * 997).collect();
        cols.insert(
            ColumnId::EventTime,
            ColumnData::Ints(Arc::new(ints.clone())),
        );
        cols.insert(ColumnId::IngestTime, ColumnData::Ints(Arc::new(ints)));
        cols.insert(
            ColumnId::SchemaVersion,
            ColumnData::Ints(Arc::new(rows.iter().map(|r| i64::from(r.1 % 3)).collect())),
        );
        let dict = vec!["".to_owned(), "a".to_owned(), "b".to_owned()];
        cols.insert(
            ColumnId::Service,
            ColumnData::Strs(
                StrColumn::from_dict(dict, rows.iter().map(|r| u32::from(r.0 % 4)).collect())
                    .unwrap(),
            ),
        );
        for id in [
            ColumnId::SeverityText,
            ColumnId::TraceId,
            ColumnId::SpanId,
            ColumnId::EventId,
        ] {
            cols.insert(
                id,
                ColumnData::Strs(
                    StrColumn::from_options(rows.iter().map(|r| {
                        r.3.then(|| ["", "a", "ab", "B%"][usize::from(r.1 % 4)].to_owned())
                    }))
                    .unwrap(),
                ),
            );
        }
        cols.insert(
            ColumnId::Severity,
            ColumnData::U8s(Arc::new(rows.iter().map(|r| r.2.wrapping_mul(5)).collect())),
        );
        cols.insert(
            ColumnId::Body,
            ColumnData::Values(Arc::new(rows.iter().map(|r| value(r.1)).collect())),
        );
        let maps = |f: fn(&(u8, u8, u8, bool)) -> u8| -> ColumnData {
            ColumnData::Maps(Arc::new(
                rows.iter()
                    .map(|r| {
                        value(f(r))
                            .map(|v| ("m".to_owned(), v))
                            .into_iter()
                            .collect()
                    })
                    .collect(),
            ))
        };
        cols.insert(ColumnId::Attributes, maps(|r| r.2));
        cols.insert(
            ColumnId::ResourceAttributes,
            maps(|r| r.0.wrapping_add(r.2)),
        );
        let mut shredded = ByScope::default();
        shredded.insert(
            Scope::Attributes,
            "s".to_owned(),
            rows.iter().map(|r| value(r.0)).collect(),
        );
        Batch {
            len: n,
            tenant: t,
            cols: cols.into_iter().collect(),
            shredded,
            raw: ByScope::default(),
            text: Default::default(),
        }
    }

    fn leaf() -> impl Strategy<Value = Expr> {
        prop_oneof![
            prop::sample::select(vec![
                ColumnRef::EventTime,
                ColumnRef::IngestTime,
                ColumnRef::SchemaVersion,
                ColumnRef::Service,
                ColumnRef::Severity,
                ColumnRef::SeverityNumber,
                ColumnRef::SeverityText,
                ColumnRef::Body,
                ColumnRef::TraceId,
                ColumnRef::TenantId,
                ColumnRef::Attributes,
                ColumnRef::Attr("s".into()),
                ColumnRef::Attr("m".into()),
                ColumnRef::Attr("none".into()),
                ColumnRef::Resource("m".into()),
            ])
            .prop_map(Expr::Column),
            any::<u8>().prop_map(|k| Expr::Literal(value(k).unwrap_or(Value::Null))),
        ]
    }

    fn expr() -> impl Strategy<Value = Expr> {
        leaf().prop_recursive(3, 24, 3, |inner| {
            let op = prop::sample::select(vec![
                CmpOp::Eq,
                CmpOp::Ne,
                CmpOp::Lt,
                CmpOp::Le,
                CmpOp::Gt,
                CmpOp::Ge,
            ]);
            prop_oneof![
                (inner.clone(), op, inner.clone()).prop_map(|(l, o, r)| Expr::Cmp(
                    Box::new(l),
                    o,
                    Box::new(r)
                )),
                (inner.clone(), inner.clone()).prop_map(|(l, r)| Expr::and(l, r)),
                (inner.clone(), inner.clone()).prop_map(|(l, r)| Expr::or(l, r)),
                inner.clone().prop_map(|x| Expr::Not(Box::new(x))),
                (inner.clone(), any::<bool>()).prop_map(|(x, n)| Expr::IsNull {
                    expr: Box::new(x),
                    negated: n
                }),
                (inner.clone(), any::<bool>()).prop_map(|(x, n)| Expr::IsMissing {
                    expr: Box::new(x),
                    negated: n
                }),
                (
                    inner.clone(),
                    prop::collection::vec(any::<u8>(), 0..4),
                    any::<bool>()
                )
                    .prop_map(|(x, l, n)| Expr::InList {
                        expr: Box::new(x),
                        list: l
                            .into_iter()
                            .map(|k| value(k).unwrap_or(Value::Null))
                            .collect(),
                        negated: n,
                    }),
                (
                    inner.clone(),
                    prop::sample::select(vec!["a%", "%b", "_", "", "%", "A%", "b\\%"]),
                    any::<bool>(),
                    any::<bool>()
                )
                    .prop_map(|(x, p, n, ci)| Expr::Like {
                        expr: Box::new(x),
                        pattern: p.to_owned(),
                        negated: n,
                        case_insensitive: ci,
                    }),
                (inner, 1i64..5000).prop_map(|(x, w)| Expr::TimeBucket {
                    width_ns: w,
                    expr: Box::new(x),
                }),
            ]
        })
    }

    /// Per-row evaluation cost, borrowed (current) against owned (the
    /// reference above), alternating in one process. Run with `cargo test
    /// --release -p stratadb-query --lib eval_ref_ab -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "benchmark; run in release"]
    fn eval_ref_ab() {
        const N: usize = 100_000;
        let t = TenantId::new("tenant").unwrap();
        let mut cols = HashMap::new();
        cols.insert(
            ColumnId::Service,
            ColumnData::Strs(
                StrColumn::from_options((0..N).map(|i| Some(format!("svc-{}", i % 8)))).unwrap(),
            ),
        );
        cols.insert(
            ColumnId::Body,
            ColumnData::Values(Arc::new(
                (0..N)
                    .map(|i| Some(Value::String(format!("request {i} done"))))
                    .collect(),
            )),
        );
        let mut shredded = ByScope::default();
        shredded.insert(
            Scope::Attributes,
            "user".to_owned(),
            (0..N)
                .map(|i| Some(Value::String(format!("u{}", i % 5000))))
                .collect(),
        );
        shredded.insert(
            Scope::Attributes,
            "lat".to_owned(),
            (0..N).map(|i| Some(Value::Float(i as f64 / 7.0))).collect(),
        );
        let b = Batch {
            len: N,
            tenant: &t,
            cols: cols.into_iter().collect(),
            shredded,
            raw: ByScope::default(),
            text: Default::default(),
        };
        let attr = |k: &str| Box::new(Expr::Column(ColumnRef::Attr(k.into())));
        let lit = |v: Value| Box::new(Expr::Literal(v));
        let s = |x: &str| Value::String(x.into());
        let cases: Vec<(&str, Expr)> = vec![
            (
                "attr = 'u1'",
                Expr::Cmp(attr("user"), CmpOp::Eq, lit(s("u1"))),
            ),
            (
                "attr > 700.0",
                Expr::Cmp(attr("lat"), CmpOp::Gt, lit(Value::Float(700.0))),
            ),
            (
                "service = 'svc-1'",
                Expr::Cmp(
                    Box::new(Expr::Column(ColumnRef::Service)),
                    CmpOp::Eq,
                    lit(s("svc-1")),
                ),
            ),
            (
                "attr IN (5 strings)",
                Expr::InList {
                    expr: attr("user"),
                    list: ["u1", "u2", "u3", "u4", "u5"].map(s).to_vec(),
                    negated: false,
                },
            ),
            (
                "body LIKE '%9 done'",
                Expr::Like {
                    expr: Box::new(Expr::Column(ColumnRef::Body)),
                    pattern: "%9 done".into(),
                    negated: false,
                    case_insensitive: false,
                },
            ),
            (
                "attr IS NULL",
                Expr::IsNull {
                    expr: attr("user"),
                    negated: false,
                },
            ),
        ];
        for (name, e) in &cases {
            let (mut new, mut old) = (Vec::new(), Vec::new());
            let mut checks = (0usize, 0usize);
            for _ in 0..9 {
                let t0 = std::time::Instant::now();
                checks.0 = (0..N)
                    .filter(|&i| eval_truth(e, &b, i).unwrap() == Some(true))
                    .count();
                new.push(t0.elapsed().as_nanos() as f64 / N as f64);
                let t0 = std::time::Instant::now();
                checks.1 = (0..N)
                    .filter(|&i| ref_truth(e, &b, i).unwrap() == Some(true))
                    .count();
                old.push(t0.elapsed().as_nanos() as f64 / N as f64);
            }
            assert_eq!(checks.0, checks.1, "{name}");
            new.sort_by(f64::total_cmp);
            old.sort_by(f64::total_cmp);
            println!(
                "{name:22} borrowed {:6.1} ns/row [{:.1}-{:.1}]  owned {:6.1} ns/row [{:.1}-{:.1}]  {:.2}x",
                new[4], new[0], new[8], old[4], old[0], old[8], old[4] / new[4]
            );
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn borrowed_evaluation_equals_the_owned_reference(
            e in expr(),
            rows in prop::collection::vec((any::<u8>(), any::<u8>(), any::<u8>(), any::<bool>()), 1..24),
        ) {
            let t = TenantId::new("t").unwrap();
            let b = batch(&t, &rows);
            // Every sub-expression, so leaves are compared as values too.
            let mut subs: Vec<Expr> = Vec::new();
            e.walk(&mut |x| subs.push(x.clone()));
            for x in &subs {
                for i in 0..b.len {
                    // `{:?}` so NaN equals NaN.
                    let got = format!("{:?}", eval_expr(x, &b, i).map_err(|e| e.to_string()));
                    let want = format!("{:?}", ref_expr(x, &b, i).map_err(|e| e.to_string()));
                    prop_assert_eq!(got, want, "value of {:?} at row {}", x, i);
                    let got = eval_truth(x, &b, i).map_err(|e| e.to_string());
                    let want = ref_truth(x, &b, i).map_err(|e| e.to_string());
                    prop_assert_eq!(got, want, "truth of {:?} at row {}", x, i);
                    // The top-k bound test (ADR-0054): the borrowed value
                    // against every row's owned value, in ORDER BY's order.
                    if let Ok(mine) = eval_ref(x, &b, i) {
                        let mine_owned = ref_expr(x, &b, i).unwrap();
                        for j in 0..b.len {
                            let other = ref_expr(x, &b, j).unwrap();
                            prop_assert_eq!(
                                crate::args::sort_cmp(&mine, &other),
                                eval::sort_cmp(&mine_owned, &other),
                                "order of {:?} at rows {} and {}", x, i, j
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures
mod bucket_tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Coded buckets encode what evaluating `time_bucket` per row does.
        #[test]
        fn coded_time_buckets_equal_evaluation(
            times in prop::collection::vec(prop_oneof![-50i64..50, any::<i32>().prop_map(i64::from)], 1..=MIN_BUCKET_CODES),
            width in prop_oneof![1i64..9, 1i64..5_000_000_000],
            mask in prop::option::of(prop::collection::vec(any::<bool>(), MIN_BUCKET_CODES)),
        ) {
            let t = TenantId::new("t").unwrap();
            let mut b = Batch::empty(times.len(), &t);
            b.cols.extend([(ColumnId::EventTime, ColumnData::Ints(Arc::new(times)))]);
            let e = Expr::TimeBucket {
                width_ns: width,
                expr: Box::new(Expr::Column(ColumnRef::EventTime)),
            };
            let kept: Option<Vec<u32>> =
                mask.map(|m| (0..b.len as u32).filter(|i| m[*i as usize]).collect());
            let src = b.key_source(&e, kept.as_deref()).unwrap();
            prop_assert!(matches!(src, KeySrc::Bucket(_)));
            let all: Vec<u32> = (0..b.len as u32).collect();
            for i in kept.as_ref().unwrap_or(&all) {
                let i = *i as usize;
                let mut enc = Encoder::new();
                src.encode(&b, i, &mut enc).unwrap();
                let want = eval::group_key_bytes(&eval_expr(&e, &b, i).unwrap());
                prop_assert_eq!(enc.into_inner(), want.clone());
                prop_assert_eq!(src.encoded(i), Some(want.as_slice()));
            }
        }
    }

    #[test]
    fn too_many_buckets_are_not_coded() {
        let times: Vec<i64> = (0..=MAX_BUCKET_CODES as i64)
            .flat_map(|t| [t; ROWS_PER_BUCKET])
            .collect();
        assert!(TimeBuckets::of(&times, 1, None).is_none());
        let coded = TimeBuckets::of(&times[ROWS_PER_BUCKET..], 1, None).unwrap();
        assert_eq!(coded.encoded.len(), MAX_BUCKET_CODES);
        // Hardly a bucket shared: given up after the first few.
        let distinct: Vec<i64> = (0..=MIN_BUCKET_CODES as i64).collect();
        assert!(TimeBuckets::of(&distinct, 1, None).is_none());
        assert!(TimeBuckets::of(&distinct[1..], 1, None).is_some());
        assert!(TimeBuckets::of(&times, 1, Some(&[3, 9])).is_some());
        // A bucket that starts before the first representable time.
        assert!(TimeBuckets::of(&[0, i64::MIN], 1000, None).is_none());
        assert!(TimeBuckets::of(&[i64::MAX, i64::MIN], 1, None).is_some());
        // Times almost the whole range apart: the difference wraps to 2.
        let ends = TimeBuckets::of(&[i64::MAX, -i64::MAX], 7, None).unwrap();
        assert_ne!(ends.codes[0], ends.codes[1]);
        assert_eq!(
            TimeBuckets::of(&times, 1 << 40, None)
                .unwrap()
                .encoded
                .len(),
            1
        );
    }
}
