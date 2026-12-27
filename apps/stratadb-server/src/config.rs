//! Server configuration file (spec §22.2, §29.4).
//!
//! Precedence: command-line flag > environment variable (`STRATADB_*`) >
//! TOML file > built-in default. Unknown keys are rejected (a typo must not
//! silently fall back to a default). The file contains no secrets; TLS keys
//! and API tokens are referenced by path / stored separately.
//!
//! ```toml
//! config_version = 1
//! data_dir = "/var/lib/stratadb"
//! listen = "127.0.0.1:7070"
//! durability = "group_commit"          # async | sync | group_commit
//!
//! [tls]                                # optional; required for non-loopback listen
//! cert = "/etc/stratadb/tls/cert.pem"
//! key = "/etc/stratadb/tls/key.pem"
//!
//! [limits]
//! max_body_bytes = 8388608
//! max_decompressed_bytes = 33554432
//! max_concurrent_ingest = 32
//! max_concurrent_queries = 16
//! max_query_timeout_ms = 60000
//! max_query_rows = 100000
//! spill_max_bytes_per_query = 0   # temporary disk space of a GROUP BY or ORDER BY over its memory limit; 0 = off (ADR-0066)
//! spill_max_bytes_total = 0       # of all queries together (default: 4 x the above)
//! scan_threads = 8          # shared scan worker pool (default: effective CPUs)
//! net_threads = 8           # async network runtime (default: effective CPUs)
//! blocking_threads = 24     # blocking request workers (default: rest of the budget)
//! max_connections = 10000
//! max_connections_per_client = 2500   # default: a quarter of max_connections
//! head_timeout_ms = 75000
//! keep_alive_timeout_ms = 75000
//! body_timeout_ms = 120000
//! write_stall_timeout_ms = 30000
//! # net + scan + blocking + 7 must not exceed 2 x effective CPUs + 32
//!
//! [storage]
//! memtable_max_bytes = 67108864
//! max_open_files = 4096     # segment file descriptor budget (default: 50% of RLIMIT_NOFILE)
//! group_commit_max_delay_ms = 2   # upper bound of the adaptive group-commit wait
//! group_commit_adaptive = true    # false: always wait the full delay
//! wal_segment_max_bytes = 67108864
//! disk_reserve_bytes = 536870912
//! disk_reserve_ratio = 0.02
//! old_segments_lifetime_s = 480        # keep replaced segments this long after their last reader
//! default_retention_days = 30          # omit to keep data indefinitely
//! idempotency_window_s = 86400         # how long an Idempotency-Key is remembered
//! idempotency_max_keys = 100000        # of all tenants, shared fairly (ADR-0073)
//! bloom_attribute_keys = ["request_id", "user_id", "session_id", "correlation_id"]
//! ngram_index = true                   # trigram filters on body for LIKE/ILIKE
//! ngram_attribute_keys = []            # string attributes to index the same way
//! column_stats = true                  # per-segment min/max/presence: pruning, top-k (ADR-0048)
//! column_sketches = true               # per-segment NDV/common values/histograms: estimates (ADR-0049)
//! merge_max_write_bytes_per_sec = 104857600  # compaction write limit; 0 = unlimited; default 50% of measured device bandwidth (ADR-0059)
//! merge_max_read_bytes_per_sec = 0     # average read budget of compaction and retention; 0 = unlimited (ADR-0071)
//! merge_max_cpu_percent = 0            # their average CPU budget in percent of one CPU; 0 = unlimited (ADR-0071)
//!
//! [workload]                           # query classes and admission (spec VIII.11)
//! interactive_slots = 16    # default: limits.max_concurrent_queries
//! normal_slots = 12         # default: 3/4 of it
//! batch_slots = 4           # default: 1/4 of it (the AIMD controller adapts it)
//! queue_max = 64            # queries waiting for a slot
//! queue_timeout_ms = 5000
//! interactive_ms = 100      # estimated CPU below this: interactive
//! batch_ms = 10000          # estimated CPU at or above this: batch
//! latency_target_ms = 250   # interactive p95 target of the controller
//! tenant_classes = { reports = "batch" }
//!
//! [backup]
//! dir = "/var/backups/stratadb"        # enables POST /api/v1/admin/backup
//!
//! [security]
//! insecure_allow_remote_without_tls = false
//! trusted_proxies = ["10.0.0.5", "10.1.0.0/16"]   # their X-Forwarded-For is believed
//! auth_failures_per_client_per_sec = 10
//! auth_failures_per_sec = 50
//!
//! [encryption]
//! key_file = "/etc/stratadb/kek.hex"    # enables encryption at rest (ADR-0024)
//!
//! [audit]                              # rotation of the audit log (ADR-0069)
//! rotate_bytes = 67108864              # start a new file at this size; 0 = never by size
//! rotate_days = 30                     # and when the file is this old (default: never by age)
//! keep_files = 100                     # rotated files kept (default: all)
//! keep_days = 365                      # remove rotated files older than this (default: never)
//! ```

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use stratadb_common::{Error, Result};
use stratadb_storage::{idempotency, Durability, EngineOptions};

use crate::ServerConfig;

pub const CONFIG_VERSION: u32 = 1;

/// Largest temporary disk space that can be configured.
const MAX_SPILL_BYTES: u64 = 16 << 40;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub config_version: Option<u32>,
    pub data_dir: Option<PathBuf>,
    pub listen: Option<SocketAddr>,
    pub durability: Option<String>,
    pub tls: Option<TlsSection>,
    #[serde(default)]
    pub limits: LimitsSection,
    #[serde(default)]
    pub storage: StorageSection,
    #[serde(default)]
    pub backup: BackupSection,
    #[serde(default)]
    pub security: SecuritySection,
    #[serde(default)]
    pub quotas: QuotasSection,
    #[serde(default)]
    pub encryption: EncryptionSection,
    #[serde(default)]
    pub observability: ObservabilitySection,
    #[serde(default)]
    pub memory: MemorySection,
    #[serde(default)]
    pub workload: WorkloadSection,
    #[serde(default)]
    pub audit: AuditSection,
}

/// `[audit]` — rotation of the audit log (ADR-0069).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditSection {
    /// Start a new file at this size (0 = never by size, or >= 1 MiB;
    /// default 64 MiB).
    pub rotate_bytes: Option<u64>,
    /// Start a new file when the first record is this old (days, 1..=3650;
    /// default: never by age).
    pub rotate_days: Option<u64>,
    /// Rotated files kept (1..=1000000; default: all).
    pub keep_files: Option<usize>,
    /// Remove a rotated file when its last record is this old (days,
    /// 1..=3650; default: never).
    pub keep_days: Option<u64>,
}

impl AuditSection {
    fn rotation(&self) -> Result<crate::audit::Rotation> {
        let days = |name: &str, v: Option<u64>| match v {
            Some(d) if !(1..=3650).contains(&d) => Err(Error::invalid_input(format!(
                "audit.{name} must be within 1..=3650"
            ))),
            v => Ok(v.map(|d| Duration::from_secs(d * 86_400))),
        };
        if self.rotate_bytes.is_some_and(|n| n != 0 && n < 1 << 20) {
            return Err(Error::invalid_input(
                "audit.rotate_bytes must be 0 or at least 1048576",
            ));
        }
        if self
            .keep_files
            .is_some_and(|n| !(1..=1_000_000).contains(&n))
        {
            return Err(Error::invalid_input(
                "audit.keep_files must be within 1..=1000000",
            ));
        }
        let d = crate::audit::Rotation::default();
        Ok(crate::audit::Rotation {
            max_bytes: self
                .rotate_bytes
                .map_or(d.max_bytes, |n| (n > 0).then_some(n)),
            max_age: days("rotate_days", self.rotate_days)?,
            keep_files: self.keep_files,
            keep_age: days("keep_days", self.keep_days)?,
        })
    }
}

/// `[workload]` — query classes, slots and admission (spec VIII.11).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadSection {
    /// Slots per class, each also bounded by `limits.max_concurrent_queries`
    /// (defaults: all of it, 3/4 of it, 1/4 of it).
    pub interactive_slots: Option<usize>,
    pub normal_slots: Option<usize>,
    pub batch_slots: Option<usize>,
    /// The AIMD controller never takes batch slots below this (default 1).
    pub batch_slots_min: Option<usize>,
    /// Queries waiting for a slot, all classes (default 64).
    pub queue_max: Option<usize>,
    /// Longest wait for a slot (default 5000; also bounded by the query
    /// timeout).
    pub queue_timeout_ms: Option<u64>,
    /// Estimated CPU below this is `interactive` (default 100).
    pub interactive_ms: Option<f64>,
    /// Estimated CPU at or above this is `batch` (default 10000).
    pub batch_ms: Option<f64>,
    /// Interactive p95 target of the batch-slot controller (default 250).
    pub latency_target_ms: Option<u64>,
    /// Controller interval (default 1000).
    pub controller_interval_ms: Option<u64>,
    /// Fair-queue aging interval (default 500).
    pub aging_ms: Option<u64>,
    /// Free query-pool memory needed to admit a query (default 1 MiB).
    pub memory_floor_bytes: Option<u64>,
    /// Operator-assigned class per tenant (`interactive`, `normal`, `batch`).
    #[serde(default)]
    pub tenant_classes: std::collections::BTreeMap<String, String>,
}

