//! The single-node storage engine.
//!
//! # Write path (spec §7.1 steps 10–14)
//! 1. Backpressure: refuse/stall while the frozen-memtable backlog is full.
//! 2. Encode the batch as one WAL record (atomic batch commit).
//! 3. Append to the WAL and wait for the durability boundary.
//! 4. Insert into the active memtable (now query-visible).
//! 5. Acknowledge with the commit sequence number.
//!
//! Steps 3–4 run while holding the *write gate* in shared mode. Freezing the
//! memtable takes the gate exclusively, so at freeze time every sequence
//! number the WAL has assigned is already in a memtable. This is what makes
//! `flushed_through_seq = wal.last_seq()` at freeze time safe: no record with
//! a smaller sequence number can arrive later and be lost by WAL reclamation.
//!
//! # Flush protocol (spec §8.6, ticket D-007)
//! freeze → write one segment per tenant (tmp + fsync + rename + dir fsync)
//! → reopen and validate each segment → durably commit a manifest that adds
//! the segments and advances `flushed_through_seq` → atomically swap the
//! frozen memtable for the segments in the visible state → reclaim WAL.
//!
//! Crash at any point: before the manifest commit, segment files are
//! unreferenced orphans (deleted on recovery) and the WAL still holds the
//! rows; after it, recovery skips WAL records `<= flushed_through_seq`.
//!
//! # Failure policy
//! WAL write/sync failures and manifest commit failures put the engine into a
//! *failed* state: writes and flushes are refused until restart, because the
//! durable state is no longer known. Queries remain available.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, RwLock};
use stratadb_common::memory::human;
use stratadb_common::{failpoint, fsutil, time, Error, ErrorKind, IoResultExt, Result, TenantId};
use stratadb_schema::codec::{decode_batch, encode_batch, DecodeLimits};
use stratadb_schema::column::EventColumns;
use stratadb_schema::Event;
use stratadb_segment::{RowRef, SegmentReader};
use stratadb_wal::{Durability, RecordType, RecoveryReport, Wal, WalOptions, WalStats};

mod backup;
mod destination;
mod ingest_memory;
mod keys;
mod maintenance;
mod offline;
mod parts;
mod rekey;
mod retention;
mod startup;

pub use backup::{
    check_backup, check_backup_destination, read_backup_manifest, restore_backup, verify_backup,
    BackupCheck, BackupFile, BackupManifest, BackupReport, RestoreReport,
};
pub use ingest_memory::{IngestBudget, Shortage};
pub use keys::{
    files_by_key, remove_unused_data_keys, rotate_data_keys, rotate_key_encryption_key, FileKey,
    KeyedFile, RemovedKeys, RotatedKeyring,
};
pub use maintenance::{
    CompactionOptions, CompactionReport, IndexCheck, IndexRebuildReport, SegmentIndexes,
    UpgradeReport,
};
pub use offline::{plaintext_files, OfflineSegments, ENCRYPTED_TAIL, PLAINTEXT_TAIL};
pub use parts::PartInfo;
pub use rekey::KeyRewriteReport;
pub use retention::RetentionReport;
pub use startup::OpenSteps;

use crate::idempotency::{self, BatchMeta, DedupIndex, IdempotencyKey, Reservation};
use crate::manifest::RetentionPolicy;
use crate::manifest::{segment_path, tenant_dir, Manifest, SegmentEntry, SegmentState};
use crate::memtable::{FrozenMemtable, MemView, Memtable};

/// Engine configuration. Defaults favour durability (group commit).
#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// Storage read path (spec STRATA-SYS-04-001): segment, manifest and
    /// backup reads go through this engine. `None`: the process-wide
    /// portable backend with a bounded LRU of open files (resolved when the
    /// engine opens, so it can be configured first).
    pub io: Option<Arc<dyn stratadb_common::io::IoEngine>>,
    pub data_dir: PathBuf,
    pub wal: WalOptions,
    /// Freeze the active memtable when it exceeds this many bytes ...
    pub memtable_max_bytes: usize,
    /// ... or this many rows ...
    pub memtable_max_rows: usize,
    /// ... or its oldest row is this old.
    pub memtable_max_age: Duration,
    /// Writers stall (then fail with `ResourceExhausted`) while this many
    /// frozen memtables await flush.
    pub max_frozen_memtables: usize,
    pub write_stall_timeout: Duration,
    /// Run the background maintenance thread (flush, compaction, retention)
    /// and, in `Async` durability, the WAL sync thread.
    pub background: bool,
    /// In `Async` durability, fsync the WAL at least this often (on its own
    /// thread, so a long flush or rewrite does not stretch the interval).
    pub async_sync_interval: Duration,
    /// Fully verify every segment (all chunk checksums) at open, not only footers.
    pub verify_segments_on_open: bool,
    /// Flush memtables during `close()`.
    pub flush_on_close: bool,
    /// How long idempotency keys are remembered (spec §7.3).
    pub idempotency_window: Duration,
    /// Maximum remembered keys of all tenants; beyond this the tenants with
    /// the most lose their oldest early ([`crate::idempotency::DedupIndex`]).
    pub idempotency_max_keys: usize,
    pub compaction: CompactionOptions,
    /// Write-rate limit of background rewrites (compaction, retention,
    /// upgrades, index rebuilds) in bytes per second (spec
    /// STRATA-SYS-04-022, ADR-0059). `None`: automatic, 50% of the measured
    /// device write bandwidth; `Some(0)`: unlimited. Flushes are never
    /// throttled.
    pub merge_max_write_bytes_per_sec: Option<u64>,
    /// Segment bytes compaction and retention may read per second on average
    /// (0: unlimited; ADR-0071). Suspended while merges are behind.
    pub merge_max_read_bytes_per_sec: u64,
    /// CPU time compaction and retention may use on average, in percent of
    /// one CPU (0: unlimited; ADR-0071). Suspended while merges are behind.
    pub merge_max_cpu_percent: u32,
    /// How long an obsolete segment (replaced by compaction, retention or
    /// an upgrade) is kept after no snapshot references it, before its file
    /// is deleted (spec STRATA-SYS-17-004 `old_parts_lifetime`, default
    /// 8 min): protects against filesystem caching anomalies and leaves a
    /// window to roll back. Recovery at open deletes the manifest's obsolete
    /// list at once.
    pub old_segments_lifetime: Duration,
    /// Decoded column cache size in bytes (0 = off, the spec default for
    /// this cache; ADR-0042). Charged to `cache_memory`.
    pub column_cache_bytes: usize,
    /// How often the background thread applies retention policies.
    pub retention_interval: Duration,
    /// Retention for tenants without an explicit policy (`None` = keep forever).
    pub default_retention: Option<Duration>,
    /// Writes are refused while free space on the data volume is below
    /// `max(disk_reserve_bytes, disk_reserve_ratio × volume size)` (spec §28.4).
    pub disk_reserve_bytes: u64,
    pub disk_reserve_ratio: f64,
    /// Build per-segment Bloom filters (trace_id, span_id, event_id, plus
    /// the string attributes listed here). Spec §12.5.
    pub bloom_enabled: bool,
    pub bloom_attribute_keys: Vec<String>,
    pub bloom_resource_keys: Vec<String>,
    /// Build per-segment trigram filters for `body` (and the string
    /// attributes listed here) to prune `LIKE`/`ILIKE` scans. Spec §12.4.
    pub ngram_enabled: bool,
    pub ngram_attribute_keys: Vec<String>,
    /// Build per-segment column statistics (min/max per type, presence) for
    /// pruning on every column and skipping segments against a top-k bound
    /// (spec STRATA-ARCH-08-007, STRATA-SYS-14-003; ADR-0048).
    pub column_stats: bool,
    /// Build per-segment value distributions (NDV sketches, most common
    /// values, equi-depth histograms) for cardinality estimates (spec
    /// STRATA-SYS-12-003; ADR-0049). Estimates only: never used to prune.
    pub column_sketches: bool,
    /// LZ4-compress segment chunks (segment format v2, RFC-0001).
    pub segment_compression: bool,
    /// Store hot attribute keys as separate columns (segment v3, RFC-0002).
    pub segment_shredding: bool,
    /// Encryption at rest (ADR-0024): source of the key-encryption key. When
    /// set, new segments, the manifest and WAL segments are encrypted; an
    /// encrypted data directory cannot be opened without it.
    pub encryption: Option<Arc<dyn stratadb_crypto::KeyProvider>>,
    /// Index in the background thread's name (`sx-maint-NN`), so that several
    /// engines in one process (e.g. the query log's) are told apart.
    pub maint_thread_index: usize,
    /// Ingest memory region (spec VIII.5.2, ARCH-01-006): memtable bytes are
    /// reserved here before the WAL append and released when flushed. When
    /// it is full, writers request a flush and wait up to
    /// `write_stall_timeout`, then fail with a retryable `ResourceExhausted`.
    pub memory: Option<Arc<stratadb_common::memory::MemoryTracker>>,
    /// Cache memory region: decoded Bloom and trigram filters are tracked
    /// here (not evictable yet, so tracked without a limit check).
    pub cache_memory: Option<Arc<stratadb_common::memory::MemoryTracker>>,
    /// Background memory region: a rewrite (compaction, retention, upgrade)
    /// reserves its input rows and index builders here first, and is
    /// postponed while the region is full. The index builders of a flush are
    /// tracked here too, but never refused (ADR-0071).
    pub background_memory: Option<Arc<stratadb_common::memory::MemoryTracker>>,
}

impl EngineOptions {
    /// The configured I/O engine, or the process-wide default.
    pub fn io_engine(&self) -> Arc<dyn stratadb_common::io::IoEngine> {
        self.io
            .clone()
            .unwrap_or_else(stratadb_common::io::default_io)
    }

    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            io: None,
            data_dir: data_dir.into(),
            wal: WalOptions::default(),
            memtable_max_bytes: 64 * 1024 * 1024,
            memtable_max_rows: 1_000_000,
            memtable_max_age: Duration::from_secs(60),
            max_frozen_memtables: 2,
            write_stall_timeout: Duration::from_secs(5),
            background: true,
            async_sync_interval: Duration::from_secs(1),
            verify_segments_on_open: false,
            flush_on_close: true,
            idempotency_window: Duration::from_secs(24 * 3600),
            idempotency_max_keys: 100_000,
            compaction: CompactionOptions::default(),
            merge_max_write_bytes_per_sec: None,
            merge_max_read_bytes_per_sec: 0,
            merge_max_cpu_percent: 0,
            old_segments_lifetime: Duration::from_secs(8 * 60),
            column_cache_bytes: 0,
            retention_interval: Duration::from_secs(60),
            default_retention: None,
            disk_reserve_bytes: 512 * 1024 * 1024,
            disk_reserve_ratio: 0.02,
            bloom_enabled: true,
            bloom_attribute_keys: ["request_id", "user_id", "session_id", "correlation_id"]
                .map(String::from)
                .to_vec(),
            bloom_resource_keys: Vec::new(),
            ngram_enabled: true,
            ngram_attribute_keys: Vec::new(),
            column_stats: true,
            column_sketches: true,
            segment_compression: true,
            segment_shredding: true,
            encryption: None,
            maint_thread_index: 0,
            memory: None,
            cache_memory: None,
            background_memory: None,
        }
    }
}

/// Which durability boundary an acknowledged write reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitLevel {
    /// Written to the OS page cache (Async mode): survives process crash only.
    WalWritten,
    /// Covered by a successful WAL fsync: survives OS crash and power loss.
    WalSynced,
}

impl CommitLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            CommitLevel::WalWritten => "wal_written",
            CommitLevel::WalSynced => "wal_synced",
        }
    }
}

/// Acknowledgement for a committed batch. Rows are query-visible on return.
#[derive(Debug, Clone)]
pub struct WriteReceipt {
    /// WAL sequence number of the batch (commit identifier).
    pub commit_seq: u64,
    pub accepted: usize,
    pub level: CommitLevel,
    /// True when an idempotency key matched an earlier commit: nothing new
    /// was written and `commit_seq`/`accepted` describe the original commit.
    pub duplicate: bool,
    /// Where this write's time went (insert lifecycle, spec IX.22.2).
    pub timings: WriteTimings,
}

