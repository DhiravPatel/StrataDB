//! Query plan cache (spec VIII.16, STRATA-SYS-16-001/004): parsed and
//! planned queries keyed by their tokens ([`PlanKey`]), so a repeated query
//! skips parsing and planning, also when it is written with other white
//! space, comments or keyword case.
//!
//! - **Store.** A [`ShardedLru`] (64 shards, a lock per shard) bounded by
//!   entries and bytes. Texts above [`MAX_TEXT_BYTES`] are not cached.
//! - **Why the tokens are a safe key.** A plan depends only on what the
//!   parser reads, and texts with one key read the same: literals, names and
//!   the case of output aliases are part of it. The whole key is compared,
//!   not only its hash. Tenant scoping is applied when the plan runs, through
//!   the tenant's snapshot, so cached plans are shared across tenants without
//!   leaking data.
//! - **What is not shared.** The text itself: a hit carries the text of its
//!   own request, to which its pagination cursors are bound.
//! - **Per-fingerprint hit ratios** (top 100 by lookups) for operators.
//!   Counters are sharded by fingerprint and bounded per shard, so a hit
//!   takes no global lock.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use stratadb_common::cache::ShardedLru;
use stratadb_query::{Fingerprint, PlanKey, Prepared};

/// Longer query texts are planned every time (not cached).
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
const FP_SHARDS: usize = 64;
/// Fingerprints tracked per shard (4,096 in all).
const FP_PER_SHARD: usize = 64;

#[derive(Debug, Clone)]
struct FpStat {
    normalized: String,
    hits: u64,
    misses: u64,
}

/// One fingerprint in [`PlanCache::top`].
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FingerprintHits {
    pub fingerprint: String,
    pub normalized: String,
    pub hits: u64,
    pub misses: u64,
    pub hit_ratio: f64,
}

