//! The elastic cache pool (spec VIII.5.2, STRATA-SYS-05-008, 02-029).
//!
//! Caches are the first victims under memory pressure. Every evictable
//! cache (decoded columns, per-segment partial aggregates, whole results)
//! registers here. The pool can then shrink them toward its `min` size in
//! two cases:
//!
//! - **Demand ([`Reclaimer::reclaim`]).** A reservation outside the cache
//!   region fails at the process budget. The pool shrinks the caches by
//!   the shortfall, never below `min`, and the reservation is retried
//!   ([`crate::memory::MemoryTracker::try_reserve`]). A query therefore
//!   fails for memory only once the caches are at their minimum.
//! - **Pressure ([`CachePool::shrink_to_min`]).** The process nears its
//!   cgroup `memory.high` or the kernel reports memory stalls (PSI). The
//!   server shrinks every cache to the minimum before the kernel throttles
//!   or reclaims.
//!
//! **Shrinking:** each cache's byte budget is lowered in proportion to what
//! it holds, so all caches give up the same share. Each evicts its least
//! recently used entries down to the new budget and releases the bytes to
//! its memory tracker.
//!
//! **Regrowing:** budgets grow back by [`RELAX_STEP`] of capacity per
//! [`CachePool::relax`] call (the server calls it once a second when there
//! is no pressure). A cache refills only with memory the process budget
//! has free: cache reservations never reclaim from others.
//!
//! **Bounds:** at most [`MAX_CACHES`] caches. Dropped caches are pruned
//! (weak references).

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::memory::Reclaimer;

/// Caches a pool accepts.
pub const MAX_CACHES: usize = 32;

/// Share of a cache's capacity its budget regains per [`CachePool::relax`].
pub const RELAX_STEP: f64 = 0.125;

/// A cache whose byte budget can be changed at run time.
pub trait Reclaimable: Send + Sync {
    /// Bytes the cache holds (charged to its memory tracker).
    fn held_bytes(&self) -> u64;
    /// The configured maximum budget.
    fn capacity_bytes(&self) -> u64;
    /// The current budget.
    fn budget_bytes(&self) -> u64;
    /// Set the budget (at most the capacity), evicting down to it and
    /// releasing the evicted bytes to the cache's tracker. Returns the
    /// bytes freed.
    fn set_budget(&self, bytes: u64) -> u64;
}

struct Member {
    name: String,
    cache: Weak<dyn Reclaimable>,
}

/// Counters and sizes of a [`CachePool`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct CachePoolStats {
    pub caches: usize,
    pub min_bytes: u64,
    pub capacity_bytes: u64,
    pub budget_bytes: u64,
    pub held_bytes: u64,
    /// Reservations that made the pool shrink (demand).
    pub reclaims: u64,
    pub reclaimed_bytes: u64,
    /// Shrinks to the minimum for memory pressure.
    pub pressure_shrinks: u64,
    pub pressure_bytes: u64,
}

/// One cache of a [`CachePool`], for display.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CacheInfo {
    pub name: String,
    pub held_bytes: u64,
    pub budget_bytes: u64,
    pub capacity_bytes: u64,
}

/// The evictable caches of a process and their shared minimum.
pub struct CachePool {
    min: u64,
    members: Mutex<Vec<Member>>,
    reclaims: AtomicU64,
    reclaimed: AtomicU64,
    pressure_shrinks: AtomicU64,
    pressure_bytes: AtomicU64,
}

impl fmt::Debug for CachePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachePool")
            .field("stats", &self.stats())
            .finish()
    }
}