/// Phases of one write, in order (zero for phases that did not happen).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteTimings {
    /// Waiting for flush backlog or ingest memory (`THROTTLED`); zero when
    /// the write did not wait.
    pub throttled: Duration,
    /// Encoding the WAL record and reserving memory (`VALIDATED` until the
    /// append starts).
    pub encode: Duration,
    /// Writing the WAL record (`VALIDATED` → `LOGGED`).
    pub wal_write: Duration,
    /// From written to durable (`LOGGED` → `DURABLE`).
    pub durable_wait: Duration,
    /// Publishing the rows in the memtable (`DURABLE` → `VISIBLE`).
    pub publish: Duration,
}

/// What recovery did when the engine opened.
#[derive(Debug, Clone, Default)]
pub struct OpenReport {
    pub created: bool,
    /// The last shutdown was clean and nothing changed since.
    pub clean: bool,
    pub manifest_version: u64,
    pub segments: usize,
    pub orphan_segments_removed: usize,
    pub segments_quarantined: usize,
    pub tmp_files_removed: usize,
    /// Obsolete (compacted/expired) segment files deleted during recovery.
    pub obsolete_deleted: usize,
    pub wal: RecoveryReport,
    pub rows_recovered_from_wal: u64,
    pub elapsed: Duration,
    /// What `elapsed` consists of.
    pub steps: OpenSteps,
}

/// A committed segment with an open reader.
#[derive(Debug)]
pub struct SegmentHandle {
    pub entry: SegmentEntry,
    pub reader: SegmentReader,
    bloom: std::sync::OnceLock<Option<Charged<stratadb_segment::bloom::BloomSet>>>,
    ngram: std::sync::OnceLock<Option<Charged<stratadb_segment::ngram::NgramSet>>>,
    stats: std::sync::OnceLock<Option<Charged<stratadb_segment::stats::StatsSet>>>,
    sketch: std::sync::OnceLock<Option<Charged<stratadb_segment::sketch::DistSet>>>,
    /// Where decoded filters are accounted.
    cache: Option<Arc<stratadb_common::memory::MemoryTracker>>,
    /// Decoded column cache shared by the engine's segments (opt-in).
    column_cache: Option<Arc<crate::colcache::ColumnCache>>,
    /// Process-unique identity of this immutable segment
    /// ([`crate::scan::ScanSource::identity`]).
    uid: u64,
}

/// See [`Snapshot::identity`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SnapshotIdentity {
    /// Segment identities, sorted.
    pub segments: Vec<u64>,
    /// Per memtable view (frozen ones first): visible rows, largest seq.
    pub memory: Vec<(u64, u64)>,
}

/// Source of [`SegmentHandle::uid`]: every opened segment gets a new value,
/// so a rewritten or reopened segment never shares an identity.
static NEXT_SEGMENT_UID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A decoded structure and its tracked memory (released with it).
#[derive(Debug)]
struct Charged<T> {
    value: T,
    _charge: Option<stratadb_common::memory::Reservation>,
}

impl<T> Charged<T> {
    fn new(
        value: T,
        bytes: usize,
        cache: Option<&Arc<stratadb_common::memory::MemoryTracker>>,
    ) -> Self {
        Self {
            value,
            _charge: cache.map(|c| stratadb_common::memory::Reservation::forced(c, bytes as u64)),
        }
    }
}

impl SegmentHandle {
    /// The segment's Bloom filters, decoded on first use. `None` if the
    /// segment has none (older writer) or they cannot be decoded (then
    /// queries simply do not use them).
    pub fn bloom(&self) -> Option<&stratadb_segment::bloom::BloomSet> {
        self.bloom
            .get_or_init(|| {
                let x = self.reader.footer().extension(stratadb_segment::bloom::EXT_BLOOM)?;
                match stratadb_segment::bloom::BloomSet::decode(&x.data) {
                    Ok(b) => Some(Charged::new(b, x.data.len(), self.cache.as_ref())),
                    Err(e) => {
                        tracing::warn!(segment = self.entry.id, error = %e, "ignoring undecodable bloom filters");
                        None
                    }
                }
            })
            .as_ref()
            .map(|c| &c.value)
    }

    /// The segment's trigram filters, decoded on first use (`None`: absent
    /// or undecodable — then `LIKE` simply scans).
    pub fn ngram(&self) -> Option<&stratadb_segment::ngram::NgramSet> {
        self.ngram
            .get_or_init(|| {
                let x = self.reader.footer().extension(stratadb_segment::ngram::EXT_NGRAM)?;
                match stratadb_segment::ngram::NgramSet::decode(&x.data) {
                    Ok(n) => Some(Charged::new(n, x.data.len(), self.cache.as_ref())),
                    Err(e) => {
                        tracing::warn!(segment = self.entry.id, error = %e, "ignoring undecodable ngram filters");
                        None
                    }
                }
            })
            .as_ref()
            .map(|c| &c.value)
    }

    /// The segment's column statistics, decoded on first use (`None`:
    /// absent, as in segments written before them, or undecodable — then
    /// nothing is pruned by them).
    pub fn column_stats(&self) -> Option<&stratadb_segment::stats::StatsSet> {
        self.stats
            .get_or_init(|| {
                let x = self.reader.footer().extension(stratadb_segment::stats::EXT_STATS)?;
                match stratadb_segment::stats::StatsSet::decode(&x.data) {
                    Ok(s) if s.rows == self.reader.footer().row_count => {
                        Some(Charged::new(s, x.data.len(), self.cache.as_ref()))
                    }
                    Ok(_) => {
                        tracing::warn!(segment = self.entry.id, "ignoring column statistics of another row count");
                        None
                    }
                    Err(e) => {
                        tracing::warn!(segment = self.entry.id, error = %e, "ignoring undecodable column statistics");
                        None
                    }
                }
            })
            .as_ref()
            .map(|c| &c.value)
    }

    /// The segment's value distributions (ADR-0049), decoded on first use;
    /// `None` when absent or unusable (estimates then fall back to
    /// heuristics).
    pub fn distributions(&self) -> Option<&stratadb_segment::sketch::DistSet> {
        self.sketch
            .get_or_init(|| {
                let x = self.reader.footer().extension(stratadb_segment::sketch::EXT_SKETCH)?;
                match stratadb_segment::sketch::DistSet::decode(&x.data) {
                    Ok(s) if s.rows == self.reader.footer().row_count => {
                        let bytes = s.size_bytes();
                        Some(Charged::new(s, bytes, self.cache.as_ref()))
                    }
                    Ok(_) => {
                        tracing::warn!(segment = self.entry.id, "ignoring value distributions of another row count");
                        None
                    }
                    Err(e) => {
                        tracing::warn!(segment = self.entry.id, error = %e, "ignoring undecodable value distributions");
                        None
                    }
                }
            })
            .as_ref()
            .map(|c| &c.value)
    }
}

/// Storage used by one tenant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TenantUsage {
    pub segments: usize,
    pub segment_rows: u64,
    pub segment_bytes: u64,
    /// Approximate in-memory (not yet flushed) bytes.
    pub memtable_bytes: u64,
}

impl TenantUsage {
    pub fn total_bytes(&self) -> u64 {
        self.segment_bytes + self.memtable_bytes
    }
}

/// Result of one flush call.
#[derive(Debug, Clone, Default)]
pub struct FlushReport {
    pub memtables_flushed: usize,
    pub segments_written: usize,
    pub rows_flushed: usize,
    pub bytes_written: u64,
    pub flushed_through_seq: u64,
    pub wal_segments_reclaimed: usize,
}

/// Point-in-time statistics.
#[derive(Debug, Clone)]
pub struct EngineStats {
    pub active_rows: usize,
    pub active_bytes: usize,
    pub frozen_memtables: usize,
    pub segments: usize,
    pub segment_bytes: u64,
    pub segment_rows: u64,
    pub manifest_version: u64,
    pub flushed_through_seq: u64,
    pub wal: WalStats,
    pub failed: Option<String>,
    pub batches_written: u64,
    pub events_written: u64,
    pub flushes: u64,
    pub flush_failures: u64,
    pub write_stalls: u64,
    pub write_rejections: u64,
    pub idempotency_keys: usize,
    pub idempotency_evictions: u64,
    pub duplicates_suppressed: u64,
    /// Obsolete segments still pinned by snapshots (awaiting deletion).
    pub obsolete_segments: usize,
    pub compactions: u64,
    pub segments_deleted: u64,
    pub retention_rows_deleted: u64,
    pub disk_free_bytes: u64,
    pub disk_total_bytes: u64,
    pub disk_write_rejections: u64,
    /// WAL fsync latency and group-commit size distributions.
    pub wal_metrics: stratadb_wal::WalMetrics,
    /// Duration of flushes that wrote at least one memtable.
    pub flush_seconds: stratadb_common::metrics::HistogramSnapshot,
    /// Engine-side INSERT stages (spec VIII.1.2, `strata_insert_stage_seconds`)
    /// in pipeline order: `admission` (backpressure wait), `wal_encode`
    /// (batch encoding), `wal_append`, `group_commit_wait`, `memtable_insert`.
    pub insert_stages: Vec<(&'static str, stratadb_common::metrics::HistogramSnapshot)>,
    /// Decoded column cache (`None` when off).
    pub column_cache: Option<stratadb_common::cache::CacheStats>,
    /// Compaction write throttle (ADR-0059).
    pub merge_throttle: crate::throttle::MergeThrottleStats,
    /// Read and CPU budgets, and postponed, split and paused maintenance
    /// (ADR-0071).
    pub maintenance: crate::budget::MaintenanceStats,
}

/// A consistent, tenant-scoped read view (spec §9.4): committed segments plus
/// memtable rows visible at the snapshot instant, with no row in both.
#[derive(Debug, Clone)]
pub struct Snapshot {
    tenant: TenantId,
    /// The tenant's committed segments at the snapshot instant: the
    /// published list itself (shared, O(1) to take; spec STRATA-SYS-17-001).
    segments: Arc<Vec<Arc<SegmentHandle>>>,
    /// Registration in the engine's snapshot registry (`system.snapshots`).
    pin: Arc<Pin>,
    /// Memtable rows visible at the snapshot instant: chunk pointers and
    /// counts (frozen memtables first, then the active one).
    memory: Vec<MemView>,
    /// The rows of a table built for one query ([`Snapshot::built`]).
    built: Option<parts::Built>,
}

impl Snapshot {
    pub fn tenant(&self) -> &TenantId {
        &self.tenant
    }

    /// Attribute (`"attributes"`) and resource (`"resource"`) keys present
    /// in this snapshot's segments, with the rows of the segments holding
    /// each, from segment metadata only. `true` when a segment had too many
    /// distinct keys to list (its keys are missing). Memtable rows are not
    /// included.
    pub fn attribute_key_rows(&self) -> (BTreeMap<(&'static str, String), u64>, bool) {
        let mut counts = BTreeMap::new();
        let mut truncated = false;
        for seg in self.segments.iter() {
            let f = seg.reader.footer();
            for (scope, ks) in [
                ("attributes", &f.attribute_keys),
                ("resource", &f.resource_keys),
            ] {
                match ks {
                    stratadb_segment::KeySet::Exact(set) => {
                        for k in set {
                            *counts.entry((scope, k.clone())).or_default() += f.row_count;
                        }
                    }
                    stratadb_segment::KeySet::Overflow => truncated = true,
                }
            }
        }
        (counts, truncated)
    }

    /// Name what holds this snapshot (a query id), shown by
    /// [`Engine::snapshots`]. The first label set wins.
    pub fn set_holder(&self, holder: impl Into<String>) {
        let _ = self.pin.holder.set(holder.into());
    }

    /// This snapshot's id in [`Engine::snapshots`].
    pub fn id(&self) -> u64 {
        self.pin.id
    }

    pub fn segments(&self) -> &[Arc<SegmentHandle>] {
        &self.segments
    }

    /// The committed segments (or the rows of a [`Snapshot::built`] table)
    /// as executor scan sources (spec STRATA-ARCH-01-003).
    pub fn sources(&self) -> Vec<Arc<dyn crate::scan::ScanSource>> {
        self.segments
            .iter()
            .map(|s| Arc::clone(s) as Arc<dyn crate::scan::ScanSource>)
            .chain(self.built_source())
            .collect()
    }

    /// The visible memtable rows as scan sources of at most `rows` rows
    /// each: windows of column chunks, cut where batches begin and end if
    /// that lets a window share a batch's columns.
    pub fn memory_chunks(&self, rows: usize) -> impl Iterator<Item = crate::scan::MemChunk<'_>> {
        self.memory.iter().flat_map(move |v| {
            v.chunks().flat_map(move |(c, n)| {
                c.windows(n, rows.max(1))
                    .map(move |r| crate::scan::MemChunk::new(v.tenant(), c, r.start, r.end))
            })
        })
    }