/// `[memory]` — budget and regions (spec VIII.5.2, `memory.*` settings).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySection {
    /// Absolute process budget (bytes, >= 256 MiB); overrides the ratio.
    pub max_server_memory_bytes: Option<u64>,
    /// Budget as a share of the cgroup limit or physical memory (0.1..=0.95;
    /// default 0.80).
    pub max_server_memory_ratio: Option<f64>,
    /// Memtables (0.01..=0.5; default 0.10).
    pub ingest_memory_ratio: Option<f64>,
    /// Caches (0..=0.8; default 0.30).
    pub cache_memory_ratio: Option<f64>,
    /// Compaction and retention rewrites (0.01..=0.5; default 0.10).
    pub merge_memory_ratio: Option<f64>,
    /// Per-query limit (>= 64 MiB; default min(10 GiB, query pool)).
    pub max_query_memory_bytes: Option<u64>,
    /// Wait for memory before failing a query (0..=600000; default 0).
    pub memory_wait_timeout_ms: Option<u64>,
    /// Warn when untracked resident memory exceeds this share of RSS
    /// (0.01..=1; default 0.10).
    pub untracked_warn_ratio: Option<f64>,
    /// Share of the cache region the evictable caches keep under memory
    /// pressure (0..=1; default 0.25). The rest is lent to queries, ingest
    /// and merges when they need it (ADR-0058).
    pub cache_min_ratio: Option<f64>,
    /// Shrink caches to their minimum when the cgroup's memory use reaches
    /// this share of `memory.high` (or `memory.max`) (0.5..=0.99; default
    /// 0.90).
    pub memory_pressure_watermark: Option<f64>,
}

/// `[observability]` — `system.query_log` (spec `obs.query_log*`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservabilitySection {
    /// Record every query in `system.query_log` (default true).
    pub query_log: Option<bool>,
    /// Buffering before entries are written (ms, 10..=600000; default 7500).
    pub query_log_flush_ms: Option<u64>,
    /// Retention of query log entries (days, 1..=3650; default 7).
    pub query_log_retention_days: Option<u64>,
    /// Entries buffered at most before new ones are dropped (1..=1000000;
    /// default 10000).
    pub query_log_queue: Option<usize>,
}

/// `[encryption]` — encryption at rest (ADR-0024).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncryptionSection {
    /// File holding the 256-bit key-encryption key as 64 hex characters
    /// (mode 0600; create with `strata keys generate`).
    pub key_file: Option<PathBuf>,
}

/// `[quotas]` defaults plus `[quotas.tenants.<id>]` overrides.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotasSection {
    pub default_ingest_events_per_sec: Option<f64>,
    pub default_ingest_burst_events: Option<f64>,
    pub default_storage_bytes: Option<u64>,
    /// Memory each tenant's running queries may hold together.
    pub default_query_memory_bytes: Option<u64>,
    #[serde(default)]
    pub tenants: std::collections::BTreeMap<String, TenantQuotaSection>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantQuotaSection {
    pub ingest_events_per_sec: Option<f64>,
    pub ingest_burst_events: Option<f64>,
    pub storage_bytes: Option<u64>,
    pub query_memory_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsSection {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsSection {
    pub max_body_bytes: Option<usize>,
    pub max_decompressed_bytes: Option<usize>,
    pub max_concurrent_ingest: Option<usize>,
    pub max_concurrent_queries: Option<usize>,
    /// Plan cache bounds (0 disables; defaults 10000 entries, 64 MiB).
    pub plan_cache_entries: Option<usize>,
    pub plan_cache_bytes: Option<usize>,
    /// Per-segment partial aggregate cache (0 disables; default 0; capped
    /// at the cache memory region; ADR-0045).
    pub partial_cache_bytes: Option<usize>,
    /// Whole-query result cache (0 disables; default 0; queries opt in;
    /// capped at the cache memory region; ADR-0046).
    pub result_cache_bytes: Option<usize>,
    /// Temporary disk space a query may use when it outgrows its memory
    /// limit (0 = off, the default; at most 16 TiB; ADR-0066).
    pub spill_max_bytes_per_query: Option<u64>,
    /// The same for all running queries together (default: 4 times the limit
    /// per query; at least that limit).
    pub spill_max_bytes_total: Option<u64>,
    pub max_query_timeout_ms: Option<u64>,
    pub max_query_rows: Option<usize>,
    /// Threads of the shared scan worker pool (1..=256; default: effective
    /// CPUs, i.e. the cgroup quota rounded down and the cpuset applied).
    pub scan_threads: Option<usize>,
    /// Async runtime threads (default: effective CPUs).
    pub net_threads: Option<usize>,
    /// Blocking request workers (default: the rest of the thread budget, up
    /// to one per admitted ingest + query request).
    pub blocking_threads: Option<usize>,
    /// Open client connections (1..=1000000; default 10000; at most a
    /// quarter of the soft RLIMIT_NOFILE).
    pub max_connections: Option<usize>,
    /// Open connections of one client address (IPv6: /64 network) beyond
    /// which further ones are closed (1..=1000000; default: a quarter of
    /// `max_connections`). Not for loopback and `security.trusted_proxies`.
    pub max_connections_per_client: Option<usize>,
    /// Longest wait for a complete request head (1000..=3600000 ms; default
    /// 75000).
    pub head_timeout_ms: Option<u64>,
    /// How long an idle keep-alive connection stays open (1000..=3600000
    /// ms; default 75000).
    pub keep_alive_timeout_ms: Option<u64>,
    /// Longest time to receive a request body (1000..=3600000 ms; default
    /// 120000).
    pub body_timeout_ms: Option<u64>,
    /// Longest wait for a client that stopped reading its response
    /// (1000..=3600000 ms; default 30000).
    pub write_stall_timeout_ms: Option<u64>,
    /// Time open requests get to finish after SIGTERM (1..=3600000 ms;
    /// default 30000). Keep it below the service manager's stop timeout.
    pub shutdown_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageSection {
    pub memtable_max_bytes: Option<usize>,
    pub wal_segment_max_bytes: Option<u64>,
    pub disk_reserve_bytes: Option<u64>,
    pub disk_reserve_ratio: Option<f64>,
    /// Seconds an obsolete segment is kept after its last reference
    /// (0..=86400; default 480, spec `old_parts_lifetime`).
    pub old_segments_lifetime_s: Option<u64>,
    /// Decoded column cache bytes (default 0 = off; at most the memory
    /// plan's cache region).
    pub column_cache_bytes: Option<usize>,
    pub default_retention_days: Option<u64>,
    pub bloom_attribute_keys: Option<Vec<String>>,
    pub ngram_index: Option<bool>,
    pub ngram_attribute_keys: Option<Vec<String>>,
    /// Per-segment column statistics (ADR-0048; default true).
    pub column_stats: Option<bool>,
    /// Per-segment value distributions for estimates (ADR-0049; default
    /// true).
    pub column_sketches: Option<bool>,
    /// Open segment file budget (LRU; default 50% of the soft RLIMIT_NOFILE).
    pub max_open_files: Option<usize>,
    /// I/O calls in flight per device (1..=4096; default 128;
    /// STRATA-SYS-04-008).
    pub io_max_inflight_per_device: Option<usize>,
    /// Upper bound of the group-commit wait (ms, 0..=100; default 2).
    pub group_commit_max_delay_ms: Option<u64>,
    /// Adaptive group-commit delay (default true; spec STRATA-SYS-07-004).
    pub group_commit_adaptive: Option<bool>,
    /// WAL format written: 3 (default; columnar payloads) or 2 (readable by
    /// the previous release, for a rollback window after an upgrade).
    pub wal_format_version: Option<u16>,
    /// Write-rate limit of compaction and other background rewrites, bytes
    /// per second (0 = unlimited; default: 50% of the measured device write
    /// bandwidth; at least 1 MiB/s when set; ADR-0059).
    pub merge_max_write_bytes_per_sec: Option<u64>,
    /// Segment bytes compaction and retention read per second on average
    /// (0 = unlimited, the default; at least 1 MiB/s when set; ADR-0071).
    pub merge_max_read_bytes_per_sec: Option<u64>,
    /// CPU time they use on average, in percent of one CPU (0 = unlimited,
    /// the default; at most 100; ADR-0071).
    pub merge_max_cpu_percent: Option<u32>,
    /// Seconds an idempotency key is remembered (60..=604800; default 86400).
    pub idempotency_window_s: Option<u64>,
    /// Idempotency keys remembered for all tenants together
    /// (1000..=5000000; default 100000; ADR-0073).
    pub idempotency_max_keys: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupSection {
    pub dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecuritySection {
    pub insecure_allow_remote_without_tls: Option<bool>,
    /// Addresses and networks (CIDR) of the reverse proxies in front of the
    /// server: `X-Forwarded-For` is believed from them alone, and the
    /// connection limit per client does not apply to them.
    pub trusted_proxies: Option<Vec<String>>,
    /// Failed logins per second and client before 429 (1..=1000000; default
    /// 10).
    pub auth_failures_per_client_per_sec: Option<u32>,
    /// Failed logins per second, of all clients, with an audit record of
    /// their own (1..=1000000; default 50); the rest is counted.
    pub auth_failures_per_sec: Option<u32>,
}

impl FileConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::io(format!("reading config {}", path.display()), e))?;
        let cfg: FileConfig = toml::from_str(&text)
            .map_err(|e| Error::invalid_input(format!("config {}: {e}", path.display())))?;
        match cfg.config_version {
            Some(CONFIG_VERSION) => Ok(cfg),
            Some(v) => Err(Error::FormatVersion {
                what: "config",
                found: v,
                supported: CONFIG_VERSION.to_string(),
            }),
            None => Err(Error::invalid_input(format!(
                "config {}: missing `config_version = {CONFIG_VERSION}`",
                path.display()
            ))),
        }
    }
}

/// Fully resolved settings for `serve`.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    pub durability: Durability,
    pub tls: Option<TlsSection>,
    pub insecure_allow_remote_without_tls: bool,
    pub server: ServerConfig,
    pub engine: EngineOptions,
    /// Scan worker pool size (`None`: one per logical CPU).
    pub scan_threads: Option<usize>,
    /// Thread plan checked against the budget (STRATA-SYS-03-014).
    pub threads: crate::ThreadPlan,
    /// Segment file descriptor budget (`None`: 50% of RLIMIT_NOFILE).
    pub max_open_files: Option<usize>,
    /// I/O calls in flight per device (`None`: 128).
    pub io_max_inflight_per_device: Option<usize>,
    /// `system.query_log`.
    pub query_log: crate::query_log::QueryLogConfig,
    /// Memory budget settings (turned into byte limits at startup, once the
    /// host's memory is known).
    pub memory: crate::memory::MemorySettings,
    /// Rotation of the audit log.
    pub audit: crate::audit::Rotation,
}

/// Values from flags/environment that override the file (None = not given).
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub data_dir: Option<PathBuf>,
    pub listen: Option<SocketAddr>,
    pub durability: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub max_body_bytes: Option<usize>,
    pub backup_dir: Option<PathBuf>,
    pub default_retention_days: Option<u64>,
    pub insecure_allow_remote_without_tls: bool,
    pub key_file: Option<PathBuf>,
}