impl CachePool {
    /// A pool whose caches together keep at least `min_bytes` of budget.
    pub fn new(min_bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            min: min_bytes,
            members: Mutex::new(Vec::new()),
            reclaims: AtomicU64::new(0),
            reclaimed: AtomicU64::new(0),
            pressure_shrinks: AtomicU64::new(0),
            pressure_bytes: AtomicU64::new(0),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Member>> {
        self.members.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Live caches (pruning dropped ones).
    fn live(m: &mut Vec<Member>) -> Vec<(String, Arc<dyn Reclaimable>)> {
        m.retain(|x| x.cache.strong_count() > 0);
        m.iter()
            .filter_map(|x| x.cache.upgrade().map(|c| (x.name.clone(), c)))
            .collect()
    }

    /// Add a cache. Returns false when the pool already has
    /// [`MAX_CACHES`] live caches (the cache then stays at its capacity).
    pub fn register(&self, name: impl Into<String>, cache: &Arc<dyn Reclaimable>) -> bool {
        let mut m = self.lock();
        m.retain(|x| x.cache.strong_count() > 0);
        if m.len() >= MAX_CACHES {
            return false;
        }
        m.push(Member {
            name: name.into(),
            cache: Arc::downgrade(cache),
        });
        true
    }

    /// The pool's minimum budget.
    pub fn min_bytes(&self) -> u64 {
        self.min
    }

    /// Lower budgets so the caches hold at most `max(min, held - need)`,
    /// in proportion to what each holds. Returns the bytes freed.
    fn shrink(&self, need: u64) -> u64 {
        let mut m = self.lock();
        let live = Self::live(&mut m);
        let held: u64 = live.iter().map(|(_, c)| c.held_bytes()).sum();
        let budget: u64 = live.iter().map(|(_, c)| c.budget_bytes()).sum();
        let target = held.saturating_sub(need).max(self.min);
        if held <= target {
            // Nothing to evict; still stop the caches from growing past
            // the minimum while the pressure lasts.
            if need == u64::MAX && budget > self.min {
                Self::scale_budgets(&live, self.min, budget);
            }
            return 0;
        }
        let mut freed = 0;
        for (_, c) in &live {
            // Each keeps its share of the target: held_i × target / held.
            let keep = (c.held_bytes() as u128 * target as u128 / held as u128) as u64;
            freed += c.set_budget(keep);
        }
        freed
    }

    /// Scale budgets down so they total `total`.
    fn scale_budgets(live: &[(String, Arc<dyn Reclaimable>)], total: u64, budget: u64) {
        for (_, c) in live {
            let b = (c.budget_bytes() as u128 * total as u128 / budget.max(1) as u128) as u64;
            c.set_budget(b);
        }
    }

    /// Shrink every cache to the pool's minimum (memory pressure). Returns
    /// the bytes freed.
    pub fn shrink_to_min(&self) -> u64 {
        let freed = self.shrink(u64::MAX);
        self.pressure_shrinks.fetch_add(1, Ordering::Relaxed);
        self.pressure_bytes.fetch_add(freed, Ordering::Relaxed);
        freed
    }

    /// Let every cache's budget grow by [`RELAX_STEP`] of its capacity, up
    /// to the capacity. Returns true while some budget is below capacity.
    pub fn relax(&self) -> bool {
        let mut m = self.lock();
        let mut below = false;
        for (_, c) in Self::live(&mut m) {
            let (b, cap) = (c.budget_bytes(), c.capacity_bytes());
            if b < cap {
                let step = ((cap as f64 * RELAX_STEP) as u64).max(1);
                let next = b.saturating_add(step).min(cap);
                c.set_budget(next);
                below |= next < cap;
            }
        }
        below
    }

    pub fn stats(&self) -> CachePoolStats {
        let mut m = self.lock();
        let live = Self::live(&mut m);
        CachePoolStats {
            caches: live.len(),
            min_bytes: self.min,
            capacity_bytes: live.iter().map(|(_, c)| c.capacity_bytes()).sum(),
            budget_bytes: live.iter().map(|(_, c)| c.budget_bytes()).sum(),
            held_bytes: live.iter().map(|(_, c)| c.held_bytes()).sum(),
            reclaims: self.reclaims.load(Ordering::Relaxed),
            reclaimed_bytes: self.reclaimed.load(Ordering::Relaxed),
            pressure_shrinks: self.pressure_shrinks.load(Ordering::Relaxed),
            pressure_bytes: self.pressure_bytes.load(Ordering::Relaxed),
        }
    }

    pub fn caches(&self) -> Vec<CacheInfo> {
        let mut m = self.lock();
        Self::live(&mut m)
            .into_iter()
            .map(|(name, c)| CacheInfo {
                name,
                held_bytes: c.held_bytes(),
                budget_bytes: c.budget_bytes(),
                capacity_bytes: c.capacity_bytes(),
            })
            .collect()
    }
}

impl Reclaimer for CachePool {
    fn reclaim(&self, bytes: u64) -> u64 {
        let freed = self.shrink(bytes);
        if freed > 0 {
            self.reclaims.fetch_add(1, Ordering::Relaxed);
            self.reclaimed.fetch_add(freed, Ordering::Relaxed);
        }
        freed
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::cache::ShardedLru;
    use crate::memory::MemoryTracker;

    /// A cache charged to a tracker, as the engine's caches are.
    struct Tracked {
        lru: ShardedLru<u64, u64>,
        tracker: Arc<MemoryTracker>,
    }

    impl Tracked {
        fn new(bytes: usize, tracker: &Arc<MemoryTracker>) -> Arc<Self> {
            Arc::new(Self {
                lru: ShardedLru::new(1 << 20, bytes),
                tracker: Arc::clone(tracker),
            })
        }
        /// Insert as the real caches do: reserve, insert, release evicted.
        fn put(&self, k: u64, bytes: u64) -> bool {
            if self.tracker.try_reserve(bytes).is_err() {
                return false;
            }
            let freed = self
                .lru
                .insert(k, k, bytes as usize)
                .unwrap_or(bytes as usize);
            self.tracker.release(freed as u64);
            true
        }
    }

    impl Reclaimable for Tracked {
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
            let freed = self.lru.set_byte_budget(bytes as usize) as u64;
            self.tracker.release(freed);
            freed
        }
    }

    fn fill(c: &Tracked, from: u64, n: u64, bytes: u64) {
        for k in from..from + n {
            c.put(k, bytes);
        }
    }

    #[test]
    fn reclaim_is_proportional_and_stops_at_the_minimum() {
        let root = MemoryTracker::root("process", 0);
        let cache = root.child("cache", 0);
        // Unequal caches: `b` holds four times what `a` holds.
        let a = Tracked::new(64 * 1000, &cache);
        let b = Tracked::new(64 * 4000, &cache);
        fill(&a, 0, 10_000, 10);
        fill(&b, 0, 10_000, 30);
        let pool = CachePool::new(32_000);
        assert!(pool.register("a", &(Arc::clone(&a) as Arc<dyn Reclaimable>)));
        assert!(pool.register("b", &(Arc::clone(&b) as Arc<dyn Reclaimable>)));
        let s = pool.stats();
        assert_eq!(s.caches, 2);
        assert_eq!(s.held_bytes, cache.used());
        let held = s.held_bytes;
        assert!(held > 300_000, "{s:?}");
        assert!(b.held_bytes() > 3 * a.held_bytes());

        // Ask for 40,000 bytes: about that many leave, from both caches.
        let (ha, hb) = (a.held_bytes(), b.held_bytes());
        let freed = pool.reclaim(40_000);
        assert!((40_000..44_000).contains(&freed), "{freed}");
        assert_eq!(cache.used(), held - freed, "evictions released");
        let (ra, rb) = (
            (ha - a.held_bytes()) as f64 / ha as f64,
            (hb - b.held_bytes()) as f64 / hb as f64,
        );
        assert!((ra - rb).abs() < 0.05, "same share: {ra} vs {rb}");

        // Asking for everything stops at the minimum.
        pool.reclaim(u64::MAX / 2);
        let s = pool.stats();
        assert!(
            s.held_bytes <= 32_000 && s.held_bytes >= 32_000 - 2 * 64 * 30,
            "{s:?}"
        );
        assert_eq!(pool.reclaim(1), 0, "at the minimum: nothing more");
        assert_eq!(s.reclaims, 2);
        assert_eq!(s.reclaimed_bytes, held - s.held_bytes);
        // Budgets cap growth until relaxed.
        fill(&a, 50_000, 10_000, 10);
        assert!(a.budget_bytes() < a.capacity_bytes());
        assert!(a.held_bytes() <= a.budget_bytes());
        while pool.relax() {}
        assert_eq!(pool.stats().budget_bytes, pool.stats().capacity_bytes);
        fill(&a, 90_000, 10_000, 10);
        assert!(a.held_bytes() > 32_000);
    }

    #[test]
    fn pressure_shrinks_to_the_minimum_and_relaxes_in_steps() {
        let root = MemoryTracker::root("process", 0);
        let a = Tracked::new(64 * 1000, &root);
        fill(&a, 0, 10_000, 10);
        let pool = CachePool::new(8_000);
        pool.register("a", &(Arc::clone(&a) as Arc<dyn Reclaimable>));
        let freed = pool.shrink_to_min();
        assert!(a.held_bytes() <= 8_000);
        assert_eq!(root.used(), a.held_bytes());
        let s = pool.stats();
        assert_eq!((s.pressure_shrinks, s.pressure_bytes), (1, freed));
        assert_eq!(s.reclaims, 0, "pressure is counted apart from demand");
        // A second shrink with nothing held above the minimum still keeps
        // the budget at the minimum.
        assert_eq!(pool.shrink_to_min(), 0);
        assert!(a.budget_bytes() <= 8_000);
        // Relaxing regains an eighth of the capacity per step.
        let mut steps = 0;
        while pool.relax() {
            steps += 1;
            assert!(steps < 20);
        }
        // 1/8 → 2/8 … 7/8 report "still below"; the step to 8/8 ends it.
        assert_eq!(steps, 6);
        assert_eq!(a.budget_bytes(), a.capacity_bytes());
    }

    #[test]
    fn dropped_caches_leave_and_the_pool_is_bounded() {
        let root = MemoryTracker::root("process", 0);
        let pool = CachePool::new(0);
        let keep: Vec<Arc<dyn Reclaimable>> = (0..MAX_CACHES)
            .map(|_| Tracked::new(6400, &root) as Arc<dyn Reclaimable>)
            .collect();
        for (i, c) in keep.iter().enumerate() {
            assert!(pool.register(format!("c{i}"), c));
        }
        let extra: Arc<dyn Reclaimable> = Tracked::new(6400, &root);
        assert!(!pool.register("extra", &extra), "bounded");
        drop(keep);
        assert_eq!(pool.stats().caches, 0);
        assert!(pool.register("extra", &extra));
        assert_eq!(pool.caches()[0].name, "extra");
    }

    /// A reservation failing at the process budget makes the caches give
    /// way; one from the cache region itself never does; one failing at
    /// its own region's limit does not either.
    #[test]
    fn failed_reservations_reclaim_from_the_caches() {
        let root = MemoryTracker::root("process", 100_000);
        let cache = root.child("cache", 0);
        cache.set_reclaim_exempt();
        let query = root.child("query", 90_000);
        let a = Tracked::new(64 * 1000, &cache);
        fill(&a, 0, 10_000, 10);
        let held = a.held_bytes();
        assert!(held > 60_000);
        let pool = CachePool::new(20_000);
        pool.register("a", &(Arc::clone(&a) as Arc<dyn Reclaimable>));
        assert!(root.set_reclaimer(Arc::clone(&pool) as Arc<dyn Reclaimer>));

        // 70,000 for a query: the caches shrink by the shortfall.
        query.try_reserve(70_000).unwrap();
        assert_eq!(root.used(), 70_000 + a.held_bytes());
        assert!(
            a.held_bytes() <= 30_000 && a.held_bytes() >= 20_000,
            "{}",
            a.held_bytes()
        );
        // The cache cannot grow back into the query's memory, and its own
        // reservations never reclaim.
        assert!(!a.put(1_000_000, 20_000));
        let s = pool.stats();
        assert_eq!(s.reclaims, 1);
        // Beyond the minimum: the query fails, with the caches at minimum.
        let err = query.try_reserve(15_000).unwrap_err();
        assert!(err.to_string().contains("MEMORY_LIMIT_EXCEEDED"), "{err}");
        assert!(a.held_bytes() <= 20_000);
        // Its own limit (90,000) is not the cache's to fix.
        let before = pool.stats().reclaims;
        query.release(70_000);
        while pool.relax() {}
        fill(&a, 0, 10_000, 10);
        assert!(query.try_reserve(95_000).is_err());
        assert_eq!(pool.stats().reclaims, before);
    }
}