    /// Memtable rows visible to this snapshot.
    pub fn memory_row_count(&self) -> usize {
        self.memory.iter().map(MemView::rows).sum()
    }

    /// The visible memtable rows of each memtable (frozen ones first).
    pub fn memory_views(&self) -> &[MemView] {
        &self.memory
    }

    /// What this snapshot can see, as a value: the identities of its
    /// segments and, per memtable view, the visible row count and largest
    /// sequence number. Two snapshots of one tenant with equal identities
    /// see exactly the same rows (segments are immutable and keep their
    /// identity; memtables only grow, and every write raises both numbers).
    /// Other tenants' writes do not change it. Keys result caches (spec
    /// STRATA-ARCH-09-001). A [`Snapshot::built`] table equals no other.
    pub fn identity(&self) -> SnapshotIdentity {
        let built = self.built.as_ref();
        let mut segments: Vec<u64> = self
            .segments
            .iter()
            .map(|s| s.uid())
            .chain(built.map(|_| NEXT_SEGMENT_UID.fetch_add(1, Ordering::Relaxed)))
            .collect();
        segments.sort_unstable();
        SnapshotIdentity {
            segments,
            memory: self
                .memory
                .iter()
                .map(|v| (v.rows() as u64, v.max_seq()))
                .collect(),
        }
    }

    /// Largest WAL sequence number of any row this snapshot can see (0 when
    /// empty). Every write acknowledged before the snapshot was taken has a
    /// sequence number `<=` this value; rows with a larger sequence number
    /// were committed after it.
    pub fn max_visible_seq(&self) -> u64 {
        let seg = self.segments.iter().map(|s| s.entry.max_seq).max();
        let mem = self.memory.iter().map(MemView::max_seq).max();
        let built = self.built_source().map(|s| s.seq_range().1);
        seg.max(mem).max(built).unwrap_or(0)
    }

    /// Materialize every row, ordered by `(event_time, seq, idx)`.
    pub fn scan_all(&self) -> Result<Vec<(u64, u32, Event)>> {
        let mut out: Vec<(u64, u32, Event)> = Vec::new();
        for s in self.segments.iter() {
            for r in s.reader.read_rows()? {
                if r.event.tenant_id != self.tenant {
                    return Err(Error::corruption(
                        s.reader.path().display().to_string(),
                        "segment contains a row of another tenant",
                    ));
                }
                out.push((r.seq, r.idx, r.event));
            }
        }
        for v in &self.memory {
            out.extend(v.materialize()?);
        }
        out.sort_by_key(|(s, i, e)| (e.event_time, *s, *i));
        Ok(out)
    }
}

#[derive(Debug)]
struct State {
    active: Arc<Memtable>,
    frozen: VecDeque<Arc<FrozenMemtable>>,
    /// Committed segments per tenant, each list sorted by segment id. Lists
    /// are replaced copy-on-write (`Arc::make_mut`): a publish copies only
    /// the tenants it changes, and only while a snapshot holds the old list
    /// (spec STRATA-SYS-17-002).
    by_tenant: HashMap<TenantId, Arc<Vec<Arc<SegmentHandle>>>>,
    /// Removed from the visible set at the recorded instant; deleted once no
    /// snapshot holds them and `old_segments_lifetime` has passed.
    obsolete: Vec<(Arc<SegmentHandle>, Instant)>,
}

impl State {
    fn new(active: Arc<Memtable>, handles: Vec<Arc<SegmentHandle>>) -> Self {
        let mut st = Self {
            active,
            frozen: VecDeque::new(),
            by_tenant: HashMap::new(),
            obsolete: Vec::new(),
        };
        st.add_segments(handles);
        st
    }

    /// Every committed segment, sorted by id (admin and maintenance paths;
    /// O(segments)).
    fn all_segments(&self) -> Arc<Vec<Arc<SegmentHandle>>> {
        let mut v: Vec<Arc<SegmentHandle>> = self
            .by_tenant
            .values()
            .flat_map(|l| l.iter().cloned())
            .collect();
        v.sort_by_key(|s| s.entry.id);
        Arc::new(v)
    }

    fn add_segments(&mut self, handles: impl IntoIterator<Item = Arc<SegmentHandle>>) {
        for h in handles {
            let list = self.by_tenant.entry(h.entry.tenant.clone()).or_default();
            let l = Arc::make_mut(list);
            l.push(h);
            if l.len() > 1 && l[l.len() - 2].entry.id > l[l.len() - 1].entry.id {
                l.sort_by_key(|s| s.entry.id);
            }
        }
    }

    /// The immutable view snapshots are built from.
    fn read_view(&self) -> ReadView {
        ReadView {
            active: Arc::clone(&self.active),
            frozen: self.frozen.iter().cloned().collect(),
            by_tenant: self.by_tenant.clone(),
        }
    }
}

/// What snapshots are built from (spec STRATA-SYS-17-001): segments per
/// tenant and the memtables, as one immutable object published by an atomic
/// pointer swap after every change to segments or memtables (under the state
/// lock, so publishes are ordered). A snapshot loads it once and never takes
/// the state lock. Segments and memtables come from the same view, so no row
/// is in both.
#[derive(Debug)]
struct ReadView {
    active: Arc<Memtable>,
    frozen: Vec<Arc<FrozenMemtable>>,
    by_tenant: HashMap<TenantId, Arc<Vec<Arc<SegmentHandle>>>>,
}

/// Shards of the snapshot registry (a registration locks one shard).
const PIN_SHARDS: usize = 16;

/// The registry of live snapshots (`system.snapshots`, STRATA-SYS-17-005):
/// weak references, removed when the snapshot (all its clones) drops.
#[derive(Debug, Default)]
struct Pins {
    shards: [Mutex<Vec<Weak<Pin>>>; PIN_SHARDS],
    next: AtomicU64,
}

/// One live snapshot.
#[derive(Debug)]
struct Pin {
    id: u64,
    tenant: TenantId,
    created: Instant,
    created_unix_ms: i64,
    holder: OnceLock<String>,
    segments: Arc<Vec<Arc<SegmentHandle>>>,
    pins: Arc<Pins>,
}

impl Drop for Pin {
    fn drop(&mut self) {
        let shard = &self.pins.shards[(self.id as usize) % PIN_SHARDS];
        // This pin's own weak reference is dead now; drop every dead one.
        shard.lock().retain(|w| w.strong_count() > 0);
    }
}

impl Pins {
    fn register(
        self: &Arc<Self>,
        tenant: &TenantId,
        segments: Arc<Vec<Arc<SegmentHandle>>>,
    ) -> Arc<Pin> {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let pin = Arc::new(Pin {
            id,
            tenant: tenant.clone(),
            created: Instant::now(),
            created_unix_ms: time::now_unix_millis(),
            holder: OnceLock::new(),
            segments,
            pins: Arc::clone(self),
        });
        self.shards[(id as usize) % PIN_SHARDS]
            .lock()
            .push(Arc::downgrade(&pin));
        pin
    }

    fn live(&self) -> Vec<Arc<Pin>> {
        self.shards
            .iter()
            .flat_map(|s| {
                s.lock()
                    .iter()
                    .filter_map(Weak::upgrade)
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// One open snapshot in [`Engine::snapshots`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SnapshotInfo {
    pub id: u64,
    pub tenant: String,
    pub created_unix_ms: i64,
    pub age_ms: u64,
    /// What holds it (a query id), when the holder said.
    pub holder: Option<String>,
    pub segments: usize,
    /// Obsolete segments only this snapshot (or others like it) keeps alive.
    pub obsolete_segments_pinned: usize,
    pub obsolete_bytes_pinned: u64,
}

/// [`Engine::snapshots`] (spec STRATA-SYS-17-005).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SnapshotReport {
    pub open: Vec<SnapshotInfo>,
    /// Segments removed from the visible set whose files still exist
    /// (pinned by a snapshot or within `old_segments_lifetime`).
    pub obsolete_segments: usize,
    pub obsolete_bytes: u64,
    pub disk_total_bytes: u64,
    /// `obsolete_bytes / disk_total_bytes`.
    pub obsolete_ratio: f64,
    /// True above 10% of the disk (the server logs a warning).
    pub warn: bool,
}

/// Retained obsolete bytes above this share of the disk are warned about.
pub const RETAINED_WARN_RATIO: f64 = 0.10;

#[derive(Debug, Default)]
struct Counters {
    batches: AtomicU64,
    events: AtomicU64,
    flushes: AtomicU64,
    flush_failures: AtomicU64,
    stalls: AtomicU64,
    rejections: AtomicU64,
    duplicates: AtomicU64,
    compactions: AtomicU64,
    segments_deleted: AtomicU64,
    retention_rows_deleted: AtomicU64,
    disk_rejections: AtomicU64,
}

/// Cached free-space measurement of the data volume.
#[derive(Debug)]
struct DiskState {
    free: u64,
    total: u64,
    checked: Option<Instant>,
}

#[derive(Debug, Default)]
struct BgSignal {
    shutdown: bool,
    flush_requested: bool,
}

struct Shared {
    opts: EngineOptions,
    dir: PathBuf,
    wal: Wal,
    write_gate: RwLock<()>,
    state: Mutex<State>,
    /// Published read view (lock-free snapshots).
    view: arc_swap::ArcSwap<ReadView>,
    /// Decoded column cache (`None` when `column_cache_bytes` is 0).
    column_cache: Option<Arc<crate::colcache::ColumnCache>>,
    /// Live snapshots.
    pins: Arc<Pins>,
    /// Current durable manifest; its mutex also serializes flushes.
    manifest: Mutex<Manifest>,
    failed: Mutex<Option<String>>,
    stall_cv: Condvar,
    bg: Mutex<BgSignal>,
    bg_cv: Condvar,
    counters: Counters,
    flush_seconds: stratadb_common::metrics::Histogram,
    stage_admission: stratadb_common::metrics::Histogram,
    stage_encode: stratadb_common::metrics::Histogram,
    stage_memtable: stratadb_common::metrics::Histogram,
    open_report: OpenReport,
    dedup: Mutex<DedupIndex>,
    disk: Mutex<DiskState>,
    lock_file: DirLock,
    /// The directories as they were when open had made them durable.
    durable_layout: Option<startup::DirState>,
    /// Encryption keyring (ADR-0024); `None` for a plaintext directory.
    keys: Option<Arc<stratadb_crypto::Keyring>>,
    /// Temporary files of queries (ADR-0066).
    spill: Arc<crate::spill::SpillArea>,
    /// Memtable bytes reserved on the ingest tracker (released on flush and
    /// when the engine is dropped).
    ingest: IngestAccount,
    /// Background rewrite write throttle (ADR-0059).
    merge: crate::throttle::MergeThrottle,
    /// Read and CPU budgets of compaction and retention (ADR-0071).
    budget: crate::budget::MergeBudget,
    maintenance: crate::budget::MaintenanceCounters,
    /// Where the next retention pass goes on.
    retention_turns: Mutex<retention::Turns>,
    /// Foreground work (flushes, retention reads and changes, backups)
    /// waiting for the manifest lock: a throttled rewrite holding it writes
    /// the rest of its output at full speed.
    foreground_waiting: AtomicUsize,
    /// Manifest version and flushed-through sequence as last seen, for
    /// `stats()`, which never waits for the manifest lock.
    seen_manifest_version: AtomicU64,
    seen_flushed_through: AtomicU64,
    /// Set when the engine starts closing (throttled rewrites stop waiting).
    closing: AtomicBool,
}

/// Bytes this engine holds on the ingest memory tracker.
#[derive(Debug, Default)]
struct IngestAccount {
    tracker: Option<Arc<stratadb_common::memory::MemoryTracker>>,
    held: AtomicU64,
}

impl IngestAccount {
    fn release(&self, bytes: u64) {
        if let Some(t) = &self.tracker {
            let prev = self
                .held
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |h| {
                    Some(h.saturating_sub(bytes))
                })
                .unwrap_or(0);
            t.release(prev.min(bytes));
        }
    }

    fn add(&self, bytes: u64) {
        self.held.fetch_add(bytes, Ordering::AcqRel);
    }
}

impl Drop for IngestAccount {
    fn drop(&mut self) {
        if let Some(t) = &self.tracker {
            t.release(*self.held.get_mut());
        }
    }
}

/// The storage engine. Cheap to share by reference across threads.
pub struct Engine {
    shared: Arc<Shared>,
    bg_threads: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("dir", &self.shared.dir)
            .finish_non_exhaustive()
    }
}

const LOCK_FILE: &str = "LOCK";
const WAL_DIR: &str = "wal";
const SEGMENTS_DIR: &str = "segments";
const QUARANTINE_DIR: &str = "quarantine";

/// The exclusive lock of a data directory, held until this is dropped.
#[derive(Debug)]
pub struct DirLock(File);

impl Drop for DirLock {
    /// Unlocks explicitly. Closing the file is not enough: the lock belongs to
    /// the open file description, and a child process that another thread is
    /// starting shares it until its `exec`, so the directory would stay locked
    /// a moment longer.
    fn drop(&mut self) {
        // On an error the close that follows still releases the lock.
        let _ = self.0.unlock();
    }
}

/// Take the exclusive lock of a data directory until the returned value is
/// dropped; [`Engine::open`] does this itself. For offline tools that change
/// files without an engine: the mark of the last clean shutdown is removed, so
/// that the next open makes durable whatever a killed tool left (ADR-0072).
pub fn acquire_lock(dir: &Path) -> Result<DirLock> {
    let lock = lock_dir(dir)?;
    startup::drop_clean_mark(dir, &lock)?;
    Ok(lock)
}

// The LOCK file holds no data, only an advisory lock and the mark of a clean
// shutdown, so it is opened directly rather than through the I/O engine.
#[allow(clippy::disallowed_methods)]
fn lock_dir(dir: &Path) -> Result<DirLock> {
    use std::io::ErrorKind::{AlreadyExists, NotFound};
    let p = dir.join(LOCK_FILE);
    let open = || OpenOptions::new().read(true).write(true).open(&p);
    let f = match open() {
        Err(e) if e.kind() == NotFound => {
            match fsutil::create_new_file(&p) {
                // Another process was first.
                Err(Error::Io { source, .. }) if source.kind() == AlreadyExists => {}
                r => drop(r?),
            }
            open()
        }
        r => r,
    };
    try_lock(f.ctx(|| format!("opening {}", p.display()))?, dir)
}

/// [`acquire_lock`] for a tool that must not write: a missing `LOCK` file is
/// not created (`None`: no engine ever opened the directory).
#[allow(clippy::disallowed_methods)]
pub fn acquire_lock_read_only(dir: &Path) -> Result<Option<DirLock>> {
    let p = dir.join(LOCK_FILE);
    match File::open(&p) {
        Ok(f) => try_lock(f, dir).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(format!("opening {}", p.display()), e)),
    }
}

