//! StrataDB single-node storage engine (spec §7–§10, epics C and D).
//!
//! See [`engine`] for the write path, flush protocol, and failure policy.

pub mod colcache;
pub mod engine;
pub mod idempotency;
pub mod manifest;
pub mod memtable;
pub mod scan;
pub mod throttle;

pub use engine::{
    acquire_lock, acquire_lock_read_only, check_backup_destination, plaintext_files,
    read_backup_manifest, restore_backup, verify_backup, BackupManifest, BackupReport, CommitLevel,
    CompactionOptions, CompactionReport, Engine, EngineOptions, EngineStats, FlushReport,
    IndexCheck, IndexRebuildReport, OfflineSegments, OpenReport, RestoreReport, RetentionReport,
    SegmentHandle, SegmentIndexes, Snapshot, SnapshotIdentity, TenantUsage, UpgradeReport,
    WriteReceipt, WriteTimings, ENCRYPTED_TAIL,
};
pub use idempotency::IdempotencyKey;
pub use manifest::{Manifest, RetentionPolicy, SegmentEntry};
pub use memtable::{Chunk, MemView};
pub use scan::{ColumnBatch, ColumnRequest, IndexField, MemChunk, Pruned, Pruning, ScanSource};
/// Segment format version this build writes.
pub use stratadb_segment::FORMAT_VERSION as SEGMENT_FORMAT_VERSION;
/// WAL format versions this build writes (`WalOptions::format_version`).
pub use stratadb_wal::format::{
    FORMAT_VERSION as WAL_FORMAT_VERSION, MIN_WRITE_VERSION as WAL_MIN_WRITE_VERSION,
};
pub use stratadb_wal::{Durability, RecoveryPolicy, WalMetrics, WalOptions};
