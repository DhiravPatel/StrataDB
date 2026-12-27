//! StrataDB single-node storage engine (spec §7–§10, epics C and D).
//!
//! See [`engine`] for the write path, flush protocol, and failure policy.

pub mod budget;
pub mod colcache;
pub mod engine;
pub mod idempotency;
pub mod manifest;
pub mod memtable;
pub mod scan;
pub mod spill;
pub mod throttle;

pub use engine::{
    acquire_lock, acquire_lock_read_only, check_backup, check_backup_destination, files_by_key,
    plaintext_files, read_backup_manifest, remove_unused_data_keys, restore_backup,
    rotate_data_keys, rotate_key_encryption_key, verify_backup, BackupCheck, BackupManifest,
    BackupReport, CommitLevel, CompactionOptions, CompactionReport, DirLock, Engine, EngineOptions,
    EngineStats, FileKey, FlushReport, IndexCheck, IndexRebuildReport, IngestBudget,
    KeyRewriteReport, KeyedFile, OfflineSegments, OpenReport, OpenSteps, PartInfo, RemovedKeys,
    RestoreReport, RetentionReport, RotatedKeyring, SegmentHandle, SegmentIndexes, Shortage,
    Snapshot, SnapshotIdentity, TenantUsage, UpgradeReport, WriteReceipt, WriteTimings,
    ENCRYPTED_TAIL, PLAINTEXT_TAIL,
};
pub use idempotency::IdempotencyKey;
pub use manifest::{Manifest, RetentionPolicy, SegmentEntry};
pub use memtable::{Chunk, MemView};
pub use scan::{ColumnBatch, ColumnRequest, IndexField, MemChunk, Pruned, Pruning, ScanSource};
pub use spill::{SpillArea, SpillStats};
/// Segment format version this build writes, and the oldest one it reads.
pub use stratadb_segment::{
    FORMAT_VERSION as SEGMENT_FORMAT_VERSION, MIN_READ_VERSION as SEGMENT_MIN_READ_VERSION,
};
/// WAL format versions this build writes (`WalOptions::format_version`), and
/// the oldest one it reads.
pub use stratadb_wal::format::{
    FORMAT_VERSION as WAL_FORMAT_VERSION, MIN_READ_VERSION as WAL_MIN_READ_VERSION,
    MIN_WRITE_VERSION as WAL_MIN_WRITE_VERSION,
};
pub use stratadb_wal::{Durability, RecoveryPolicy, WalMetrics, WalOptions};