fn try_lock(f: File, dir: &Path) -> Result<DirLock> {
    match f.try_lock() {
        Ok(()) => Ok(DirLock(f)),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::new(
            ErrorKind::Unavailable,
            format!(
                "data directory {} is in use by another process",
                dir.display()
            ),
        )),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(Error::io(format!("locking {}", dir.display()), e))
        }
    }
}

/// The keyring of `dir`; `None` for a plaintext directory, whatever the key.
fn load_keyring(
    dir: &Path,
    key: Option<&dyn stratadb_crypto::KeyProvider>,
) -> Result<Option<stratadb_crypto::Keyring>> {
    match key {
        _ if !stratadb_crypto::Keyring::exists(dir) => Ok(None),
        Some(p) => stratadb_crypto::Keyring::load(dir, p),
        None => Err(Error::new(
            ErrorKind::PermissionDenied,
            "this data directory is encrypted (KEYRING present); configure its \
             key-encryption key",
        )),
    }
}

fn dir_has_files(dir: &Path) -> Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    if !fsutil::list_files(dir)?.is_empty() {
        return Ok(true);
    }
    for d in fsutil::list_dirs(dir)? {
        if dir_has_files(&d)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn open_segment(
    dir: &Path,
    entry: &SegmentEntry,
    full_verify: bool,
    keys: Option<&stratadb_crypto::Keyring>,
    io: &Arc<dyn stratadb_common::io::IoEngine>,
) -> Result<SegmentHandle> {
    let path = segment_path(dir, &entry.tenant, entry.id);
    let loc = path.display().to_string();
    let reader =
        SegmentReader::open_with_io(&path, keys, Arc::clone(io)).map_err(|e| match e.kind() {
            ErrorKind::Io if !path.exists() => Error::corruption(
                &loc,
                "segment referenced by the manifest is missing (restore from backup)",
            ),
            _ => e,
        })?;
    let f = reader.footer();
    if reader.footer_crc() != entry.footer_crc
        || f.segment_id != entry.id
        || f.tenant_id != entry.tenant
        || f.row_count != entry.row_count
        || f.min_seq != entry.min_seq
        || f.max_seq != entry.max_seq
    {
        return Err(Error::corruption(
            &loc,
            "segment does not match its manifest entry",
        ));
    }
    if full_verify {
        reader.verify()?;
    }
    Ok(SegmentHandle {
        entry: entry.clone(),
        reader,
        bloom: std::sync::OnceLock::new(),
        ngram: std::sync::OnceLock::new(),
        stats: std::sync::OnceLock::new(),
        sketch: std::sync::OnceLock::new(),
        cache: None,
        column_cache: None,
        uid: NEXT_SEGMENT_UID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    })
}

impl SegmentHandle {
    /// Account this segment's decoded filters on `cache`.
    pub(crate) fn tracked(
        mut self,
        cache: Option<&Arc<stratadb_common::memory::MemoryTracker>>,
        column_cache: Option<&Arc<crate::colcache::ColumnCache>>,
    ) -> Self {
        self.cache = cache.cloned();
        self.column_cache = column_cache.cloned();
        self
    }

    pub(crate) fn column_cache(&self) -> Option<&crate::colcache::ColumnCache> {
        self.column_cache.as_deref()
    }

    pub(crate) fn uid(&self) -> u64 {
        self.uid
    }
}

impl Engine {
    /// Open or create the database in `opts.data_dir`, running crash recovery.
    pub fn open(opts: EngineOptions) -> Result<Self> {
        let started = Instant::now();
        let dir = opts.data_dir.clone();
        // What is created here is durable at once, with its name.
        let existed = dir.is_dir();
        if !existed {
            fsutil::adopt_dir_durable(&dir)?;
        }
        let lock_file = lock_dir(&dir)?;
        let mut report = OpenReport::default();
        let mut laps = startup::Laps::start(started);
        // A process killed before its directory fsync may have left a renamed
        // MANIFEST or KEYRING, or a new directory, that power loss could still
        // undo; the data directory itself may be such a one. Recovery deletes
        // files and accepts writes relying on them.
        // After a clean shutdown everything is durable already (ADR-0072).
        let clean = startup::take_clean_mark(&dir, &lock_file)?;
        if !clean {
            if existed {
                fsutil::adopt_dir_durable(&dir)?;
            }
            fsutil::fsync_dir(&dir)?;
        }
        report.clean = clean;

        // 0. Encryption keyring (ADR-0024): created before anything else is
        // written encrypted; an encrypted directory never opens without its key.
        if fsutil::remove_if_exists(&fsutil::tmp_path(&stratadb_crypto::Keyring::path(&dir)))? {
            report.tmp_files_removed += 1;
        }
        let keys: Option<Arc<stratadb_crypto::Keyring>> = match (
            load_keyring(&dir, opts.encryption.as_deref())?,
            &opts.encryption,
        ) {
            (Some(k), _) => Some(Arc::new(k)),
            (None, Some(p)) => {
                let k = stratadb_crypto::Keyring::create(&dir, p.as_ref())?;
                tracing::info!(kek = k.kek_id(), "encryption at rest enabled for new files");
                Some(Arc::new(k))
            }
            (None, None) => None,
        };
        let k = keys.as_deref();
        let spill = Arc::new(crate::spill::SpillArea::open(
            &dir,
            opts.io_engine(),
            keys.is_some(),
            opts.disk_reserve_bytes,
            opts.disk_reserve_ratio,
        )?);
        report.tmp_files_removed += spill.stats().leftovers_removed as usize;

        report.steps.directory = laps.lap();

        // 1. Manifest (authoritative). Never silently re-initialize over data.
        if fsutil::remove_if_exists(&fsutil::tmp_path(&dir.join(crate::manifest::MANIFEST_FILE)))? {
            report.tmp_files_removed += 1;
        }
        let mut manifest = match Manifest::load_with(&dir, k, &*opts.io_engine())? {
            Some(m) => m,
            None => {
                if dir_has_files(&dir.join(WAL_DIR))? || dir_has_files(&dir.join(SEGMENTS_DIR))? {
                    return Err(Error::corruption(
                        dir.display().to_string(),
                        "MANIFEST is missing but WAL or segment files exist; refusing to \
                         initialize over existing data",
                    ));
                }
                let m = Manifest::initial();
                m.commit_with(&dir, k, &*opts.io_engine())?;
                report.created = true;
                m
            }
        };
        // Finish deletions recorded by compaction/retention before a crash.
        if !manifest.obsolete_segments.is_empty() {
            let mut dirs = BTreeSet::new();
            for o in &manifest.obsolete_segments {
                if fsutil::remove_if_exists(&segment_path(&dir, &o.tenant, o.id))? {
                    report.obsolete_deleted += 1;
                }
                dirs.insert(tenant_dir(&dir, &o.tenant));
            }
            for d in dirs.iter().filter(|d| d.is_dir()) {
                fsutil::fsync_dir(d)?;
            }
            manifest.version += 1;
            manifest.obsolete_segments.clear();
            manifest.commit_with(&dir, k, &*opts.io_engine())?;
        }
        report.manifest_version = manifest.version;
        report.steps.manifest = laps.lap();

        // 2. Segments: open every committed segment; clean up unreferenced files.
        let referenced: BTreeSet<(String, u64)> = manifest
            .segments
            .iter()
            .map(|s| (s.tenant.as_str().to_owned(), s.id))
            .collect();
        let seg_root = dir.join(SEGMENTS_DIR);
        fsutil::create_dir_durable(&seg_root)?;
        if !clean {
            fsutil::fsync_dir(&seg_root)?;
        }
        for tdir in fsutil::list_dirs(&seg_root)? {
            let tname = tdir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            let mut changed = false;
            for file in fsutil::list_files(&tdir)? {
                let name = file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                if name.ends_with(".tmp") {
                    fsutil::remove_if_exists(&file)?;
                    report.tmp_files_removed += 1;
                    changed = true;
                    continue;
                }
                let Some(id) = stratadb_segment::parse_segment_file_name(name) else {
                    tracing::warn!(file = %file.display(), "ignoring unexpected file in segment directory");
                    continue;
                };
                if referenced.contains(&(tname.clone(), id)) {
                    continue;
                }
                if id >= manifest.next_segment_id {
                    // Output of a flush that crashed before its manifest commit;
                    // its rows are still in the WAL.
                    fsutil::remove_if_exists(&file)?;
                    report.orphan_segments_removed += 1;
                    changed = true;
                } else {
                    // Unreferenced but once allocated: never delete data we cannot
                    // prove is redundant. Move aside for operator inspection.
                    let qdir = dir.join(QUARANTINE_DIR);
                    fsutil::create_dir_durable(&qdir)?;
                    let target = qdir.join(format!("{tname}-{name}"));
                    fsutil::rename(&file, &target)
                        .ctx(|| format!("quarantining {}", file.display()))?;
                    fsutil::fsync_dir(&qdir)?;
                    tracing::warn!(file = %file.display(), "quarantined unreferenced segment");
                    report.segments_quarantined += 1;
                    changed = true;
                }
            }
            if changed {
                fsutil::fsync_dir(&tdir)?;
            }
        }
        report.steps.cleanup = laps.lap();
        // Decoded column cache (opt-in), charged to the cache region.
        let column_cache = (opts.column_cache_bytes > 0).then(|| {
            Arc::new(crate::colcache::ColumnCache::new(
                opts.column_cache_bytes,
                opts.cache_memory.clone(),
            ))
        });
        let io = opts.io_engine();
        let handles = startup::open_all(&manifest.segments, |entry| {
            open_segment(&dir, entry, opts.verify_segments_on_open, k, &io)
                .map(|h| Arc::new(h.tracked(opts.cache_memory.as_ref(), column_cache.as_ref())))
        })?;
        report.segments = handles.len();
        report.steps.segments = laps.lap();

        // 3. WAL replay into the active memtable.
        let active = Arc::new(Memtable::new());
        let lim = DecodeLimits::default();
        let mut recovered_rows = 0u64;
        let mut keys_found = idempotency::Recovery::new(
            i64::try_from(opts.idempotency_window.as_millis()).unwrap_or(i64::MAX),
            opts.idempotency_max_keys,
            time::now_unix_millis(),
        );
        for h in &handles {
            if let Some(x) = h.reader.footer().extension(idempotency::EXT_IDEMPOTENCY) {
                let ms = idempotency::decode_extension(&x.data).map_err(|e| {
                    Error::corruption(h.reader.path().display().to_string(), e.to_string())
                })?;
                for m in ms {
                    keys_found.add(&h.entry.tenant, m);
                }
            }
        }
        let corrupt =
            |seq: u64, e: Error| Error::corruption(format!("WAL record {seq}"), e.to_string());
        let (wal, wal_report) = Wal::open_with(
            &dir.join(WAL_DIR),
            WalOptions {
                keys: keys.clone(),
                io: Some(opts.wal.io.clone().unwrap_or_else(|| opts.io_engine())),
                closed_cleanly: clean,
                ..opts.wal.clone()
            },
            manifest.flushed_through_seq,
            |seq, rtype, payload| {
                // Row (types 1, 2) or columnar (types 3, 4) batch body, into
                // columns: columnar records need no row intermediate
                // (spec STRATA-SYS-07-002).
                let decode = |b: &[u8]| match rtype {
                    RecordType::EventBatch | RecordType::IdempotentEventBatch => {
                        decode_batch(b, &lim).and_then(EventColumns::from_events)
                    }
                    RecordType::ColumnarEventBatch | RecordType::IdempotentColumnarEventBatch => {
                        stratadb_schema::columnar::decode_columns(b, &lim)
                    }
                };
                Ok(match rtype {
                    RecordType::EventBatch | RecordType::ColumnarEventBatch => {
                        (decode(payload).map_err(|e| corrupt(seq, e))?, None)
                    }
                    RecordType::IdempotentEventBatch | RecordType::IdempotentColumnarEventBatch => {
                        let (key, digest, committed_ms, rest) =
                            idempotency::decode_record(payload).map_err(|e| corrupt(seq, e))?;
                        let cols = decode(rest).map_err(|e| corrupt(seq, e))?;
                        let meta = BatchMeta {
                            key,
                            digest,
                            commit_seq: seq,
                            accepted: cols.len() as u32,
                            committed_ms,
                        };
                        (cols, Some(meta))
                    }
                })
            },
            |seq, (cols, meta): (EventColumns, Option<BatchMeta>)| {
                if let Some(m) = &meta {
                    keys_found.add(&cols.tenant, m.clone());
                }
                recovered_rows += cols.len() as u64;
                active.insert_columns(seq, cols, meta)
            },
        )?;
        let dedup = keys_found.finish(time::now_unix_millis());
        report.wal = wal_report;
        report.rows_recovered_from_wal = recovered_rows;
        report.steps.wal = laps.lap();
        report.elapsed = started.elapsed();
        tracing::info!(
            segments = report.segments,
            wal_rows = recovered_rows,
            orphans = report.orphan_segments_removed,
            after_clean_shutdown = report.clean,
            elapsed_ms = report.elapsed.as_millis() as u64,
            "storage engine opened"
        );

        // Everything open changed is durable, or it would have failed.
        let durable_layout = startup::DirState::read(&dir)?;
        let initial = State::new(active, handles);
        let (seen_version, seen_flushed) = (manifest.version, manifest.flushed_through_seq);
        let shared = Arc::new(Shared {
            dir: dir.clone(),
            wal,
            write_gate: RwLock::new(()),
            view: arc_swap::ArcSwap::from_pointee(initial.read_view()),
            column_cache: column_cache.clone(),
            state: Mutex::new(initial),
            pins: Arc::new(Pins::default()),
            manifest: Mutex::new(manifest),
            failed: Mutex::new(None),
            stall_cv: Condvar::new(),
            bg: Mutex::new(BgSignal::default()),
            bg_cv: Condvar::new(),
            counters: Counters::default(),
            flush_seconds: stratadb_common::metrics::Histogram::latency(),
            stage_admission: stratadb_common::metrics::Histogram::stage(),
            stage_encode: stratadb_common::metrics::Histogram::stage(),
            stage_memtable: stratadb_common::metrics::Histogram::stage(),
            open_report: report,
            dedup: Mutex::new(dedup),
            disk: Mutex::new(DiskState {
                free: u64::MAX,
                total: u64::MAX,
                checked: None,
            }),
            lock_file,
            durable_layout,
            keys,
            spill,
            ingest: IngestAccount {
                tracker: opts.memory.clone(),
                held: AtomicU64::new(0),
            },
            merge: crate::throttle::MergeThrottle::new(opts.merge_max_write_bytes_per_sec),
            budget: crate::budget::MergeBudget::new(
                opts.merge_max_read_bytes_per_sec,
                opts.merge_max_cpu_percent,
            ),
            maintenance: crate::budget::MaintenanceCounters::default(),
            retention_turns: Mutex::default(),
            foreground_waiting: AtomicUsize::new(0),
            closing: AtomicBool::new(false),
            seen_manifest_version: AtomicU64::new(seen_version),
            seen_flushed_through: AtomicU64::new(seen_flushed),
            opts,
        });
        // Rows replayed from the WAL are in memory already: track them
        // without a limit check (writers stall until they are flushed).
        if let Some(t) = &shared.ingest.tracker {
            let st = shared.state.lock();
            let bytes =
                (st.active.bytes() + st.frozen.iter().map(|f| f.bytes).sum::<usize>()) as u64;
            t.force_reserve(bytes);
            shared.ingest.add(bytes);
        }
        let engine = Engine {
            bg_threads: Mutex::new(Vec::new()),
            shared: Arc::clone(&shared),
        };
        if shared.opts.background {
            let s = Arc::clone(&shared);
            let h = std::thread::Builder::new()
                .name(stratadb_common::threads::Role::Maint.thread_name(s.opts.maint_thread_index))
                .spawn(move || background_loop(&s))
                .ctx(|| "spawning background thread".to_owned())?;
            engine.bg_threads.lock().push(h);
            if shared.opts.wal.durability == Durability::Async {
                let s = Arc::clone(&shared);
                let h = std::thread::Builder::new()
                    .name("sx-maint-wal".to_owned())
                    .spawn(move || wal_sync_loop(&s))
                    .ctx(|| "spawning the WAL sync thread".to_owned())?;
                engine.bg_threads.lock().push(h);
            }
        }
        Ok(engine)
    }

    pub fn data_dir(&self) -> &Path {
        &self.shared.dir
    }

    /// Where queries keep temporary files (ADR-0066).
    pub fn spill_area(&self) -> &Arc<crate::spill::SpillArea> {
        &self.shared.spill
    }

    pub fn open_report(&self) -> &OpenReport {
        &self.shared.open_report
    }

    /// Commit a batch of events for `tenant`. All events must carry
    /// `tenant` as their tenant id (set from the authenticated principal).
    pub fn write_batch(&self, tenant: &TenantId, events: Vec<Event>) -> Result<WriteReceipt> {
        self.shared.write_batch(tenant, events, None, None)
    }

    /// Like [`Engine::write_batch`], deduplicated by `key` within the
    /// configured window (see [`crate::idempotency`] for the exact contract).
    pub fn write_batch_idempotent(
        &self,
        tenant: &TenantId,
        events: Vec<Event>,
        key: Option<IdempotencyKey>,
    ) -> Result<WriteReceipt> {
        self.shared.write_batch(tenant, events, key, None)
    }

    /// [`Engine::write_batch_idempotent`] for events whose memory is reserved
    /// already ([`Engine::ingest_budget`]): the reservation passes to the
    /// memtable, and only what it is short of is reserved in addition.
    pub fn write_batch_reserved(
        &self,
        tenant: &TenantId,
        events: Vec<Event>,
        key: Option<IdempotencyKey>,
        held: Option<stratadb_common::memory::Reservation>,
    ) -> Result<WriteReceipt> {
        self.shared.write_batch(tenant, events, key, held)
    }

    /// The memory of one request on the ingest region, from its body to its
    /// batch.
    pub fn ingest_budget(&self) -> IngestBudget {
        IngestBudget::new(&self.shared)
    }

    /// Flush all memtables to segments now.
    pub fn flush(&self) -> Result<FlushReport> {
        self.shared.flush()
    }

    /// Create a consistent, verified backup in `dest` (see
    /// [`check_backup_destination`] for where that may be). See [`backup`](self) module docs for the consistency point.
    pub fn backup(&self, dest: &Path) -> Result<BackupReport> {
        self.shared.backup(dest)
    }

    /// Rewrite segments written in older formats to the current one
    /// (irreversible for older binaries: take a backup first). With
    /// encryption on, plaintext segments are rewritten too, the memtables
    /// flushed, and the WAL segments they no longer need deleted, so that no
    /// event data stays in the clear except in `quarantine/` (see
    /// [`plaintext_files`]). `dry_run` only reports what would change;
    /// [`OfflineSegments::upgrade_plan`] does so without an engine.
    pub fn upgrade_segments(&self, dry_run: bool) -> Result<UpgradeReport> {
        self.shared.upgrade(dry_run)
    }

    /// Move everything that is not under the newest data key to it, for use
    /// after a data key rotation: segments are copied byte for byte, so nothing
    /// in them changes except their id, the memtables are flushed, and the WAL
    /// segments they no longer need deleted. What `quarantine/` holds stays as
    /// it is. An interrupted run is continued by the next one. `progress` is
    /// called after every batch of segments. The writes are not throttled:
    /// meant for a database at rest.
    /// [`OfflineSegments::key_rewrite_plan`] tells what there is to do.
    pub fn rewrite_to_active_key(
        &self,
        progress: &mut dyn FnMut(&KeyRewriteReport),
    ) -> Result<KeyRewriteReport> {
        self.shared.rewrite_to_active_key(progress)
    }

    /// Index filters of every committed segment (spec §12.8). With `verify`,
    /// each segment's rows are read to check that no filter misses a stored
    /// value and whether the filters match the current configuration.
    pub fn indexes(&self, verify: bool) -> Result<Vec<SegmentIndexes>> {
        self.shared.indexes(verify)
    }

    /// Rebuild the filters of segments that are stale (configuration changed)
    /// or unsound, by rewriting them from their rows (spec §3.1). `dry_run`
    /// only reports which segments would be rebuilt.
    pub fn rebuild_indexes(&self, dry_run: bool) -> Result<IndexRebuildReport> {
        self.shared.rebuild_indexes(dry_run)
    }

    /// Run one compaction pass (at most one merge group per tenant) and delete
    /// obsolete files no snapshot still references. When a flush or other
    /// foreground work waits, the pass ends after the group in progress; the
    /// next one takes the rest.
    pub fn compact(&self) -> Result<CompactionReport> {
        self.shared.compact()
    }

    /// Apply retention policies as of `now_ms` (Unix milliseconds). A segment
    /// that cannot be rewritten does not stop the others: see `failed` and
    /// `deferred_for_memory` in the report. Foreground work goes first between
    /// two segments.
    pub fn enforce_retention(&self, now_ms: i64) -> Result<RetentionReport> {
        self.shared.enforce_retention_fully(now_ms)
    }

    /// Set (or with `None`, remove) a tenant's retention policy; durable.
    pub fn set_retention(&self, tenant: &TenantId, policy: Option<RetentionPolicy>) -> Result<()> {
        self.shared.set_retention(tenant, policy)
    }

    pub fn retention_policies(&self) -> BTreeMap<TenantId, RetentionPolicy> {
        self.shared.manifest_foreground().retention.clone()
    }

    /// Force a WAL sync (meaningful in `Async` mode).
    pub fn sync_wal(&self) -> Result<()> {
        self.shared.wal.sync().inspect_err(|e| self.shared.fail(e))
    }

    /// Current storage usage of one tenant (committed segments + memtables);
    /// used for storage quotas (spec §3.4).
    pub fn tenant_usage(&self, tenant: &TenantId) -> TenantUsage {
        let st = self.shared.state.lock();
        let mut u = TenantUsage::default();
        for s in st.by_tenant.get(tenant).into_iter().flat_map(|l| l.iter()) {
            u.segment_bytes += s.entry.file_bytes;
            u.segment_rows += s.entry.row_count;
            u.segments += 1;
        }
        u.memtable_bytes = st.active.tenant_bytes(tenant) as u64
            + st.frozen
                .iter()
                .map(|f| f.tenant_bytes.get(tenant).copied().unwrap_or(0) as u64)
                .sum::<u64>();
        u
    }

    /// Take a consistent read view of one tenant's data.
    pub fn snapshot(&self, tenant: &TenantId) -> Snapshot {
        self.shared.snapshot(tenant)
    }

    /// Open snapshots with their holders, and the obsolete segment bytes
    /// retained on disk (spec STRATA-SYS-17-005, `system.snapshots`).
    pub fn snapshots(&self) -> SnapshotReport {
        self.shared.snapshots()
    }

    /// Set the background rewrite write-rate limit live (`None`: automatic,
    /// `Some(0)`: unlimited; ADR-0059). Writes already waiting see it
    /// within 50 ms.
    pub fn set_merge_write_rate(&self, bytes_per_sec: Option<u64>) {
        self.shared.merge.set_configured(bytes_per_sec);
    }

    /// Raise the rewrite rate while foreground load is low (the server
    /// sets [`crate::throttle::IDLE_BOOST`] when idle and 1 otherwise).
    pub fn set_merge_boost(&self, boost: f64) {
        self.shared.merge.set_boost(boost);
    }

    /// The decoded column cache as an evictable cache, for the process's
    /// elastic cache pool (STRATA-SYS-05-008); `None` when disabled.
    pub fn column_cache_reclaimable(
        &self,
    ) -> Option<Arc<dyn stratadb_common::cachepool::Reclaimable>> {
        self.shared
            .column_cache
            .as_ref()
            .map(|c| Arc::clone(c) as Arc<dyn stratadb_common::cachepool::Reclaimable>)
    }

    pub fn stats(&self) -> EngineStats {
        self.shared.stats()
    }

    /// Storage read-path counters (descriptor budget, retries, short reads).
    pub fn io_stats(&self) -> stratadb_common::io::IoStats {
        self.shared.opts.io_engine().stats()
    }

    /// Per-device latency histograms of the engine's I/O backend
    /// (STRATA-SYS-04-023).
    pub fn io_device_stats(&self) -> Vec<stratadb_common::io::DeviceIoStats> {
        self.shared.opts.io_engine().device_stats()
    }

    /// `st_dev` of the data directory (its device's entry in
    /// [`Engine::io_device_stats`]).
    pub fn data_device(&self) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&self.shared.dir).ok().map(|m| m.dev())
    }

    /// WAL format version this engine writes (`WalOptions::format_version`).
    pub fn wal_format_version(&self) -> u16 {
        self.shared.opts.wal.format_version
    }

    /// Error message if the engine is in the failed (fail-stop) state.
    pub fn failure(&self) -> Option<String> {
        self.shared.failed.lock().clone()
    }

    /// True while free disk space is below the configured reserve, i.e. new
    /// writes are refused until space is freed (spec IX.22.6 `READ_ONLY`).
    /// Does not count as a rejection.
    pub fn disk_below_reserve(&self) -> bool {
        let sh = &self.shared;
        let (free, total) = sh.disk_space();
        let reserve = sh
            .opts
            .disk_reserve_bytes
            .max((total as f64 * sh.opts.disk_reserve_ratio) as u64);
        free < reserve
    }

    /// Verify every committed segment fully (all checksums and statistics).
    pub fn verify(&self) -> Result<usize> {
        let segs = self.shared.state.lock().all_segments();
        for s in segs.iter() {
            s.reader.verify()?;
        }
        Ok(segs.len())
    }

    /// Graceful shutdown: stop background work, flush (if configured and
    /// healthy), sync the WAL, and prepare a quick start: do not leave it a
    /// large WAL segment to read, and mark the shutdown as clean (ADR-0072).
    pub fn close(self) -> Result<()> {
        self.stop_background();
        let s = &self.shared;
        if s.failed.lock().is_some() {
            return Err(Error::unavailable(
                "engine closed in failed state; recovery will run on next open",
            ));
        }
        if s.opts.flush_on_close {
            s.flush()?;
        }
        s.wal.sync()?;
        // The data is safe. Without the rest, the next start is slower.
        if let Err(e) = s.prepare_quick_start() {
            tracing::warn!(error = %e, "could not prepare a quick start");
        }
        Ok(())
    }

    fn stop_background(&self) {
        // A throttled rewrite in progress finishes at full speed.
        self.shared.closing.store(true, Ordering::Release);
        {
            let mut g = self.shared.bg.lock();
            g.shutdown = true;
        }
        self.shared.bg_cv.notify_all();
        for h in self.bg_threads.lock().drain(..) {
            if h.join().is_err() {
                tracing::error!("background thread panicked");
            }
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop_background();
        // Best effort only: recovery handles anything not synced here.
        if self.shared.failed.lock().is_none() {
            if let Err(e) = self.shared.wal.sync() {
                tracing::warn!(error = %e, "WAL sync on drop failed");
            }
        }
    }
}