pub fn parse_durability(s: &str) -> Result<Durability> {
    Ok(match s {
        "async" => Durability::Async,
        "sync" => Durability::Sync,
        "group_commit" => Durability::GroupCommit {
            max_delay: Duration::from_millis(2),
        },
        _ => {
            return Err(Error::invalid_input(format!(
                "unknown durability mode {s:?} (async | sync | group_commit)"
            )))
        }
    })
}

fn positive<T: PartialOrd + Default + Copy + std::fmt::Display>(
    name: &str,
    v: Option<T>,
) -> Result<Option<T>> {
    match v {
        Some(x) if x <= T::default() => Err(Error::invalid_input(format!(
            "{name} must be positive, got {x}"
        ))),
        other => Ok(other),
    }
}

/// Merge file + overrides and validate. Pure: no I/O except checking that
/// referenced TLS files exist.
pub fn resolve(file: &FileConfig, o: &Overrides) -> Result<Resolved> {
    let data_dir = o
        .data_dir
        .clone()
        .or_else(|| file.data_dir.clone())
        .ok_or_else(|| {
            Error::invalid_input(
                "data_dir is required (flag --data-dir, STRATADB_DATA_DIR, or config)",
            )
        })?;
    let listen = o
        .listen
        .or(file.listen)
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 7070)));
    let durability = parse_durability(
        o.durability
            .as_deref()
            .or(file.durability.as_deref())
            .unwrap_or("group_commit"),
    )?;
    let tls = match (&o.tls_cert, &o.tls_key) {
        (Some(c), Some(k)) => Some(TlsSection {
            cert: c.clone(),
            key: k.clone(),
        }),
        (None, None) => file.tls.clone(),
        _ => {
            return Err(Error::invalid_input(
                "--tls-cert and --tls-key must be given together",
            ))
        }
    };
    if let Some(t) = &tls {
        for p in [&t.cert, &t.key] {
            if !p.is_file() {
                return Err(Error::invalid_input(format!(
                    "TLS file {} does not exist",
                    p.display()
                )));
            }
        }
    }
    let insecure = o.insecure_allow_remote_without_tls
        || file
            .security
            .insecure_allow_remote_without_tls
            .unwrap_or(false);
    if !listen.ip().is_loopback() && tls.is_none() && !insecure {
        return Err(Error::invalid_input(
            "refusing to listen on a non-loopback address without TLS; configure [tls] \
             (or set insecure_allow_remote_without_tls, not recommended)",
        ));
    }

    let l = &file.limits;
    let mut server = ServerConfig::default();
    if let Some(v) = positive(
        "limits.max_body_bytes",
        o.max_body_bytes.or(l.max_body_bytes),
    )? {
        server.max_body_bytes = v;
    }
    if let Some(v) = positive("limits.max_decompressed_bytes", l.max_decompressed_bytes)? {
        server.max_decompressed_bytes = v;
    }
    if let Some(v) = positive("limits.max_concurrent_ingest", l.max_concurrent_ingest)? {
        server.max_concurrent_ingest = v;
    }
    if let Some(v) = positive("limits.max_concurrent_queries", l.max_concurrent_queries)? {
        server.max_concurrent_queries = v;
    }
    if let Some(v) = l.plan_cache_entries {
        if v > 1_000_000 {
            return Err(Error::invalid_input(
                "limits.plan_cache_entries must be at most 1000000",
            ));
        }
        server.plan_cache_entries = v;
    }
    if let Some(v) = l.plan_cache_bytes {
        if v > 4 << 30 {
            return Err(Error::invalid_input(
                "limits.plan_cache_bytes must be at most 4 GiB",
            ));
        }
        server.plan_cache_bytes = v;
    }
    if let Some(v) = l.partial_cache_bytes {
        if v > 64 << 30 {
            return Err(Error::invalid_input(
                "limits.partial_cache_bytes must be at most 64 GiB",
            ));
        }
        server.partial_cache_bytes = v;
    }
    if let Some(v) = l.result_cache_bytes {
        if v > 64 << 30 {
            return Err(Error::invalid_input(
                "limits.result_cache_bytes must be at most 64 GiB",
            ));
        }
        server.result_cache_bytes = v;
    }
    let per_query = l.spill_max_bytes_per_query.unwrap_or(0);
    let total = l
        .spill_max_bytes_total
        .unwrap_or(per_query.saturating_mul(4));
    if per_query > MAX_SPILL_BYTES || l.spill_max_bytes_total.is_some_and(|t| t > MAX_SPILL_BYTES) {
        return Err(Error::invalid_input(
            "limits.spill_max_bytes_per_query and limits.spill_max_bytes_total must be at most \
             16 TiB",
        ));
    }
    if total < per_query {
        return Err(Error::invalid_input(
            "limits.spill_max_bytes_total must be at least limits.spill_max_bytes_per_query",
        ));
    }
    server.spill_max_bytes_per_query = per_query;
    server.spill_max_bytes_total = total;
    if let Some(v) = positive("limits.max_query_timeout_ms", l.max_query_timeout_ms)? {
        server.max_query_timeout = Duration::from_millis(v);
    }
    if let Some(v) = positive("limits.max_query_rows", l.max_query_rows)? {
        server.max_query_rows = v;
    }
    if let Some(v) = l.max_connections {
        if !(1..=1_000_000).contains(&v) {
            return Err(Error::invalid_input(
                "limits.max_connections must be within 1..=1000000",
            ));
        }
        server.conn.max_connections = v;
    }
    if let Some(v) = l.max_connections_per_client {
        if !(1..=1_000_000).contains(&v) {
            return Err(Error::invalid_input(
                "limits.max_connections_per_client must be within 1..=1000000",
            ));
        }
        server.conn.max_connections_per_client = Some(v);
    }
    let conn = &mut server.conn;
    for (name, v, to) in [
        ("head", l.head_timeout_ms, &mut conn.head_timeout),
        (
            "keep_alive",
            l.keep_alive_timeout_ms,
            &mut conn.keep_alive_timeout,
        ),
        ("body", l.body_timeout_ms, &mut conn.body_timeout),
        (
            "write_stall",
            l.write_stall_timeout_ms,
            &mut conn.write_stall_timeout,
        ),
    ] {
        if let Some(v) = v {
            if !(1_000..=3_600_000).contains(&v) {
                return Err(Error::invalid_input(format!(
                    "limits.{name}_timeout_ms must be within 1000..=3600000"
                )));
            }
            *to = Duration::from_millis(v);
        }
    }
    let sec = &file.security;
    if let Some(p) = &sec.trusted_proxies {
        conn.trusted_proxies = crate::net::Proxies::parse(p)
            .map_err(|e| Error::invalid_input(format!("security.trusted_proxies: {e}")))?;
    }
    for (name, v, to) in [
        (
            "auth_failures_per_client_per_sec",
            sec.auth_failures_per_client_per_sec,
            &mut server.auth_failures_per_client_per_sec,
        ),
        (
            "auth_failures_per_sec",
            sec.auth_failures_per_sec,
            &mut server.auth_failures_per_sec,
        ),
    ] {
        if let Some(v) = v {
            if !(1..=1_000_000).contains(&v) {
                return Err(Error::invalid_input(format!(
                    "security.{name} must be within 1..=1000000"
                )));
            }
            *to = v;
        }
    }
    if let Some(v) = l.shutdown_timeout_ms {
        if !(1..=3_600_000).contains(&v) {
            return Err(Error::invalid_input(
                "limits.shutdown_timeout_ms must be within 1..=3600000",
            ));
        }
        server.conn.shutdown_timeout = Duration::from_millis(v);
    }
    let scan_threads = positive("limits.scan_threads", l.scan_threads)?;
    let net_threads = positive("limits.net_threads", l.net_threads)?;
    let blocking_threads = positive("limits.blocking_threads", l.blocking_threads)?;
    if let Some(n) = scan_threads {
        if n > stratadb_query::pool::MAX_WORKERS {
            return Err(Error::invalid_input(format!(
                "limits.scan_threads must be at most {}",
                stratadb_query::pool::MAX_WORKERS
            )));
        }
    }
    if server.max_decompressed_bytes < server.max_body_bytes {
        return Err(Error::invalid_input(
            "limits.max_decompressed_bytes must be >= max_body_bytes",
        ));
    }
    server.backup_root = o.backup_dir.clone().or_else(|| file.backup.dir.clone());
    let qs = &file.quotas;
    let rate_ok = |name: &str, v: Option<f64>| -> Result<Option<f64>> {
        match v {
            Some(x) if !(x.is_finite() && x > 0.0) => Err(Error::invalid_input(format!(
                "{name} must be a positive number"
            ))),
            other => Ok(other),
        }
    };
    server.quotas.default = crate::TenantQuota {
        ingest_events_per_sec: rate_ok(
            "quotas.default_ingest_events_per_sec",
            qs.default_ingest_events_per_sec,
        )?,
        ingest_burst_events: rate_ok(
            "quotas.default_ingest_burst_events",
            qs.default_ingest_burst_events,
        )?,
        storage_bytes: positive("quotas.default_storage_bytes", qs.default_storage_bytes)?,
        query_memory_bytes: positive(
            "quotas.default_query_memory_bytes",
            qs.default_query_memory_bytes,
        )?,
    };
    for (t, q) in &qs.tenants {
        stratadb_common::TenantId::new(t.clone())
            .map_err(|e| Error::invalid_input(format!("quotas.tenants.{t}: {e}")))?;
        server.quotas.tenants.insert(
            t.clone(),
            crate::TenantQuota {
                ingest_events_per_sec: rate_ok("ingest_events_per_sec", q.ingest_events_per_sec)?,
                ingest_burst_events: rate_ok("ingest_burst_events", q.ingest_burst_events)?,
                storage_bytes: positive("storage_bytes", q.storage_bytes)?,
                query_memory_bytes: positive("query_memory_bytes", q.query_memory_bytes)?,
            },
        );
    }

    let w = &file.workload;
    let ws = &mut server.workload;
    ws.interactive_slots = positive("workload.interactive_slots", w.interactive_slots)?;
    ws.normal_slots = positive("workload.normal_slots", w.normal_slots)?;
    ws.batch_slots = positive("workload.batch_slots", w.batch_slots)?;
    if let Some(v) = w.batch_slots_min {
        ws.batch_slots_min = v;
    }
    if let Some(v) = w.queue_max {
        ws.queue_max = v;
    }
    if let Some(v) = w.queue_timeout_ms {
        ws.queue_timeout = Duration::from_millis(v);
    }
    if let Some(v) = w.interactive_ms {
        ws.classifier.interactive_ms = v;
    }
    if let Some(v) = w.batch_ms {
        ws.classifier.batch_ms = v;
    }
    if let Some(v) = w.latency_target_ms {
        ws.latency_target = Duration::from_millis(v);
    }
    if let Some(v) = w.controller_interval_ms {
        ws.controller_interval = Duration::from_millis(v);
    }
    if let Some(v) = w.aging_ms {
        ws.aging = Duration::from_millis(v);
    }
    if let Some(v) = w.memory_floor_bytes {
        ws.memory_floor_bytes = v;
    }
    for (t, c) in &w.tenant_classes {
        stratadb_common::TenantId::new(t.clone())
            .map_err(|e| Error::invalid_input(format!("workload.tenant_classes.{t}: {e}")))?;
        let class = stratadb_common::workload::WorkClass::parse(c).ok_or_else(|| {
            Error::invalid_input(format!(
                "workload.tenant_classes.{t}: unknown class {c:?} (interactive, normal, batch)"
            ))
        })?;
        ws.tenant_classes.insert(t.clone(), class);
    }
    ws.validate()?;

    let s = &file.storage;
    let mut engine = EngineOptions::new(&data_dir);
    engine.wal.durability = match durability {
        Durability::GroupCommit { .. } => match s.group_commit_max_delay_ms {
            Some(ms) if ms > 100 => {
                return Err(Error::invalid_input(
                    "storage.group_commit_max_delay_ms must be at most 100",
                ))
            }
            Some(ms) => Durability::GroupCommit {
                max_delay: Duration::from_millis(ms),
            },
            None => durability,
        },
        other => other,
    };
    if let Some(a) = s.group_commit_adaptive {
        engine.wal.adaptive_group_delay = a;
    }
    if let Some(v) = s.wal_format_version {
        use stratadb_storage::{WAL_FORMAT_VERSION, WAL_MIN_WRITE_VERSION};
        if !(WAL_MIN_WRITE_VERSION..=WAL_FORMAT_VERSION).contains(&v) {
            return Err(Error::invalid_input(format!(
                "storage.wal_format_version must be {WAL_MIN_WRITE_VERSION} or {WAL_FORMAT_VERSION}"
            )));
        }
        engine.wal.format_version = v;
    }
    if let Some(k) = o
        .key_file
        .clone()
        .or_else(|| file.encryption.key_file.clone())
    {
        if !k.is_file() {
            return Err(Error::invalid_input(format!(
                "encryption key file {} does not exist",
                k.display()
            )));
        }
        engine.encryption = Some(std::sync::Arc::new(stratadb_crypto::FileKeyProvider::new(
            k,
        )));
    }
    let max_open_files = positive("storage.max_open_files", s.max_open_files)?;
    let io_max_inflight_per_device = s.io_max_inflight_per_device;
    if io_max_inflight_per_device.is_some_and(|n| !(1..=4096).contains(&n)) {
        return Err(Error::invalid_input(
            "storage.io_max_inflight_per_device must be within 1..=4096",
        ));
    }
    if max_open_files.is_some_and(|n| n < 16) {
        return Err(Error::invalid_input(
            "storage.max_open_files must be at least 16",
        ));
    }
    if let Some(v) = positive("storage.memtable_max_bytes", s.memtable_max_bytes)? {
        engine.memtable_max_bytes = v;
    }
    if let Some(v) = positive("storage.wal_segment_max_bytes", s.wal_segment_max_bytes)? {
        engine.wal.segment_max_bytes = v;
    }
    if let Some(v) = s.disk_reserve_bytes {
        engine.disk_reserve_bytes = v;
    }
    if let Some(r) = s.disk_reserve_ratio {
        if !(0.0..=0.5).contains(&r) {
            return Err(Error::invalid_input(
                "storage.disk_reserve_ratio must be within 0.0..=0.5",
            ));
        }
        engine.disk_reserve_ratio = r;
    }
    if let Some(secs) = s.old_segments_lifetime_s {
        if secs > 86_400 {
            return Err(Error::invalid_input(
                "storage.old_segments_lifetime_s must be at most 86400",
            ));
        }
        engine.old_segments_lifetime = Duration::from_secs(secs);
    }
    if let Some(r) = s.merge_max_write_bytes_per_sec {
        crate::validate_merge_rate(Some(r))?;
        engine.merge_max_write_bytes_per_sec = Some(r);
    }
    if let Some(r) = s.merge_max_read_bytes_per_sec {
        if r != 0 && !((1 << 20)..=(1 << 40)).contains(&r) {
            return Err(Error::invalid_input(
                "storage.merge_max_read_bytes_per_sec must be 0 (unlimited) or between 1 MiB/s and 1 TiB/s",
            ));
        }
        engine.merge_max_read_bytes_per_sec = r;
    }
    if let Some(p) = s.merge_max_cpu_percent {
        if p > 100 {
            return Err(Error::invalid_input(
                "storage.merge_max_cpu_percent must be at most 100 (percent of one CPU; 0 = unlimited)",
            ));
        }
        engine.merge_max_cpu_percent = p;
    }
    if let Some(secs) = s.idempotency_window_s {
        if !(60..=idempotency::MAX_WINDOW.as_secs()).contains(&secs) {
            return Err(Error::invalid_input(
                "storage.idempotency_window_s must be within 60..=604800",
            ));
        }
        engine.idempotency_window = Duration::from_secs(secs);
    }
    if let Some(n) = s.idempotency_max_keys {
        if !(1_000..=idempotency::MAX_KEYS).contains(&n) {
            return Err(Error::invalid_input(
                "storage.idempotency_max_keys must be within 1000..=5000000",
            ));
        }
        engine.idempotency_max_keys = n;
    }
    if let Some(b) = s.column_cache_bytes {
        if b > 1 << 40 {
            return Err(Error::invalid_input(
                "storage.column_cache_bytes must be at most 1 TiB",
            ));
        }
        engine.column_cache_bytes = b;
    }
    let days = positive(
        "storage.default_retention_days",
        o.default_retention_days.or(s.default_retention_days),
    )?;
    engine.default_retention = days.map(|d| Duration::from_secs(d.saturating_mul(86_400)));
    if let Some(k) = &s.bloom_attribute_keys {
        if k.iter().any(String::is_empty) {
            return Err(Error::invalid_input(
                "storage.bloom_attribute_keys must not contain empty keys",
            ));
        }
        engine.bloom_attribute_keys = k.clone();
    }
    if let Some(b) = s.ngram_index {
        engine.ngram_enabled = b;
    }
    if let Some(b) = s.column_stats {
        engine.column_stats = b;
    }
    if let Some(b) = s.column_sketches {
        engine.column_sketches = b;
    }
    if let Some(k) = &s.ngram_attribute_keys {
        if k.iter().any(String::is_empty) {
            return Err(Error::invalid_input(
                "storage.ngram_attribute_keys must not contain empty keys",
            ));
        }
        engine.ngram_attribute_keys = k.clone();
    }
    let ob = &file.observability;
    let mut query_log = crate::query_log::QueryLogConfig::default();
    if let Some(b) = ob.query_log {
        query_log.enabled = b;
    }
    if let Some(ms) = ob.query_log_flush_ms {
        if !(10..=600_000).contains(&ms) {
            return Err(Error::invalid_input(
                "observability.query_log_flush_ms must be within 10..=600000",
            ));
        }
        query_log.flush_interval = Duration::from_millis(ms);
    }
    if let Some(d) = ob.query_log_retention_days {
        if !(1..=3650).contains(&d) {
            return Err(Error::invalid_input(
                "observability.query_log_retention_days must be within 1..=3650",
            ));
        }
        query_log.retention = Duration::from_secs(d * 86_400);
    }
    if let Some(n) = ob.query_log_queue {
        if !(1..=1_000_000).contains(&n) {
            return Err(Error::invalid_input(
                "observability.query_log_queue must be within 1..=1000000",
            ));
        }
        query_log.queue = n;
    }
    let m = &file.memory;
    let d = crate::memory::MemorySettings::default();
    let memory = crate::memory::MemorySettings {
        max_server_memory_bytes: m.max_server_memory_bytes,
        max_server_memory_ratio: m
            .max_server_memory_ratio
            .unwrap_or(d.max_server_memory_ratio),
        ingest_ratio: m.ingest_memory_ratio.unwrap_or(d.ingest_ratio),
        cache_ratio: m.cache_memory_ratio.unwrap_or(d.cache_ratio),
        merge_ratio: m.merge_memory_ratio.unwrap_or(d.merge_ratio),
        max_query_memory_bytes: m.max_query_memory_bytes,
        wait_timeout: m
            .memory_wait_timeout_ms
            .map_or(d.wait_timeout, Duration::from_millis),
        untracked_warn_ratio: m.untracked_warn_ratio.unwrap_or(d.untracked_warn_ratio),
        cache_min_ratio: m.cache_min_ratio.unwrap_or(d.cache_min_ratio),
        pressure_watermark: m.memory_pressure_watermark.unwrap_or(d.pressure_watermark),
    };
    memory.validate()?;
    Ok(Resolved {
        audit: file.audit.rotation()?,
        memory,
        query_log,
        data_dir,
        listen,
        durability,
        tls,
        insecure_allow_remote_without_tls: insecure,
        threads: {
            let plan = crate::ThreadPlan::new(
                net_threads,
                scan_threads,
                blocking_threads,
                server.max_concurrent_ingest,
                server.max_concurrent_queries,
            )?;
            server.blocking_threads = plan.blocking;
            plan
        },
        server,
        engine,
        scan_threads,
        max_open_files,
        io_max_inflight_per_device,
    })
}