/// The server's plan cache.
#[derive(Debug)]
pub struct PlanCache {
    lru: ShardedLru<PlanKey, Arc<Prepared>>,
    fps: Vec<Mutex<HashMap<u64, FpStat>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl PlanCache {
    /// At most `entries` plans and `bytes` bytes; zero disables caching.
    pub fn new(entries: usize, bytes: usize) -> Self {
        Self {
            lru: ShardedLru::new(entries, bytes),
            fps: (0..FP_SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.lru.enabled()
    }

    fn count(&self, fp: &Fingerprint, hit: bool) {
        let mut m = lock(&self.fps[(fp.hash as usize) % FP_SHARDS]);
        if !m.contains_key(&fp.hash) && m.len() >= FP_PER_SHARD {
            // Make room: forget the least-used fingerprint of this shard.
            if let Some(k) = m
                .iter()
                .min_by_key(|(_, s)| s.hits + s.misses)
                .map(|(k, _)| *k)
            {
                m.remove(&k);
            }
        }
        let e = m.entry(fp.hash).or_insert_with(|| FpStat {
            normalized: fp.normalized.chars().take(200).collect(),
            hits: 0,
            misses: 0,
        });
        if hit {
            e.hits += 1;
        } else {
            e.misses += 1;
        }
    }

    /// The cached plan of `sql`, whose key is `key` (`None`: the lexer
    /// rejects it), timed as a parse of the lookup's duration.
    pub fn get(&self, sql: &str, key: Option<&PlanKey>, fp: &Fingerprint) -> Option<Prepared> {
        if !self.enabled() {
            return None;
        }
        let started = Instant::now();
        // The parser refuses a longer text, whatever its tokens.
        let key = key.filter(|_| sql.len() <= MAX_TEXT_BYTES);
        let hit = key.and_then(|k| self.lru.get(k));
        self.count(fp, hit.is_some());
        hit.map(|p| p.cached(sql, started.elapsed()))
    }

    /// Remember a freshly planned query.
    pub fn insert(&self, sql: &str, key: PlanKey, prepared: &Prepared) {
        if self.enabled() && sql.len() <= MAX_TEXT_BYTES {
            let bytes = prepared.approx_bytes() + key.heap_bytes();
            // The text is the request's, not the plan's: none is kept.
            let plan = Arc::new(prepared.cached("", Duration::ZERO));
            self.lru.insert(key, plan, bytes);
        }
    }

    pub fn stats(&self) -> stratadb_common::cache::CacheStats {
        self.lru.stats()
    }

    /// The `n` most looked-up fingerprints with their hit ratios.
    pub fn top(&self, n: usize) -> Vec<FingerprintHits> {
        let mut all: Vec<FingerprintHits> = self
            .fps
            .iter()
            .flat_map(|m| {
                lock(m)
                    .iter()
                    .map(|(k, s)| FingerprintHits {
                        fingerprint: format!("{k:016x}"),
                        normalized: s.normalized.clone(),
                        hits: s.hits,
                        misses: s.misses,
                        hit_ratio: s.hits as f64 / (s.hits + s.misses).max(1) as f64,
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        all.sort_by(|a, b| {
            (b.hits + b.misses)
                .cmp(&(a.hits + a.misses))
                .then(a.fingerprint.cmp(&b.fingerprint))
        });
        all.truncate(n);
        all
    }

    /// Prometheus text (`strata_plan_cache_*`).
    pub fn render(&self, out: &mut String) {
        use std::fmt::Write as _;
        let s = self.stats();
        for (name, kind, help, v) in [
            (
                "hits_total",
                "counter",
                "Plan cache lookups that found a plan.",
                s.hits as f64,
            ),
            (
                "misses_total",
                "counter",
                "Plan cache lookups that parsed and planned.",
                s.misses as f64,
            ),
            (
                "insertions_total",
                "counter",
                "Plans added to the cache.",
                s.insertions as f64,
            ),
            (
                "evictions_total",
                "counter",
                "Plans evicted (LRU within a shard).",
                s.evictions as f64,
            ),
            ("entries", "gauge", "Plans cached.", s.entries as f64),
            (
                "bytes",
                "gauge",
                "Approximate bytes of cached plans.",
                s.bytes as f64,
            ),
        ] {
            let _ = writeln!(out, "# HELP strata_plan_cache_{name} {help}\n# TYPE strata_plan_cache_{name} {kind}\nstrata_plan_cache_{name} {v}");
        }
        s.hit_seconds.render(
            out,
            "strata_plan_cache_hit_seconds",
            "Lookup latency of plan cache hits.",
            "",
            true,
        );
        let _ = writeln!(out, "# HELP strata_plan_cache_fingerprint_hit_ratio Hit ratio of the 100 most looked-up query fingerprints.\n# TYPE strata_plan_cache_fingerprint_hit_ratio gauge");
        for f in self.top(100) {
            let _ = writeln!(
                out,
                "strata_plan_cache_fingerprint_hit_ratio{{fingerprint=\"{}\"}} {}",
                f.fingerprint, f.hit_ratio
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn prep(sql: &str) -> Prepared {
        stratadb_query::parse(sql, &stratadb_query::QueryOptions::default())
            .unwrap()
            .plan()
            .unwrap()
    }

    fn get(c: &PlanCache, sql: &str) -> Option<Prepared> {
        let (fp, key) = stratadb_query::identify(sql);
        c.get(sql, key.as_ref(), &fp)
    }

    fn insert(c: &PlanCache, sql: &str) {
        let (_, key) = stratadb_query::identify(sql);
        c.insert(sql, key.unwrap(), &prep(sql));
    }

    #[test]
    fn repeated_queries_hit_and_fingerprints_are_ranked() {
        let c = PlanCache::new(1000, 1 << 20);
        let sql = "SELECT count(*) FROM logs WHERE severity = 'ERROR'";
        assert!(get(&c, sql).is_none());
        insert(&c, sql);
        for _ in 0..3 {
            assert!(get(&c, sql).is_some());
        }
        let other = "SELECT count(*) FROM logs WHERE severity = 'WARN'";
        // Same shape, different literal: same fingerprint, a separate plan.
        let fp = |s| stratadb_query::fingerprint(s).hash;
        assert_eq!(fp(sql), fp(other));
        assert!(get(&c, other).is_none());
        let s = c.stats();
        assert_eq!((s.hits, s.misses, s.entries), (3, 2, 1));
        let top = c.top(10);
        assert_eq!(top.len(), 1);
        assert_eq!((top[0].hits, top[0].misses), (3, 2));
        let mut text = String::new();
        c.render(&mut text);
        assert!(text.contains("strata_plan_cache_hits_total 3"));
        assert!(text.contains("strata_plan_cache_fingerprint_hit_ratio{fingerprint="));
    }

    /// Only the way a query is written may differ between a hit and the plan
    /// it gets: that plan equals the one the text itself has.
    #[test]
    fn a_hit_has_the_plan_of_its_own_text() {
        let c = PlanCache::new(1000, 1 << 20);
        let base = "SELECT service AS Name, count(*) FROM logs WHERE service = 'a' AND attributes['K'] > 1 GROUP BY service ORDER BY Name";
        insert(&c, base);
        for same in [
            "select service as Name, COUNT(*) from logs where service = 'a' and attributes['K'] > 1 group by service order by Name",
            "SELECT\tservice AS Name,count( * )\nFROM logs -- all\n WHERE service='a' AND attributes['K']>1 GROUP BY service ORDER BY Name",
        ] {
            let hit = get(&c, same).unwrap_or_else(|| panic!("planned again: {same}"));
            assert_eq!(format!("{:?}", hit.plan()), format!("{:?}", prep(same).plan()));
        }
        for other in [
            // The case of an alias is the output's name.
            base.replace("AS Name", "AS NAME")
                .replace("BY Name", "BY NAME"),
            base.replace("'a'", "'A'"),
            base.replace("'a'", "'a '"),
            base.replace("['K']", "['k']"),
            base.replace("> 1", "> 1.0"),
            base.replace("> 1", "> '1'"),
            base.replace("> 1", "> -1"),
            base.replace("GROUP BY service ORDER", "GROUP BY \"service\" ORDER"),
            format!("EXPLAIN {base}"),
        ] {
            assert!(get(&c, &other).is_none(), "shares a plan: {other}");
        }
        // Not a query, though it reads like one up to its last token.
        assert!(get(&c, &format!("{base};;")).is_none());
        // A text the parser refuses for its length does not hit either.
        let long = format!("{base}{}", " ".repeat(MAX_TEXT_BYTES));
        assert!(get(&c, &long).is_none());
    }

    #[test]
    fn disabled_and_oversized() {
        let off = PlanCache::new(0, 0);
        let sql = "SELECT 1 FROM logs";
        insert(&off, sql);
        assert!(get(&off, sql).is_none());
        let c = PlanCache::new(10, 1 << 20);
        // (The parser refuses texts this long anyway; the cache must not
        // keep one either.)
        let long = "x".repeat(MAX_TEXT_BYTES + 1);
        let (_, key) = stratadb_query::identify(&long);
        c.insert(&long, key.unwrap(), &prep(sql));
        assert_eq!(c.stats().entries, 0);
    }
}