impl Shared {
    fn fail(&self, e: &Error) {
        if matches!(
            e.kind(),
            ErrorKind::Indeterminate | ErrorKind::Unavailable | ErrorKind::Io | ErrorKind::Internal
        ) {
            let mut f = self.failed.lock();
            if f.is_none() {
                tracing::error!(error = %e, "storage engine entering failed state");
                *f = Some(e.to_string());
            }
        }
    }

    fn check_healthy(&self) -> Result<()> {
        match &*self.failed.lock() {
            Some(why) => Err(Error::unavailable(format!(
                "storage engine is in failed state (restart required): {why}"
            ))),
            None => Ok(()),
        }
    }

    /// Refresh (at most every 200 ms) and return (free, total) bytes.
    fn disk_space(&self) -> (u64, u64) {
        let mut d = self.disk.lock();
        if d.checked
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(200))
        {
            match (fs4::available_space(&self.dir), fs4::total_space(&self.dir)) {
                (Ok(f), Ok(t)) => {
                    d.free = f;
                    d.total = t;
                }
                (Err(e), _) | (_, Err(e)) => {
                    tracing::warn!(error = %e, "could not measure free disk space");
                }
            }
            d.checked = Some(Instant::now());
        }
        (d.free, d.total)
    }

    /// Fail with a retryable `resource_exhausted` if writing `extra` more
    /// bytes would take free space below the reserve.
    fn check_disk(&self, extra: u64) -> Result<()> {
        let (free, total) = self.disk_space();
        let reserve = self.opts.disk_reserve(total);
        if free < reserve.saturating_add(extra) {
            self.counters
                .disk_rejections
                .fetch_add(1, Ordering::Relaxed);
            return Err(Error::resource_exhausted(format!(
                "free disk space ({free} B) is below the reserve ({reserve} B) plus {extra} B needed; \
                 writes are paused until space is freed (retention, compaction, or more disk)"
            )));
        }
        Ok(())
    }

    fn segment_write_options(&self) -> stratadb_segment::WriteOptions {
        stratadb_segment::WriteOptions {
            compress: self.opts.segment_compression,
            shred: self.opts.segment_shredding,
        }
    }

    /// Footer extensions for a new segment: idempotency keys and Bloom filters.
    fn segment_extensions(
        &self,
        rows: &[RowRef<'_>],
        metas: &[BatchMeta],
    ) -> Vec<stratadb_segment::Extension> {
        let mut x = Vec::new();
        if !metas.is_empty() {
            x.push(stratadb_segment::Extension {
                tag: idempotency::EXT_IDEMPOTENCY,
                required: false,
                data: idempotency::encode_extension(metas),
            });
        }
        x.extend(self.opts.index_extensions(rows));
        x
    }
}

