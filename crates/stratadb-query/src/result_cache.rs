//! Whole-query result cache (spec STRATA-ARCH-09-001, ADR-0046).
//!
//! Default off, and per-query opt-in: a query uses the cache only when
//! [`crate::QueryOptions::result_cache`] is set *and* it asks for a TTL
//! ([`crate::QueryOptions::result_cache_ttl`]).
//!
//! **Key.**
//! - **Query:** the tenant (the only row policy) and the plan's canonical
//!   text. That text holds every literal (the "parameter values") and the
//!   result-affecting settings that are part of the plan (`LIMIT`, `ORDER
//!   BY`, the table), and is insensitive to whitespace and keyword case.
//! - **Snapshot identity:** the segment identities plus each memtable
//!   view's visible rows and largest sequence number
//!   ([`stratadb_storage::Snapshot::identity`]). Any write to the tenant,
//!   flush, compaction or retention changes it, so a hit always returns the
//!   rows the query would compute now. Other tenants' writes do not change
//!   it.
//!
//! **TTL.** An entry is used only while it is younger than the *asking*
//! query's TTL: a client states how stale a repeated answer may be (the
//! data itself cannot be stale, see above).
//!
//! **What is cached.** Successful, non-EXPLAIN, unpaginated results within
//! `max_result_rows`. Rows are shared; a hit copies them into its output.
//!
//! **Bounds.**
//! - Byte-bounded SLRU ([`ShardedLru`]).
//! - Entries over 1/16 of the capacity are not cached.
//! - Bytes are charged to an optional memory region.

use std::sync::Arc;
use std::time::{Duration, Instant};

use stratadb_common::cache::{CacheStats, ShardedLru};
use stratadb_common::memory::MemoryTracker;
use stratadb_storage::SnapshotIdentity;

use crate::eval::Datum;
use crate::exec::QueryStats;

const ASSUMED_ENTRY_BYTES: usize = 16 * 1024;

#[derive(Debug)]
struct Entry {
    key: Arc<str>,
    identity: SnapshotIdentity,
    columns: Vec<String>,
    rows: Vec<Vec<Datum>>,
    /// What a hit reports of the original execution ([`repeated`]).
    stats: QueryStats,
    inserted: Instant,
}

/// The stats of an execution that stay true when its result is returned again:
/// the rows it scanned, as avoided, and which values are estimates. A hit must
/// not pass an estimate off as exact.
fn repeated(s: &QueryStats) -> QueryStats {
    QueryStats {
        // A partial it was made of had scanned rows as well.
        rows_from_cache: s.rows_scanned + s.rows_from_cache,
        distinct_estimated: s.distinct_estimated,
        quantile_estimated: s.quantile_estimated,
        quantile_folded: s.quantile_folded,
        distinct_values_held: s.distinct_values_held,
        top_k_estimated: s.top_k_estimated,
        ..QueryStats::default()
    }
}

/// A hit: the cached columns and rows, the stats to report with them, and the
/// entry's age.
#[derive(Debug)]
pub(crate) struct Hit {
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<Vec<Datum>>,
    pub(crate) stats: QueryStats,
    pub(crate) age: Duration,
}

#[derive(Debug)]
pub struct ResultCache {
    lru: ShardedLru<u64, Arc<Entry>>,
    tracker: Option<Arc<MemoryTracker>>,
    max_entry_bytes: usize,
}

impl ResultCache {
    /// A cache of at most `bytes`, charging `tracker` (when given) for what
    /// it holds.
    pub fn new(bytes: usize, tracker: Option<Arc<MemoryTracker>>) -> Self {
        Self {
            lru: ShardedLru::new((bytes / ASSUMED_ENTRY_BYTES).max(64), bytes),
            tracker,
            max_entry_bytes: bytes / 16,
        }
    }

    pub fn stats(&self) -> CacheStats {
        self.lru.stats()
    }

    fn slot(key: &str, identity: &SnapshotIdentity) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        identity.hash(&mut h);
        h.finish()
    }

    /// The cached result of `key` over exactly `identity`, if younger than
    /// `ttl` (verified against the full key and identity).
    pub(crate) fn get(&self, key: &str, identity: &SnapshotIdentity, ttl: Duration) -> Option<Hit> {
        let e = self.lru.get(&Self::slot(key, identity))?;
        let age = e.inserted.elapsed();
        if *e.key != *key || e.identity != *identity || age > ttl {
            return None;
        }
        Some(Hit {
            columns: e.columns.clone(),
            rows: e.rows.clone(),
            stats: e.stats.clone(),
            age,
        })
    }

    /// Cache a result (when it fits the per-entry bound and the region).
    pub(crate) fn put(
        &self,
        key: Arc<str>,
        identity: SnapshotIdentity,
        columns: &[String],
        rows: &[Vec<Datum>],
        stats: &QueryStats,
    ) {
        let bytes = 128
            + std::mem::size_of::<QueryStats>()
            + key.len()
            + identity.segments.len() * 8
            + identity.memory.len() * 16
            + columns.iter().map(|c| c.len() + 24).sum::<usize>()
            + rows
                .iter()
                .map(|r| 24 + r.iter().map(crate::exec::datum_size).sum::<usize>())
                .sum::<usize>();
        if bytes > self.max_entry_bytes {
            return;
        }
        if let Some(t) = &self.tracker {
            if t.try_reserve(bytes as u64).is_err() {
                return;
            }
        }
        let slot = Self::slot(&key, &identity);
        let entry = Arc::new(Entry {
            key,
            identity,
            columns: columns.to_vec(),
            rows: rows.to_vec(),
            stats: repeated(stats),
            inserted: Instant::now(),
        });
        let freed = self.lru.insert(slot, entry, bytes).unwrap_or(bytes);
        if let (Some(t), true) = (&self.tracker, freed > 0) {
            t.release(freed as u64);
        }
    }
}

/// Elastic budget (STRATA-SYS-05-008): the cache pool lowers it under
/// memory pressure; evicted bytes are released to the cache's tracker.
impl stratadb_common::cachepool::Reclaimable for ResultCache {
    fn held_bytes(&self) -> u64 {
        self.lru.bytes() as u64
    }
    fn capacity_bytes(&self) -> u64 {
        self.lru.byte_capacity() as u64
    }
    fn budget_bytes(&self) -> u64 {
        self.lru.byte_budget() as u64
    }
    fn set_budget(&self, bytes: u64) -> u64 {
        let freed =
            self.lru
                .set_byte_budget(usize::try_from(bytes).unwrap_or(usize::MAX)) as u64;
        if let Some(t) = &self.tracker {
            t.release(freed);
        }
        freed
    }
}

impl Drop for ResultCache {
    fn drop(&mut self) {
        if let Some(t) = &self.tracker {
            t.release(self.lru.stats().bytes as u64);
        }
    }
}