impl Resolved {
    /// Effective configuration for display (`config show`); contains no secrets.
    pub fn display(&self) -> serde_json::Value {
        serde_json::json!({
            "data_dir": self.data_dir,
            "listen": self.listen.to_string(),
            "durability": format!("{:?}", self.durability),
            "tls": self.tls.as_ref().map(|t| serde_json::json!({"cert": t.cert, "key": t.key})),
            "insecure_allow_remote_without_tls": self.insecure_allow_remote_without_tls,
            "trusted_proxies": self.server.conn.trusted_proxies.to_string(),
            "auth_failures_per_client_per_sec": self.server.auth_failures_per_client_per_sec,
            "auth_failures_per_sec": self.server.auth_failures_per_sec,
            "limits": {
                "max_body_bytes": self.server.max_body_bytes,
                "max_decompressed_bytes": self.server.max_decompressed_bytes,
                "max_concurrent_ingest": self.server.max_concurrent_ingest,
                "max_concurrent_queries": self.server.max_concurrent_queries,
                "plan_cache_entries": self.server.plan_cache_entries,
                "plan_cache_bytes": self.server.plan_cache_bytes,
                "partial_cache_bytes": self.server.partial_cache_bytes,
                "result_cache_bytes": self.server.result_cache_bytes,
                "spill_max_bytes_per_query": self.server.spill_max_bytes_per_query,
                "spill_max_bytes_total": self.server.spill_max_bytes_total,
                "max_query_timeout_ms": self.server.max_query_timeout.as_millis() as u64,
                "max_query_rows": self.server.max_query_rows,
                "max_connections": self.server.conn.max_connections,
                "max_connections_per_client": self.server.conn.per_client(),
                "head_timeout_ms": self.server.conn.head_timeout.as_millis() as u64,
                "keep_alive_timeout_ms": self.server.conn.keep_alive_timeout.as_millis() as u64,
                "body_timeout_ms": self.server.conn.body_timeout.as_millis() as u64,
                "write_stall_timeout_ms": self.server.conn.write_stall_timeout.as_millis() as u64,
                "shutdown_timeout_ms": self.server.conn.shutdown_timeout.as_millis() as u64,
                "scan_threads": self.threads.scan,
                "net_threads": self.threads.net,
                "blocking_threads": self.threads.blocking,
                "thread_budget": self.threads.budget,
            },
            "storage": {
                "memtable_max_bytes": self.engine.memtable_max_bytes,
                "max_open_files": self.max_open_files,
                "io_max_inflight_per_device": self.io_max_inflight_per_device
                    .unwrap_or(stratadb_common::io::DEFAULT_MAX_INFLIGHT_PER_DEVICE),
                "group_commit_adaptive": self.engine.wal.adaptive_group_delay,
                "wal_format_version": self.engine.wal.format_version,
                "wal_segment_max_bytes": self.engine.wal.segment_max_bytes,
                "disk_reserve_bytes": self.engine.disk_reserve_bytes,
                "disk_reserve_ratio": self.engine.disk_reserve_ratio,
                "old_segments_lifetime_s": self.engine.old_segments_lifetime.as_secs(),
                "column_cache_bytes": self.engine.column_cache_bytes,
                "merge_max_write_bytes_per_sec": self.engine.merge_max_write_bytes_per_sec,
                "merge_max_read_bytes_per_sec": self.engine.merge_max_read_bytes_per_sec,
                "merge_max_cpu_percent": self.engine.merge_max_cpu_percent,
                "idempotency_window_s": self.engine.idempotency_window.as_secs(),
                "idempotency_max_keys": self.engine.idempotency_max_keys,
                "default_retention_days": self.engine.default_retention.map(|d| d.as_secs() / 86_400),
                "bloom_attribute_keys": self.engine.bloom_attribute_keys,
                "ngram_index": self.engine.ngram_enabled,
                "ngram_attribute_keys": self.engine.ngram_attribute_keys,
                "column_stats": self.engine.column_stats,
                "column_sketches": self.engine.column_sketches,
            },
            "memory": {
                "max_server_memory_bytes": self.memory.max_server_memory_bytes,
                "max_server_memory_ratio": self.memory.max_server_memory_ratio,
                "ingest_memory_ratio": self.memory.ingest_ratio,
                "cache_memory_ratio": self.memory.cache_ratio,
                "merge_memory_ratio": self.memory.merge_ratio,
                "max_query_memory_bytes": self.memory.max_query_memory_bytes,
                "memory_wait_timeout_ms": self.memory.wait_timeout.as_millis() as u64,
                "untracked_warn_ratio": self.memory.untracked_warn_ratio,
                "cache_min_ratio": self.memory.cache_min_ratio,
                "memory_pressure_watermark": self.memory.pressure_watermark,
            },
            "observability": {
                "query_log": self.query_log.enabled,
                "query_log_flush_ms": self.query_log.flush_interval.as_millis() as u64,
                "query_log_retention_days": self.query_log.retention.as_secs() / 86_400,
                "query_log_queue": self.query_log.queue,
            },
            "audit": {
                "rotate_bytes": self.audit.max_bytes.unwrap_or(0),
                "rotate_days": self.audit.max_age.map(|d| d.as_secs() / 86_400),
                "keep_files": self.audit.keep_files,
                "keep_days": self.audit.keep_age.map(|d| d.as_secs() / 86_400),
            },
            "backup_dir": self.server.backup_root,
            "encryption": self.engine.encryption.as_ref().map(|p| p.describe()),
            "quotas": {
                "default": format!("{:?}", self.server.quotas.default),
                "tenants": self.server.quotas.tenants.iter().map(|(k, v)| (k.clone(), format!("{v:?}"))).collect::<std::collections::BTreeMap<_, _>>(),
            },
            "workload": {
                "slots": {
                    "interactive": self.server.workload.slots(self.server.max_concurrent_queries)[stratadb_common::workload::WorkClass::Interactive.index()],
                    "normal": self.server.workload.slots(self.server.max_concurrent_queries)[stratadb_common::workload::WorkClass::Normal.index()],
                    "batch": self.server.workload.slots(self.server.max_concurrent_queries)[stratadb_common::workload::WorkClass::Batch.index()],
                },
                "batch_slots_min": self.server.workload.batch_slots_min,
                "queue_max": self.server.workload.queue_max,
                "queue_timeout_ms": self.server.workload.queue_timeout.as_millis() as u64,
                "interactive_ms": self.server.workload.classifier.interactive_ms,
                "batch_ms": self.server.workload.classifier.batch_ms,
                "latency_target_ms": self.server.workload.latency_target.as_millis() as u64,
                "controller_interval_ms": self.server.workload.controller_interval.as_millis() as u64,
                "aging_ms": self.server.workload.aging.as_millis() as u64,
                "memory_floor_bytes": self.server.workload.memory_floor_bytes,
                "tenant_classes": self.server.workload.tenant_classes.iter().map(|(k, v)| (k.clone(), v.name())).collect::<std::collections::BTreeMap<_, _>>(),
            },
            "restart_required_for_changes": true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_limits() {
        let with = |limits: &str| {
            let f = parse(&format!(
                "config_version = 1\ndata_dir = \"/x\"\n[limits]\n{limits}\n"
            ))
            .unwrap();
            resolve(&f, &Overrides::default())
        };
        let d = with("").unwrap().server.conn;
        assert_eq!(d, crate::net::ConnLimits::default());
        // Leaves time to flush within the systemd unit's TimeoutStopSec=60.
        assert!(d.shutdown_timeout < Duration::from_secs(60));
        let r = with("max_connections = 50\nshutdown_timeout_ms = 1500").unwrap();
        assert_eq!(r.server.conn.max_connections, 50);
        assert_eq!(r.server.conn.shutdown_timeout, Duration::from_millis(1500));
        assert_eq!(r.display()["limits"]["max_connections"], 50);
        assert_eq!(r.display()["limits"]["shutdown_timeout_ms"], 1500);
        for bad in [
            "max_connections = 0",
            "max_connections = 1000001",
            "shutdown_timeout_ms = 0",
            "shutdown_timeout_ms = 3600001",
        ] {
            assert!(with(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn limits_per_client_and_timeouts() {
        let with = |s: &str| {
            let f = parse(&format!("config_version = 1\ndata_dir = \"/x\"\n{s}\n"))?;
            resolve(&f, &Overrides::default())
        };
        // One client cannot take all connections, whatever their number.
        let d = with("[limits]\nmax_connections = 400").unwrap();
        assert_eq!(d.server.conn.per_client(), 100);
        let r = with(
            "[limits]\nmax_connections_per_client = 7\nhead_timeout_ms = 1000\n\
             keep_alive_timeout_ms = 2000\nbody_timeout_ms = 3000\nwrite_stall_timeout_ms = 4000\n\
             [security]\ntrusted_proxies = [\"10.0.0.5\", \"10.1.0.0/16\"]\n\
             auth_failures_per_client_per_sec = 3\nauth_failures_per_sec = 20",
        )
        .unwrap();
        let c = &r.server.conn;
        assert_eq!(c.per_client(), 7);
        assert_eq!(
            [
                c.head_timeout,
                c.keep_alive_timeout,
                c.body_timeout,
                c.write_stall_timeout
            ],
            [1, 2, 3, 4].map(Duration::from_secs)
        );
        assert!(c.trusted_proxies.contains([10, 1, 2, 3].into()));
        assert_eq!(r.server.auth_failures_per_client_per_sec, 3);
        assert_eq!(r.server.auth_failures_per_sec, 20);
        let shown = r.display();
        assert_eq!(shown["limits"]["max_connections_per_client"], 7);
        assert_eq!(shown["limits"]["keep_alive_timeout_ms"], 2000);
        assert_eq!(shown["trusted_proxies"], "10.0.0.5/32, 10.1.0.0/16");
        for bad in [
            "[limits]\nmax_connections_per_client = 0",
            "[limits]\nhead_timeout_ms = 999",
            "[limits]\nkeep_alive_timeout_ms = 0",
            "[limits]\nbody_timeout_ms = 3600001",
            "[limits]\nwrite_stall_timeout_ms = 0",
            "[security]\ntrusted_proxies = [\"0.0.0.0/0\"]",
            "[security]\ntrusted_proxies = [\"proxy\"]",
            "[security]\nauth_failures_per_client_per_sec = 0",
            "[security]\nauth_failures_per_sec = 0",
        ] {
            assert!(with(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn spill_limits() {
        let with = |limits: &str| {
            let f = parse(&format!(
                "config_version = 1\ndata_dir = \"/x\"\n[limits]\n{limits}\n"
            ))
            .unwrap();
            resolve(&f, &Overrides::default())
        };
        let of = |limits: &str| {
            let r = with(limits).unwrap();
            let s = (
                r.server.spill_max_bytes_per_query,
                r.server.spill_max_bytes_total,
            );
            assert_eq!(r.display()["limits"]["spill_max_bytes_per_query"], s.0);
            assert_eq!(r.display()["limits"]["spill_max_bytes_total"], s.1);
            s
        };
        assert_eq!(of(""), (0, 0), "off unless asked for");
        assert_eq!(of("spill_max_bytes_total = 7"), (0, 7));
        assert_eq!(of("spill_max_bytes_per_query = 1000"), (1000, 4000));
        assert_eq!(
            of("spill_max_bytes_per_query = 1000\nspill_max_bytes_total = 1000"),
            (1000, 1000)
        );
        for bad in [
            "spill_max_bytes_per_query = 1000\nspill_max_bytes_total = 999",
            "spill_max_bytes_per_query = 17592186044417",
            "spill_max_bytes_total = 17592186044417",
        ] {
            assert!(with(bad).is_err(), "{bad}");
        }
    }

    fn parse(s: &str) -> Result<FileConfig> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.toml");
        std::fs::write(&p, s).unwrap();
        FileConfig::load(&p)
    }

    #[test]
    fn full_file_and_precedence() {
        let f = parse(
            "config_version = 1\ndata_dir = \"/d\"\nlisten = \"127.0.0.1:9000\"\ndurability = \"sync\"\n\
             [limits]\nmax_query_rows = 5\n[storage]\ndefault_retention_days = 7\nbloom_attribute_keys = [\"k\"]\nngram_index = false\nngram_attribute_keys = [\"msg\"]\ncolumn_sketches = false\n",
        )
        .unwrap();
        let r = resolve(&f, &Overrides::default()).unwrap();
        assert_eq!(r.listen.port(), 9000);
        assert_eq!(r.durability, Durability::Sync);
        assert_eq!(r.server.max_query_rows, 5);
        assert_eq!(
            r.engine.default_retention,
            Some(Duration::from_secs(7 * 86_400))
        );
        assert_eq!(r.engine.bloom_attribute_keys, vec!["k"]);
        assert!(!r.engine.ngram_enabled);
        assert_eq!(r.engine.ngram_attribute_keys, vec!["msg"]);
        assert!(!r.engine.column_sketches);
        assert!(r.engine.column_stats, "default kept");
        // Flags beat the file.
        let o = Overrides {
            listen: Some("127.0.0.1:1".parse().unwrap()),
            durability: Some("async".into()),
            ..Default::default()
        };
        let r = resolve(&f, &o).unwrap();
        assert_eq!((r.listen.port(), r.durability), (1, Durability::Async));
        assert!(r.display().to_string().contains("\"max_query_rows\":5"));
    }

    #[test]
    fn encryption_section() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("kek.hex");
        let f = parse(&format!(
            "config_version = 1\ndata_dir = \"/d\"\n[encryption]\nkey_file = \"{}\"\n",
            key.display()
        ))
        .unwrap();
        assert!(
            resolve(&f, &Overrides::default()).is_err(),
            "missing key file"
        );
        stratadb_crypto::generate_key_file(&key).unwrap();
        let r = resolve(&f, &Overrides::default()).unwrap();
        assert!(r.engine.encryption.is_some());
        let shown = r.display().to_string();
        assert!(shown.contains("kek.hex"), "{shown}");
        let secret = std::fs::read_to_string(&key).unwrap();
        assert!(
            !shown.contains(secret.trim()),
            "key material must never be displayed"
        );
    }

    #[test]
    fn thread_plan_respects_the_budget() {
        use crate::ThreadPlan;
        // 10 CPUs: budget 52; defaults 10 net + 10 scan + 7 fixed, blocking
        // fills the rest up to one per admitted request.
        let p = ThreadPlan::for_cpus(10, None, None, None, 32, 16).unwrap();
        assert_eq!((p.budget, p.net, p.scan, p.blocking), (52, 10, 10, 25));
        assert_eq!(p.total(), 52);
        let small = ThreadPlan::for_cpus(10, None, None, None, 4, 2).unwrap();
        assert_eq!(small.blocking, 6, "no more than admitted requests");
        assert!(ThreadPlan::for_cpus(10, Some(40), None, None, 32, 16).is_err());
        assert!(
            ThreadPlan::for_cpus(10, None, None, Some(1), 32, 16).is_err(),
            ">= 2 blocking"
        );
        assert!(ThreadPlan::for_cpus(10, None, None, Some(40), 32, 16).is_err());
        let one = ThreadPlan::for_cpus(1, None, None, None, 32, 16).unwrap();
        assert!(one.total() <= one.budget && one.blocking >= 2);
        let r = |s: &str| resolve(&parse(s).unwrap(), &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        let ok = r(&format!(
            "{base}[limits]\nnet_threads = 2\nscan_threads = 2\nblocking_threads = 5\n"
        ))
        .unwrap();
        assert_eq!(
            (ok.threads.net, ok.threads.scan, ok.threads.blocking),
            (2, 2, 5)
        );
        assert_eq!(ok.server.blocking_threads, 5);
        let e = r(&format!("{base}[limits]\nblocking_threads = 5000\n")).unwrap_err();
        assert!(e.to_string().contains("budget"), "{e}");
    }

    #[test]
    fn group_commit_settings() {
        let r = |s: &str| resolve(&parse(s).unwrap(), &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        let d = r(base).unwrap();
        assert!(d.engine.wal.adaptive_group_delay);
        let x = r(&format!(
            "{base}[storage]\ngroup_commit_max_delay_ms = 5\ngroup_commit_adaptive = false\n"
        ))
        .unwrap();
        assert_eq!(
            x.engine.wal.durability,
            Durability::GroupCommit {
                max_delay: Duration::from_millis(5)
            }
        );
        assert!(!x.engine.wal.adaptive_group_delay);
        assert!(r(&format!(
            "{base}[storage]\ngroup_commit_max_delay_ms = 500\n"
        ))
        .is_err());
        // Only meaningful for group_commit: other modes are unchanged.
        let s = r(&format!(
            "{base}durability = \"sync\"\n[storage]\ngroup_commit_max_delay_ms = 5\n"
        ))
        .unwrap();
        assert_eq!(s.engine.wal.durability, Durability::Sync);
    }

    #[test]
    fn io_inflight_setting() {
        let r = |s: &str| resolve(&parse(s)?, &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        assert_eq!(r(base).unwrap().io_max_inflight_per_device, None);
        assert_eq!(
            r(&format!(
                "{base}[storage]\nio_max_inflight_per_device = 32\n"
            ))
            .unwrap()
            .io_max_inflight_per_device,
            Some(32)
        );
        for bad in [0, 5000] {
            assert!(r(&format!(
                "{base}[storage]\nio_max_inflight_per_device = {bad}\n"
            ))
            .is_err());
        }
    }

    #[test]
    fn wal_format_version_setting() {
        let r = |s: &str| resolve(&parse(s)?, &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        assert_eq!(r(base).unwrap().engine.wal.format_version, 3);
        assert_eq!(
            r(&format!("{base}[storage]\nwal_format_version = 2\n"))
                .unwrap()
                .engine
                .wal
                .format_version,
            2
        );
        for bad in [1, 4] {
            assert!(r(&format!("{base}[storage]\nwal_format_version = {bad}\n")).is_err());
        }
    }

    #[test]
    fn merge_write_rate_setting() {
        let r = |s: &str| resolve(&parse(s)?, &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        assert_eq!(r(base).unwrap().engine.merge_max_write_bytes_per_sec, None);
        for (v, want) in [("0", Some(0)), ("104857600", Some(100 << 20))] {
            let x = r(&format!(
                "{base}[storage]\nmerge_max_write_bytes_per_sec = {v}\n"
            ))
            .unwrap();
            assert_eq!(x.engine.merge_max_write_bytes_per_sec, want);
            assert_eq!(
                x.display()["storage"]["merge_max_write_bytes_per_sec"],
                serde_json::json!(want)
            );
        }
        for bad in ["1000", "2000000000000"] {
            assert!(r(&format!(
                "{base}[storage]\nmerge_max_write_bytes_per_sec = {bad}\n"
            ))
            .is_err());
        }
    }

    #[test]
    fn merge_read_and_cpu_budget_settings() {
        let r = |s: &str| {
            let base = "config_version = 1\ndata_dir = \"/d\"\n[storage]\n";
            resolve(&parse(&format!("{base}{s}"))?, &Overrides::default())
        };
        let budgets = |s: &str| {
            let x = r(s).unwrap();
            let shown = &x.display()["storage"];
            let e = &x.engine;
            assert_eq!(
                shown["merge_max_read_bytes_per_sec"],
                e.merge_max_read_bytes_per_sec
            );
            assert_eq!(shown["merge_max_cpu_percent"], e.merge_max_cpu_percent);
            (e.merge_max_read_bytes_per_sec, e.merge_max_cpu_percent)
        };
        assert_eq!(budgets(""), (0, 0), "unlimited by default");
        assert_eq!(
            budgets("merge_max_read_bytes_per_sec = 52428800\nmerge_max_cpu_percent = 25"),
            (50 << 20, 25)
        );
        assert_eq!(
            budgets("merge_max_read_bytes_per_sec = 0\nmerge_max_cpu_percent = 100"),
            (0, 100)
        );
        for bad in [
            "merge_max_read_bytes_per_sec = 1000",
            "merge_max_read_bytes_per_sec = 2000000000000",
            "merge_max_cpu_percent = 101",
            "merge_max_cpu_percent = -1",
        ] {
            assert!(r(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_examples_are_accepted_and_shown_as_set() {
        let doc: Vec<&str> = include_str!("config.rs")
            .lines()
            .skip_while(|l| *l != "//! ```toml")
            .skip(1)
            .take_while(|l| *l != "//! ```")
            // How many threads are allowed depends on the machine.
            .filter(|l| !l.contains("_threads ="))
            .map(|l| l.trim_start_matches("//!"))
            .collect();
        let installed = include_str!("../../../deployments/examples/strata.toml");
        let manual = include_str!("../../../docs/operations/configuration.md");
        // The files they name have to exist.
        let etc = tempfile::tempdir().unwrap();
        std::fs::create_dir(etc.path().join("tls")).unwrap();
        for f in ["tls/cert.pem", "tls/key.pem", "kek.hex"] {
            std::fs::write(etc.path().join(f), "").unwrap();
        }
        let etc = etc.path().to_str().unwrap();
        for text in [doc.join("\n").as_str(), installed] {
            let file = parse(&text.replace("/etc/stratadb", etc)).unwrap();
            let shown = resolve(&file, &Overrides::default()).unwrap().display();
            for (section, group) in [
                ("limits", serde_json::to_value(&file.limits).unwrap()),
                ("storage", serde_json::to_value(&file.storage).unwrap()),
                ("audit", serde_json::to_value(&file.audit).unwrap()),
            ] {
                for (key, set) in group.as_object().unwrap() {
                    let is = &shown[section][key];
                    assert!(
                        set.is_null() || is.is_null() || is == set,
                        "{section}.{key}: {set} is shown as {is}"
                    );
                    assert!(
                        manual.contains(&format!("{key}`")),
                        "{section}.{key} is not in configuration.md"
                    );
                    // Shown, whether it is set or not.
                    let new = [
                        "max_connections_per_client",
                        "head_timeout_ms",
                        "keep_alive_timeout_ms",
                        "body_timeout_ms",
                        "write_stall_timeout_ms",
                        "spill_max_bytes_per_query",
                        "spill_max_bytes_total",
                        "idempotency_window_s",
                        "idempotency_max_keys",
                        "merge_max_read_bytes_per_sec",
                        "merge_max_cpu_percent",
                        "rotate_bytes",
                    ];
                    assert!(!new.contains(&key.as_str()) || !is.is_null(), "{key}");
                }
            }
        }
    }

    #[test]
    fn idempotency_settings() {
        let r = |s: &str| resolve(&parse(s)?, &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        let d = r(base).unwrap();
        assert_eq!(d.engine.idempotency_window, Duration::from_secs(86_400));
        assert_eq!(d.engine.idempotency_max_keys, 100_000);
        let x = r(&format!(
            "{base}[storage]\nidempotency_window_s = 3600\nidempotency_max_keys = 1000\n"
        ))
        .unwrap();
        assert_eq!(x.engine.idempotency_window, Duration::from_secs(3600));
        assert_eq!(x.engine.idempotency_max_keys, 1000);
        assert_eq!(x.display()["storage"]["idempotency_window_s"], 3600);
        assert_eq!(x.display()["storage"]["idempotency_max_keys"], 1000);
        for bad in [
            "idempotency_window_s = 59",
            "idempotency_window_s = 604801",
            "idempotency_max_keys = 999",
            "idempotency_max_keys = 5000001",
        ] {
            assert!(r(&format!("{base}[storage]\n{bad}\n")).is_err(), "{bad}");
        }
    }

    #[test]
    fn memory_settings() {
        let r = |s: &str| resolve(&parse(s)?, &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        assert_eq!(
            r(base).unwrap().memory,
            crate::memory::MemorySettings::default()
        );
        let x = r(&format!(
            "{base}[memory]\nmax_server_memory_bytes = 2147483648\ningest_memory_ratio = 0.2\n\
             max_query_memory_bytes = 134217728\nmemory_wait_timeout_ms = 500\n\
             cache_min_ratio = 0.5\nmemory_pressure_watermark = 0.8\n\
             [quotas]\ndefault_query_memory_bytes = 1000000\n[quotas.tenants.acme]\nquery_memory_bytes = 5000000\n"
        ))
        .unwrap();
        assert_eq!(x.memory.max_server_memory_bytes, Some(2 << 30));
        assert_eq!(x.memory.ingest_ratio, 0.2);
        assert_eq!(x.memory.wait_timeout, Duration::from_millis(500));
        assert_eq!(x.memory.cache_min_ratio, 0.5);
        assert_eq!(x.memory.pressure_watermark, 0.8);
        let acme = stratadb_common::TenantId::new("acme").unwrap();
        let other = stratadb_common::TenantId::new("other").unwrap();
        assert_eq!(
            x.server.quotas.for_tenant(&acme).query_memory_bytes,
            Some(5_000_000)
        );
        assert_eq!(
            x.server.quotas.for_tenant(&other).query_memory_bytes,
            Some(1_000_000)
        );
        for bad in [
            "cache_memory_ratio = 0.7\ningest_memory_ratio = 0.3",
            "max_query_memory_bytes = 1000",
            "max_server_memory_ratio = 1.5",
            "cache_min_ratio = 2",
            "memory_pressure_watermark = 0.2",
            "unknown_memory_knob = 1",
        ] {
            assert!(r(&format!("{base}[memory]\n{bad}\n")).is_err(), "{bad}");
        }
    }

    #[test]
    fn observability_settings() {
        let r = |s: &str| resolve(&parse(s)?, &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        let d = r(base).unwrap().query_log;
        assert_eq!(d, crate::query_log::QueryLogConfig::default());
        assert!(d.enabled);
        assert_eq!(d.flush_interval, Duration::from_millis(7500));
        let x = r(&format!(
            "{base}[observability]\nquery_log = false\nquery_log_flush_ms = 100\n\
             query_log_retention_days = 30\nquery_log_queue = 50\n"
        ))
        .unwrap()
        .query_log;
        assert!(!x.enabled);
        assert_eq!(x.flush_interval, Duration::from_millis(100));
        assert_eq!(x.retention, Duration::from_secs(30 * 86_400));
        assert_eq!(x.queue, 50);
        for bad in [
            "query_log_flush_ms = 0",
            "query_log_retention_days = 0",
            "query_log_queue = 0",
            "query_log_typo = 1",
        ] {
            assert!(
                r(&format!("{base}[observability]\n{bad}\n")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn max_open_files_setting() {
        let r = |s: &str| resolve(&parse(s).unwrap(), &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        assert_eq!(r(base).unwrap().max_open_files, None);
        assert_eq!(
            r(&format!("{base}[storage]\nmax_open_files = 512\n"))
                .unwrap()
                .max_open_files,
            Some(512)
        );
        assert!(r(&format!("{base}[storage]\nmax_open_files = 4\n")).is_err());
    }

    #[test]
    fn scan_threads_setting() {
        let r = |s: &str| resolve(&parse(s).unwrap(), &Overrides::default());
        let base = "config_version = 1\ndata_dir = \"/d\"\n";
        assert_eq!(r(base).unwrap().scan_threads, None);
        let ok = r(&format!("{base}[limits]\nscan_threads = 4\n")).unwrap();
        assert_eq!(ok.scan_threads, Some(4));
        assert!(r(&format!("{base}[limits]\nscan_threads = 0\n")).is_err());
        assert!(r(&format!("{base}[limits]\nscan_threads = 100000\n")).is_err());
    }

    #[test]
    fn quotas_section() {
        let f = parse("config_version = 1\ndata_dir = \"/d\"\n[quotas]\ndefault_ingest_events_per_sec = 100.0\ndefault_storage_bytes = 1000\n[quotas.tenants.acme]\nstorage_bytes = 5000\n").unwrap();
        let r = resolve(&f, &Overrides::default()).unwrap();
        let acme = r
            .server
            .quotas
            .for_tenant(&stratadb_common::TenantId::new("acme").unwrap());
        assert_eq!(
            (acme.ingest_events_per_sec, acme.storage_bytes),
            (Some(100.0), Some(5000))
        );
        let other = r
            .server
            .quotas
            .for_tenant(&stratadb_common::TenantId::new("x").unwrap());
        assert_eq!(other.storage_bytes, Some(1000));
        let bad = |s: &str| resolve(&parse(s).unwrap(), &Overrides::default()).is_err();
        assert!(bad("config_version = 1\ndata_dir = \"/d\"\n[quotas]\ndefault_ingest_events_per_sec = -1.0\n"));
        assert!(bad(
            "config_version = 1\ndata_dir = \"/d\"\n[quotas.tenants.\"../x\"]\nstorage_bytes = 1\n"
        ));
    }

    #[test]
    fn audit_rotation() {
        let with = |audit: &str| {
            let f = parse(&format!(
                "config_version = 1\ndata_dir = \"/x\"\n[audit]\n{audit}\n"
            ))
            .unwrap();
            resolve(&f, &Overrides::default())
        };
        let d = with("").unwrap();
        assert_eq!(d.audit, crate::audit::Rotation::default());
        assert_eq!(d.audit.max_bytes, Some(64 << 20));
        assert_eq!((d.audit.keep_files, d.audit.keep_age), (None, None));
        let r = with("rotate_bytes = 1048576\nrotate_days = 30\nkeep_files = 5\nkeep_days = 365")
            .unwrap();
        assert_eq!(
            r.audit,
            crate::audit::Rotation {
                max_bytes: Some(1 << 20),
                max_age: Some(Duration::from_secs(30 * 86_400)),
                keep_files: Some(5),
                keep_age: Some(Duration::from_secs(365 * 86_400)),
            }
        );
        assert_eq!(r.display()["audit"]["rotate_days"], 30);
        assert_eq!(with("rotate_bytes = 0").unwrap().audit.max_bytes, None);
        for bad in [
            "rotate_bytes = 1048575",
            "rotate_days = 0",
            "rotate_days = 3651",
            "keep_files = 0",
            "keep_files = 1000001",
            "keep_days = 0",
            "keep_days = 3651",
        ] {
            assert!(with(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_mistakes() {
        assert!(
            parse("config_version = 1\ndata_dirr = \"/d\"\n").is_err(),
            "typo must not be ignored"
        );
        assert!(parse("data_dir = \"/d\"\n").is_err(), "version required");
        assert_eq!(
            parse("config_version = 2\n").unwrap_err().kind(),
            stratadb_common::ErrorKind::Unsupported
        );
        let ok = |s: &str| resolve(&parse(s).unwrap(), &Overrides::default());
        assert!(ok("config_version = 1\n").is_err(), "data_dir required");
        assert!(
            ok("config_version = 1\ndata_dir = \"/d\"\nlisten = \"0.0.0.0:7070\"\n").is_err(),
            "remote without TLS"
        );
        assert!(ok("config_version = 1\ndata_dir = \"/d\"\nlisten = \"0.0.0.0:7070\"\n[security]\ninsecure_allow_remote_without_tls = true\n").is_ok());
        assert!(ok(
            "config_version = 1\ndata_dir = \"/d\"\n[tls]\ncert = \"/nope\"\nkey = \"/nope\"\n"
        )
        .is_err());
        assert!(ok("config_version = 1\ndata_dir = \"/d\"\ndurability = \"yolo\"\n").is_err());
        assert!(
            ok("config_version = 1\ndata_dir = \"/d\"\n[limits]\nmax_query_rows = 0\n").is_err()
        );
        assert!(
            ok("config_version = 1\ndata_dir = \"/d\"\n[storage]\ndisk_reserve_ratio = 0.9\n")
                .is_err()
        );
    }
}