impl EngineOptions {
    /// Free space that writes leave on a volume of `total` bytes.
    fn disk_reserve(&self, total: u64) -> u64 {
        self.disk_reserve_bytes
            .max((total as f64 * self.disk_reserve_ratio) as u64)
    }

    /// Index extensions (Bloom, trigram) the current configuration builds for
    /// `rows`. Deterministic: equal rows and settings give equal bytes.
    pub(crate) fn index_extensions(&self, rows: &[RowRef<'_>]) -> Vec<stratadb_segment::Extension> {
        let mut x = Vec::new();
        let input = stratadb_segment::index_input::IndexInput::new(rows);
        if self.bloom_enabled {
            let b = stratadb_segment::bloom::BloomSet::from_input(
                &input,
                &self.bloom_attribute_keys,
                &self.bloom_resource_keys,
            );
            x.push(b.to_extension());
        }
        if self.ngram_enabled || !self.ngram_attribute_keys.is_empty() {
            let n = stratadb_segment::ngram::NgramSet::from_input(
                &input,
                self.ngram_enabled,
                &self.ngram_attribute_keys,
                &[],
            );
            x.push(n.to_extension());
        }
        if self.column_stats {
            x.push(stratadb_segment::stats::StatsSet::from_input(&input).to_extension());
        }
        if self.column_sketches {
            x.push(stratadb_segment::sketch::DistSet::from_input(&input).to_extension());
        }
        x
    }
}

impl Shared {
    fn request_flush(&self) {
        self.bg.lock().flush_requested = true;
        self.bg_cv.notify_all();
    }

    /// A memtable waits to be flushed: a frozen one, or an active one over
    /// its threshold.
    fn memtables_need_flush(&self) -> bool {
        let st = self.state.lock();
        !st.frozen.is_empty() || self.active_over_threshold(&st.active)
    }

    /// An automatic flush is due. The background thread that will run it may
    /// be busy with a rewrite and so cannot wait for the manifest lock: the
    /// rewrite asks here instead, stops pacing and, between merge groups,
    /// ends the pass (ADR-0059). Never without that thread: then only a
    /// `flush` call flushes, and it counts itself in `foreground_waiting`.
    fn flush_due(&self) -> bool {
        if !self.opts.background {
            return false;
        }
        let requested = self.bg.lock().flush_requested;
        requested || self.memtables_need_flush()
    }

    /// Reserve `bytes` of ingest memory. When the region is full, ask for a
    /// flush (which releases memtable memory) and wait up to the stall
    /// timeout; a batch larger than the whole region is refused at once, for
    /// good. What the request holds already (`held`) counts towards `bytes`;
    /// the rest of it stays there. Returns the bytes reserved (0 without a
    /// tracker) and whether the write had to wait.
    fn reserve_ingest(
        &self,
        bytes: u64,
        held: Option<&mut stratadb_common::memory::Reservation>,
    ) -> Result<(u64, bool)> {
        let Some(t) = &self.ingest.tracker else {
            return Ok((0, false));
        };
        let had = held.map_or(0, |h| h.hand_over(t, bytes));
        let more = bytes - had;
        let mut waited = false;
        if t.try_reserve(more).is_err() {
            if let Some(limit) = t.lowest_limit().filter(|l| bytes > *l) {
                self.counters.rejections.fetch_add(1, Ordering::Relaxed);
                t.release(had);
                return Err(Error::limit_exceeded(format!(
                    "the batch needs {} of ingest memory but the limit is {}; send smaller batches",
                    human(bytes),
                    human(limit)
                )));
            }
            waited = true;
            self.counters.stalls.fetch_add(1, Ordering::Relaxed);
            self.request_flush();
            if let Err(e) = t.reserve_wait(more, self.opts.write_stall_timeout) {
                self.counters.rejections.fetch_add(1, Ordering::Relaxed);
                t.release(had);
                return Err(Error::resource_exhausted(format!(
                    "write stalled: ingest memory is full; retry with backoff ({})",
                    e.to_string().trim_start_matches("resource_exhausted: ")
                )));
            }
        }
        self.ingest.add(bytes);
        Ok((bytes, waited))
    }

    fn active_over_threshold(&self, active: &Memtable) -> bool {
        active.bytes() >= self.opts.memtable_max_bytes
            || active.rows() >= self.opts.memtable_max_rows
            || active
                .age()
                .is_some_and(|a| a >= self.opts.memtable_max_age)
    }

    fn write_batch(
        &self,
        tenant: &TenantId,
        events: Vec<Event>,
        key: Option<IdempotencyKey>,
        mut held: Option<stratadb_common::memory::Reservation>,
    ) -> Result<WriteReceipt> {
        if events.is_empty() {
            return Err(Error::invalid_input("batch contains no events"));
        }
        if events.iter().any(|e| &e.tenant_id != tenant) {
            // Defense in depth (spec §18.4): the API layer sets tenant ids
            // from the principal; a mismatch here is a bug or an attack.
            return Err(Error::invalid_input(
                "event tenant does not match the authenticated tenant",
            ));
        }
        self.check_healthy()?;
        self.check_disk(0)?;

        // Backpressure (spec §7.4): bounded frozen backlog.
        let admitted = Instant::now();
        let mut stalled = false;
        {
            let mut st = self.state.lock();
            if st.frozen.len() >= self.opts.max_frozen_memtables {
                self.counters.stalls.fetch_add(1, Ordering::Relaxed);
                stalled = true;
                drop(st);
                self.request_flush();
                st = self.state.lock();
                let deadline = Instant::now() + self.opts.write_stall_timeout;
                while st.frozen.len() >= self.opts.max_frozen_memtables {
                    if self.stall_cv.wait_until(&mut st, deadline).timed_out()
                        && st.frozen.len() >= self.opts.max_frozen_memtables
                    {
                        self.counters.rejections.fetch_add(1, Ordering::Relaxed);
                        return Err(Error::resource_exhausted(
                            "write stalled: flush backlog is full; retry with backoff",
                        ));
                    }
                }
            }
        }

        // Time throttled (spec IX.22.2 `THROTTLED`): only real waits count.
        let admission = admitted.elapsed();
        self.stage_admission.observe_duration(admission);
        let mut throttled = if stalled { admission } else { Duration::ZERO };
        let n = events.len();
        let level = match self.opts.wal.durability {
            Durability::Async => CommitLevel::WalWritten,
            Durability::Sync | Durability::GroupCommit { .. } => CommitLevel::WalSynced,
        };
        let now_ms = time::now_unix_millis();
        if let Some(k) = &key {
            if let Reservation::Duplicate(m) = self.dedup.lock().reserve(tenant, k, now_ms)? {
                self.counters.duplicates.fetch_add(1, Ordering::Relaxed);
                return Ok(WriteReceipt {
                    commit_seq: m.commit_seq,
                    accepted: m.accepted as usize,
                    level,
                    duplicate: true,
                    timings: WriteTimings {
                        throttled,
                        ..WriteTimings::default()
                    },
                });
            }
        }
        let encoding = Instant::now();
        // WAL v3 writes the columnar batch (spec STRATA-SYS-07-002); v2 (the
        // rollback window) the row batch.
        let columnar = self.opts.wal.format_version >= 3;
        let (batch, approx) = if columnar {
            match stratadb_schema::columnar::encode_batch_sized(&events) {
                Ok(b) => b,
                Err(e) => {
                    if let Some(k) = &key {
                        self.dedup.lock().abort(tenant, k);
                    }
                    return Err(e);
                }
            }
        } else {
            let approx = events.iter().map(Event::approx_size).sum();
            (encode_batch(&events), approx)
        };
        // What the memtable charges for the batch (released on flush).
        let bytes = crate::memtable::sized_batch_bytes(n, approx);
        let (rtype, payload) = match (&key, columnar) {
            (Some(k), true) => (
                RecordType::IdempotentColumnarEventBatch,
                idempotency::encode_record(k, now_ms, &batch),
            ),
            (Some(k), false) => (
                RecordType::IdempotentEventBatch,
                idempotency::encode_record(k, now_ms, &batch),
            ),
            (None, true) => (RecordType::ColumnarEventBatch, batch),
            (None, false) => (RecordType::EventBatch, batch),
        };
        let encode = encoding.elapsed();
        self.stage_encode.observe_duration(encode);
        // Ingest memory (spec VIII.5.2): reserved before the WAL append, so a
        // write is refused before it is durable, never after. What `held` has
        // beyond that is for the events, which live until they are committed.
        let reserving = Instant::now();
        let reserved = match self.reserve_ingest(bytes as u64, held.as_mut()) {
            Ok((b, waited)) => {
                // A wait for ingest memory is throttling too.
                if waited {
                    throttled += reserving.elapsed();
                }
                b
            }
            Err(e) => {
                if let Some(k) = &key {
                    self.dedup.lock().abort(tenant, k);
                }
                return Err(e);
            }
        };
        let committed = self.commit(rtype, &payload, events, bytes, key.as_ref(), now_ms);
        drop(held);
        if committed.is_err() {
            self.ingest.release(reserved);
        }
        let (appended, active, meta, publish) = match committed {
            Ok(v) => v,
            Err(e) => {
                if let Some(k) = &key {
                    self.dedup.lock().abort(tenant, k);
                }
                return Err(e);
            }
        };
        if let Some(m) = meta {
            self.dedup.lock().complete(tenant, m);
        }
        self.counters.batches.fetch_add(1, Ordering::Relaxed);
        self.counters.events.fetch_add(n as u64, Ordering::Relaxed);
        if self.active_over_threshold(&active) {
            self.request_flush();
        }
        Ok(WriteReceipt {
            commit_seq: appended.seq,
            accepted: n,
            level,
            duplicate: false,
            timings: WriteTimings {
                throttled,
                encode,
                wal_write: appended.write,
                durable_wait: appended.durable_wait,
                publish,
            },
        })
    }

    /// WAL append + memtable insert under the shared write gate.
    fn commit(
        &self,
        rtype: RecordType,
        payload: &[u8],
        events: Vec<Event>,
        bytes: usize,
        key: Option<&IdempotencyKey>,
        now_ms: i64,
    ) -> Result<(
        stratadb_wal::Appended,
        Arc<Memtable>,
        Option<BatchMeta>,
        Duration,
    )> {
        let _gate = self.write_gate.read();
        let appended = self
            .wal
            .append_timed(rtype, payload)
            .inspect_err(|e| self.fail(e))?;
        let seq = appended.seq;
        if let Err(e) = failpoint::hit("engine::after_wal_commit") {
            let e = Error::indeterminate(e.to_string());
            self.fail(&e);
            return Err(e);
        }
        let meta = key.map(|k| BatchMeta {
            key: k.key().to_owned(),
            digest: *k.digest(),
            commit_seq: seq,
            accepted: events.len() as u32,
            committed_ms: now_ms,
        });
        let inserting = Instant::now();
        let active = Arc::clone(&self.state.lock().active);
        if let Err(e) = active.insert_sized(seq, events, bytes, meta.clone()) {
            // The record is durable but not in memory: fail stop; recovery
            // replays it.
            let e =
                Error::indeterminate(format!("memtable insert failed after the WAL append: {e}"));
            self.fail(&e);
            return Err(e);
        }
        let publish = inserting.elapsed();
        self.stage_memtable.observe_duration(publish);
        Ok((appended, active, meta, publish))
    }

    /// Freeze the active memtable if non-empty.
    fn freeze_active(&self) -> Result<()> {
        let _gate = self.write_gate.write();
        // Re-check under the gate: a write that failed after its WAL append
        // marks the engine failed before releasing the gate.
        self.check_healthy()?;
        let mut st = self.state.lock();
        if st.active.is_empty() {
            return Ok(());
        }
        let through = self.wal.last_seq();
        // O(1): swap in an empty memtable; queries and flush read the old
        // one concurrently (spec STRATA-ARCH-02-014).
        let old = std::mem::replace(&mut st.active, Arc::new(Memtable::new()));
        st.frozen
            .push_back(Arc::new(FrozenMemtable::new(old, through)));
        self.publish(&st);
        drop(st);
        failpoint::hit("flush::after_freeze")
    }

    /// The manifest lock for foreground work. While waiting, a throttled
    /// rewrite holding the lock stops pacing (ADR-0059), so foreground work
    /// waits no longer than for an unthrottled rewrite.
    fn manifest_foreground(&self) -> parking_lot::MutexGuard<'_, Manifest> {
        self.foreground_waiting.fetch_add(1, Ordering::AcqRel);
        let g = self.manifest.lock();
        self.foreground_waiting.fetch_sub(1, Ordering::AcqRel);
        g
    }

    fn flush(&self) -> Result<FlushReport> {
        self.check_healthy()?;
        let started = Instant::now();
        let mut man = self.manifest_foreground();
        self.freeze_active()?;
        let mut report = FlushReport {
            flushed_through_seq: man.flushed_through_seq,
            ..FlushReport::default()
        };
        loop {
            let Some(frozen) = self.state.lock().frozen.front().cloned() else {
                break;
            };
            match self.flush_one(&mut man, &frozen, &mut report) {
                Ok(()) => {}
                Err(e) => {
                    self.counters.flush_failures.fetch_add(1, Ordering::Relaxed);
                    return Err(e);
                }
            }
        }
        if report.memtables_flushed > 0 {
            self.counters.flushes.fetch_add(1, Ordering::Relaxed);
            self.flush_seconds.observe_duration(started.elapsed());
        }
        Ok(report)
    }

    fn flush_one(
        &self,
        man: &mut Manifest,
        frozen: &Arc<FrozenMemtable>,
        report: &mut FlushReport,
    ) -> Result<()> {
        let tenants = frozen.tenants();
        let mut next_id = man.next_segment_id;
        let mut written: Vec<PathBuf> = Vec::new();
        let mut handles = Vec::new();
        let created_ms = time::now_unix_millis();
        let result = (|| -> Result<()> {
            for tenant in &tenants {
                // One tenant at a time. The rows stay in the memtable's
                // chunks; the writer borrows them.
                let Some(view) = frozen.view(tenant) else {
                    continue;
                };
                let mut rows = view.row_refs()?;
                let id = next_id;
                next_id += 1;
                let tdir = tenant_dir(&self.dir, tenant);
                fsutil::create_dir_durable(&tdir)?;
                let path = segment_path(&self.dir, tenant, id);
                written.push(path.clone());
                let metas = frozen.metas.get(tenant).map_or(&[][..], Vec::as_slice);
                let load = stratadb_segment::index_memory::IndexLoad::of_rows(&rows);
                let _index_memory =
                    self.hold_background_memory(load.memory_bytes(&self.opts.index_kinds()));
                let extensions = self.segment_extensions(&rows, metas);
                let ws = stratadb_segment::write_segment_io(
                    &*self.opts.io_engine(),
                    &path,
                    id,
                    tenant,
                    &mut rows,
                    created_ms,
                    extensions,
                    &self.segment_write_options(),
                    self.keys.as_deref(),
                )?;
                // Unthrottled: a device write-bandwidth sample.
                self.merge.observe_write(ws.file_bytes, ws.io_time);
                let f = &ws.footer;
                let entry = SegmentEntry {
                    id,
                    tenant: tenant.clone(),
                    segment_format_version: stratadb_segment::FORMAT_VERSION,
                    min_schema_version: f.min_schema_version,
                    max_schema_version: f.max_schema_version,
                    min_event_time: f.min_event_time,
                    max_event_time: f.max_event_time,
                    min_seq: f.min_seq,
                    max_seq: f.max_seq,
                    row_count: f.row_count,
                    file_bytes: ws.file_bytes,
                    footer_crc: ws.footer_crc,
                    created_ms,
                    state: SegmentState::Committed,
                    lineage: Vec::new(),
                };
                // Read back from disk before publishing (catches write-path corruption).
                let handle = open_segment(
                    &self.dir,
                    &entry,
                    true,
                    self.keys.as_deref(),
                    &self.opts.io_engine(),
                )?
                .tracked(self.opts.cache_memory.as_ref(), self.column_cache.as_ref());
                report.bytes_written += ws.file_bytes;
                handles.push(Arc::new(handle));
            }
            failpoint::hit("flush::after_segment_write")
        })();
        if let Err(e) = result {
            for p in &written {
                if let Err(re) = fsutil::remove_if_exists(p) {
                    tracing::warn!(error = %re, file = %p.display(), "could not remove unpublished segment");
                }
            }
            tracing::error!(error = %e, "flush failed before manifest commit; will retry");
            return Err(e);
        }

        let mut next = man.clone();
        next.version += 1;
        next.next_segment_id = next_id;
        next.flushed_through_seq = frozen.through_seq;
        next.segments
            .extend(handles.iter().map(|h| h.entry.clone()));
        if let Err(e) = next.commit_with(&self.dir, self.keys.as_deref(), &*self.opts.io_engine()) {
            // The manifest may or may not be durable now: fail stop.
            let e = Error::indeterminate(format!("manifest commit failed: {e}"));
            self.fail(&e);
            return Err(e);
        }
        *man = next;
        if let Err(e) = failpoint::hit("flush::after_manifest_commit") {
            let e = Error::indeterminate(e.to_string());
            self.fail(&e);
            return Err(e);
        }

        {
            let mut st = self.state.lock();
            match st.frozen.front() {
                Some(f) if Arc::ptr_eq(f, frozen) => {
                    st.frozen.pop_front();
                    self.ingest.release(frozen.bytes as u64);
                }
                _ => {
                    return Err(Error::internal(
                        "frozen memtable queue changed during flush",
                    ))
                }
            }
            st.add_segments(handles.iter().cloned());
            self.publish(&st);
        }
        self.stall_cv.notify_all();
        report.memtables_flushed += 1;
        report.segments_written += handles.len();
        report.rows_flushed += frozen.rows;
        report.flushed_through_seq = frozen.through_seq;

        match self.wal.reclaim_through(frozen.through_seq) {
            Ok(n) => report.wal_segments_reclaimed += n,
            // Reclamation failure wastes disk but loses nothing; retried next flush.
            Err(e) => tracing::warn!(error = %e, "WAL reclamation failed"),
        }
        Ok(())
    }

    /// Publish the read view of `st` (called with the state lock held after
    /// every change to segments or memtables).
    fn publish(&self, st: &State) {
        self.view.store(Arc::new(st.read_view()));
    }

    fn snapshot(&self, tenant: &TenantId) -> Snapshot {
        // One atomic load; no state lock (spec STRATA-SYS-17-001).
        let view = self.view.load();
        let segments = view.by_tenant.get(tenant).cloned().unwrap_or_default();
        // O(chunks): views copy chunk pointers and a published count.
        let memory = view
            .frozen
            .iter()
            .filter_map(|f| f.view(tenant))
            .chain(view.active.view(tenant))
            .collect();
        drop(view);
        let pin = self.pins.register(tenant, Arc::clone(&segments));
        Snapshot {
            tenant: tenant.clone(),
            segments,
            pin,
            memory,
            built: None,
        }
    }

    fn snapshots(&self) -> SnapshotReport {
        let (obsolete_ids, obsolete_bytes, obsolete_segments): (HashMap<u64, u64>, u64, usize) = {
            let st = self.state.lock();
            let ids: HashMap<u64, u64> = st
                .obsolete
                .iter()
                .map(|(h, _)| (h.entry.id, h.entry.file_bytes))
                .collect();
            let bytes = ids.values().sum();
            let n = ids.len();
            (ids, bytes, n)
        };
        let mut open: Vec<SnapshotInfo> = self
            .pins
            .live()
            .into_iter()
            .map(|p| {
                let pinned: Vec<u64> = p
                    .segments
                    .iter()
                    .filter_map(|s| obsolete_ids.get(&s.entry.id).copied())
                    .collect();
                SnapshotInfo {
                    id: p.id,
                    tenant: p.tenant.as_str().to_owned(),
                    created_unix_ms: p.created_unix_ms,
                    age_ms: u64::try_from(p.created.elapsed().as_millis()).unwrap_or(u64::MAX),
                    holder: p.holder.get().cloned(),
                    segments: p.segments.len(),
                    obsolete_segments_pinned: pinned.len(),
                    obsolete_bytes_pinned: pinned.iter().sum(),
                }
            })
            .collect();
        open.sort_by_key(|s| std::cmp::Reverse(s.age_ms));
        let (_, total) = self.disk_space();
        let ratio = if total == 0 || total == u64::MAX {
            0.0
        } else {
            obsolete_bytes as f64 / total as f64
        };
        SnapshotReport {
            open,
            obsolete_segments,
            obsolete_bytes,
            disk_total_bytes: total,
            obsolete_ratio: ratio,
            warn: ratio > RETAINED_WARN_RATIO,
        }
    }

    fn stats(&self) -> EngineStats {
        let wal_metrics = self.wal.metrics();
        let (active_rows, active_bytes, frozen, segs) = {
            let st = self.state.lock();
            (
                st.active.rows(),
                st.active.bytes(),
                st.frozen.len(),
                st.all_segments(),
            )
        };
        // Never wait for the manifest lock here (a throttled rewrite may
        // hold it for long): refresh the cached values when it is free.
        if let Some(m) = self.manifest.try_lock() {
            self.seen_manifest_version
                .store(m.version, Ordering::Relaxed);
            self.seen_flushed_through
                .store(m.flushed_through_seq, Ordering::Relaxed);
        }
        let (manifest_version, flushed_through_seq) = (
            self.seen_manifest_version.load(Ordering::Relaxed),
            self.seen_flushed_through.load(Ordering::Relaxed),
        );
        let c = &self.counters;
        // Take the dedup lock once: parking_lot mutexes are not reentrant, and
        // two `lock()` temporaries in one expression would deadlock.
        let (idempotency_keys, idempotency_evictions) = {
            let d = self.dedup.lock();
            (d.len(), d.evictions)
        };
        EngineStats {
            active_rows,
            active_bytes,
            frozen_memtables: frozen,
            segments: segs.len(),
            segment_bytes: segs.iter().map(|s| s.entry.file_bytes).sum(),
            segment_rows: segs.iter().map(|s| s.entry.row_count).sum(),
            manifest_version,
            flushed_through_seq,
            wal: self.wal.stats(),
            failed: self.failed.lock().clone(),
            batches_written: c.batches.load(Ordering::Relaxed),
            events_written: c.events.load(Ordering::Relaxed),
            flushes: c.flushes.load(Ordering::Relaxed),
            flush_failures: c.flush_failures.load(Ordering::Relaxed),
            write_stalls: c.stalls.load(Ordering::Relaxed),
            write_rejections: c.rejections.load(Ordering::Relaxed),
            idempotency_keys,
            idempotency_evictions,
            obsolete_segments: self.state.lock().obsolete.len(),
            compactions: c.compactions.load(Ordering::Relaxed),
            segments_deleted: c.segments_deleted.load(Ordering::Relaxed),
            retention_rows_deleted: c.retention_rows_deleted.load(Ordering::Relaxed),
            disk_free_bytes: self.disk_space().0,
            disk_total_bytes: self.disk_space().1,
            disk_write_rejections: c.disk_rejections.load(Ordering::Relaxed),
            duplicates_suppressed: c.duplicates.load(Ordering::Relaxed),
            wal_metrics: wal_metrics.clone(),
            flush_seconds: self.flush_seconds.snapshot(),
            insert_stages: vec![
                ("admission", self.stage_admission.snapshot()),
                ("wal_encode", self.stage_encode.snapshot()),
                ("wal_append", wal_metrics.append_seconds),
                ("group_commit_wait", wal_metrics.commit_wait_seconds),
                ("memtable_insert", self.stage_memtable.snapshot()),
            ],
            column_cache: self.column_cache.as_ref().map(|c| c.stats()),
            merge_throttle: self.merge.stats(),
            maintenance: crate::budget::MaintenanceStats::new(&self.budget, &self.maintenance),
        }
    }
}

fn background_loop(s: &Shared) {
    let tick =
        (s.opts.memtable_max_age / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
    let mut last_retention = Instant::now();
    let mut backoff = Duration::ZERO;
    let me = stratadb_common::threads::register(stratadb_common::threads::Role::Maint);
    loop {
        me.update_cpu();
        let flush_requested = {
            let mut g = s.bg.lock();
            if !g.shutdown && !g.flush_requested {
                s.bg_cv.wait_for(&mut g, tick.max(backoff));
            }
            if g.shutdown {
                return;
            }
            std::mem::take(&mut g.flush_requested)
        };
        if s.failed.lock().is_some() {
            continue;
        }
        flush_if_needed(s, flush_requested, &mut backoff);
        // Maintenance runs after flushing so ingestion keeps priority. While a
        // flush is due, a rewrite is not paced and compaction ends after the
        // merge group in progress, so a flush waits for one rewrite at most.
        if s.opts.compaction.enabled {
            if let Err(e) = s.compact() {
                tracing::error!(error = %e, "background compaction failed");
            }
        } else if let Err(e) = s.reclaim_obsolete_now() {
            tracing::warn!(error = %e, "obsolete segment reclamation failed");
        }
        if last_retention.elapsed() >= s.opts.retention_interval {
            // A flush that became due during the compaction goes first.
            let requested = std::mem::take(&mut s.bg.lock().flush_requested);
            flush_if_needed(s, requested, &mut backoff);
            match s.enforce_retention(time::now_unix_millis()) {
                // Go on after the flush that is due, not in a minute.
                Ok(r) if r.paused => continue,
                Ok(_) => {}
                Err(e) => tracing::error!(error = %e, "background retention failed"),
            }
            last_retention = Instant::now();
        }
    }
}

/// Flush on the background thread when asked to or when a memtable needs it.
fn flush_if_needed(s: &Shared, requested: bool, backoff: &mut Duration) {
    if !requested && !s.memtables_need_flush() {
        return;
    }
    match s.flush() {
        Ok(_) => *backoff = Duration::ZERO,
        Err(e) => {
            *backoff = (*backoff * 2).clamp(Duration::from_millis(50), Duration::from_secs(5));
            tracing::error!(error = %e, retry_in_ms = backoff.as_millis() as u64, "background flush failed");
        }
    }
}

/// `Async` durability: fsync the WAL every `async_sync_interval`. A thread
/// of its own, because flushes and rewrites keep the maintenance thread busy
/// for longer than the interval that bounds what a power loss can take. It
/// takes no engine lock while syncing (only the WAL's own).
fn wal_sync_loop(s: &Shared) {
    let every = s.opts.async_sync_interval.max(Duration::from_millis(10));
    let me = stratadb_common::threads::register(stratadb_common::threads::Role::Maint);
    let mut last_sync = Instant::now();
    loop {
        me.update_cpu();
        {
            let mut g = s.bg.lock();
            // Flush requests signal the same condition variable: wait on.
            while !g.shutdown {
                let left = every.saturating_sub(last_sync.elapsed());
                if left.is_zero() {
                    break;
                }
                s.bg_cv.wait_for(&mut g, left);
            }
            if g.shutdown {
                return;
            }
        }
        last_sync = Instant::now();
        if s.failed.lock().is_none() {
            if let Err(e) = s.wal.sync() {
                s.fail(&e);
            }
        }
    }
}

#[cfg(test)]
mod lock_tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures
    use super::*;

    /// The duplicated descriptor stands for the one a child process has
    /// between `fork` and `exec`. It must not keep the directory locked.
    #[test]
    fn the_lock_ends_with_its_owner_while_a_child_still_shares_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        let e = Engine::open(o.clone()).unwrap();
        let inherited = e.shared.lock_file.0.try_clone().unwrap();
        assert!(acquire_lock(dir.path()).is_err());
        e.close().unwrap();

        let e = Engine::open(o).unwrap();
        // The child's copy belongs to the first lock, not to this one.
        drop(inherited);
        let err = acquire_lock_read_only(dir.path()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unavailable);
        e.close().unwrap();
    }
}
