//! Bounded, durable write deduplication (spec §7.3, ticket G-006).
//!
//! # Contract (documented in docs/api/ingestion.md, ADR-0019 and ADR-0073)
//! * Scope: `(tenant, key)`. Keys are 1–128 visible ASCII characters.
//! * A retry with the same key and the same request digest within the window
//!   returns the **original** receipt and stores nothing (`duplicate = true`).
//! * The same key with a different digest is rejected (`already_exists`).
//! * A concurrent request with a key that is still being committed gets a
//!   retryable `unavailable` error.
//! * Survives restart: keys travel in the WAL record (type 2) and, after a
//!   flush, in the footer extension (tag 1) of the segment holding the rows.
//! * Bounded: entries older than the window are forgotten; under capacity
//!   pressure the tenants with the most keys lose their own oldest ones early
//!   (counted in stats; see [`DedupIndex`]). Beyond that, delivery is
//!   at-least-once. This is **not** global exactly-once.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{Error, ErrorKind, Result, TenantId};

/// Segment footer extension tag for idempotency metadata.
pub const EXT_IDEMPOTENCY: u16 = 1;
const RECORD_VERSION: u8 = 1;
pub const MAX_KEY_BYTES: usize = 128;
/// Largest settings a server accepts. A tool that rewrites the segments of a
/// data directory without knowing the server's settings uses these, so that it
/// drops no key which the server still wants.
pub const MAX_WINDOW: Duration = Duration::from_secs(7 * 24 * 3600);
pub const MAX_KEYS: usize = 5_000_000;

/// A client-supplied idempotency key with the digest of the request content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyKey {
    key: String,
    digest: [u8; 32],
}

impl IdempotencyKey {
    /// `digest` must be computed by the caller over the client request bytes
    /// (not the encoded events, which include server-assigned ingest times).
    pub fn new(key: impl Into<String>, digest: [u8; 32]) -> Result<Self> {
        let key = key.into();
        if key.is_empty()
            || key.len() > MAX_KEY_BYTES
            || !key.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return Err(Error::invalid_input(format!(
                "idempotency key must be 1..={MAX_KEY_BYTES} visible ASCII characters"
            )));
        }
        Ok(Self { key, digest })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
}

/// Persisted description of one idempotent batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchMeta {
    pub key: String,
    pub digest: [u8; 32],
    pub commit_seq: u64,
    pub accepted: u32,
    pub committed_ms: i64,
}

/// WAL payload for `RecordType::IdempotentEventBatch`.
pub fn encode_record(key: &IdempotencyKey, committed_ms: i64, batch_payload: &[u8]) -> Vec<u8> {
    let mut e = Encoder::with_capacity(batch_payload.len() + 64);
    e.put_u8(RECORD_VERSION);
    e.put_str(&key.key);
    e.put_raw(&key.digest);
    e.put_ivarint(committed_ms);
    e.put_raw(batch_payload);
    e.into_inner()
}

/// Split a type-2 WAL payload into (key, digest, committed_ms, batch payload).
pub fn decode_record(payload: &[u8]) -> Result<(String, [u8; 32], i64, &[u8])> {
    let mut d = Decoder::new(payload, "idempotent WAL record");
    let v = d.get_u8()?;
    if v != RECORD_VERSION {
        return Err(Error::FormatVersion {
            what: "idempotent WAL record",
            found: u32::from(v),
            supported: RECORD_VERSION.to_string(),
        });
    }
    let key = d.get_string(MAX_KEY_BYTES)?;
    let mut digest = [0u8; 32];
    digest.copy_from_slice(d.get_raw(32)?);
    let committed_ms = d.get_ivarint()?;
    let rest = d.get_raw(d.remaining())?;
    Ok((key, digest, committed_ms, rest))
}

pub fn encode_extension(metas: &[BatchMeta]) -> Vec<u8> {
    let mut e = Encoder::new();
    e.put_uvarint(metas.len() as u64);
    for m in metas {
        e.put_str(&m.key);
        e.put_raw(&m.digest);
        e.put_uvarint(m.commit_seq);
        e.put_uvarint(u64::from(m.accepted));
        e.put_ivarint(m.committed_ms);
    }
    e.into_inner()
}

pub fn decode_extension(b: &[u8]) -> Result<Vec<BatchMeta>> {
    let mut d = Decoder::new(b, "idempotency extension");
    let n = d.get_len(1 << 24, 36)?;
    let mut out = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        let key = d.get_string(MAX_KEY_BYTES)?;
        let mut digest = [0u8; 32];
        digest.copy_from_slice(d.get_raw(32)?);
        let commit_seq = d.get_uvarint()?;
        let accepted = u32::try_from(d.get_uvarint()?)
            .map_err(|_| Error::corruption("idempotency extension", "accepted overflows u32"))?;
        out.push(BatchMeta {
            key,
            digest,
            commit_seq,
            accepted,
            committed_ms: d.get_ivarint()?,
        });
    }
    d.expect_end()?;
    Ok(out)
}

/// What the index knows of a committed key.
#[derive(Debug, Clone, Copy)]
struct Commit {
    digest: [u8; 32],
    commit_seq: u64,
    accepted: u32,
    committed_ms: i64,
}

#[derive(Debug, Clone, Copy)]
enum Slot {
    InFlight,
    Committed(Commit),
}

/// Outcome of [`DedupIndex::reserve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reservation {
    /// No prior commit; the caller must `complete` or `abort`.
    Reserved,
    /// Already committed with the same digest.
    Duplicate(BatchMeta),
}

/// How many keys of a tenant were lost to the level and are still within the
/// window, by commit time: (first, newest, how many) for an eighth of the window
/// each. They count until the newest of theirs expires.
#[derive(Debug, Default)]
struct Lost {
    spans: VecDeque<(i64, i64, usize)>,
    keys: usize,
}

impl Lost {
    fn add(&mut self, committed_ms: i64, keys: usize, span_ms: i64) {
        self.keys += keys;
        if let Some((first, newest, n)) = self.spans.back_mut() {
            if committed_ms < first.saturating_add(span_ms) {
                *newest = committed_ms.max(*newest);
                *n += keys;
                return;
            }
        }
        self.spans.push_back((committed_ms, committed_ms, keys));
    }

    fn expire(&mut self, cutoff: i64) {
        while let Some(&(_, newest, n)) = self.spans.front() {
            if newest >= cutoff {
                break;
            }
            self.keys -= n;
            self.spans.pop_front();
        }
    }

    fn newest(&self) -> Option<i64> {
        self.spans.iter().map(|s| s.1).max()
    }
}

/// The keys of one tenant.
#[derive(Debug, Default)]
struct TenantKeys {
    slots: HashMap<Arc<str>, Slot>,
    /// The committed ones with their commit times, oldest first. That is by
    /// commit number: the clock may be set back, and then a new key must not
    /// be the first to go.
    order: VecDeque<(u64, i64, Arc<str>)>,
    lost: Lost,
}

impl TenantKeys {
    /// Add a committed key. Returns what it replaces.
    fn commit(&mut self, key: &str, c: Commit) -> Option<Slot> {
        let key = match self.slots.get_key_value(key) {
            Some((k, _)) => Arc::clone(k),
            None => key.into(),
        };
        let old = self.slots.insert(Arc::clone(&key), Slot::Committed(c));
        if let Some(Slot::Committed(o)) = old {
            self.unlist(o.commit_seq);
        }
        // Commits complete almost in order.
        let mut i = self.order.len();
        while i > 0 && self.order[i - 1].0 > c.commit_seq {
            i -= 1;
        }
        self.order.insert(i, (c.commit_seq, c.committed_ms, key));
        old
    }

    fn unlist(&mut self, commit_seq: u64) {
        if let Ok(i) = self.order.binary_search_by_key(&commit_seq, |e| e.0) {
            self.order.remove(i);
        }
    }

    /// Forget the oldest committed key. Returns its commit time.
    fn forget_oldest(&mut self) -> Option<i64> {
        let (_, ms, key) = self.order.pop_front()?;
        self.slots.remove(&key);
        Some(ms)
    }

    /// Forget the keys committed before `cutoff`. Those committed after the
    /// clock was set back go with the ones before them.
    fn expire(&mut self, cutoff: i64) {
        while self.order.front().is_some_and(|e| e.1 < cutoff) {
            self.forget_oldest();
        }
        self.lost.expire(cutoff);
    }

    /// Forget `key` if it was committed before `cutoff`.
    fn expire_key(&mut self, key: &str, cutoff: i64) {
        if let Some(&Slot::Committed(c)) = self.slots.get(key) {
            if c.committed_ms < cutoff {
                self.unlist(c.commit_seq);
                self.slots.remove(key);
            }
        }
    }

    /// The tenant's keys within the window: at least as many as are on disk.
    fn count(&self) -> usize {
        self.order.len() + self.lost.keys
    }

    fn is_empty(&self) -> bool {
        self.slots.is_empty() && self.lost.keys == 0
    }
}

/// In-memory index of recent idempotency keys.
///
/// # Capacity
/// All tenants together keep at most `max_keys` committed keys (keys being
/// committed come on top; there is at most one per write in progress). When
/// that is exceeded, `level` is set: the largest number of keys per tenant
/// with which the total fits. A tenant over it loses its own oldest keys, then
/// and with every further commit, and the others lose nothing. So the newest
/// `max_keys / n` keys of each of the `n` tenants with keys within the window
/// (less 1/64, see [`DedupIndex::make_room`]) stay for the whole window
/// whatever the others send; with more tenants than keys, the newest key of the
/// tenants that committed last. The level rises again as keys expire
/// ([`DedupIndex::sweep`]).
///
/// # Recovery
/// Every key of the window is on disk, also those lost to `level`, but not
/// that they were lost. [`Recovery`] sets the level from all of them
/// and so must not end up with a lower one, which would forget a key that was
/// remembered before the restart. It cannot, because the level here allows for
/// the lost keys too: `charged`, what the tenants would keep of all their keys
/// within the window with this level, is at most `max_keys`. (Only when the
/// clock was set back can a tenant have forgotten more than its oldest keys.
/// Then the recovered index may know fewer, but never less than the shares.)
#[derive(Debug)]
pub struct DedupIndex {
    window_ms: i64,
    max_keys: usize,
    tenants: HashMap<TenantId, TenantKeys>,
    committed: usize,
    in_flight: usize,
    /// Most committed keys a tenant may have.
    level: usize,
    /// Sum of [`TenantKeys::count`], each at most `level`.
    charged: usize,
    /// Commit time of the newest key lost by a tenant that has no other, which
    /// is not in `tenants` any more. The level is 1 while it is in the window.
    dropped_ms: i64,
    /// When expired keys of all tenants were last removed.
    swept_ms: i64,
    pub evictions: u64,
}

impl DedupIndex {
    pub fn new(window_ms: i64, max_keys: usize) -> Self {
        Self {
            window_ms,
            max_keys: max_keys.max(1),
            tenants: HashMap::new(),
            committed: 0,
            in_flight: 0,
            level: usize::MAX,
            charged: 0,
            dropped_ms: i64::MIN,
            swept_ms: i64::MIN,
            evictions: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.committed + self.in_flight
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn cutoff(&self, now_ms: i64) -> i64 {
        now_ms.saturating_sub(self.window_ms)
    }

    /// Keys kept when room is made: a 64th less than allowed, so that it does
    /// not have to be made for every commit.
    fn target(&self) -> usize {
        self.max_keys - self.max_keys / 64
    }

    /// Change the keys of `tenant`, if it has any, and the totals with them.
    fn update<R>(
        &mut self,
        tenant: &TenantId,
        change: impl FnOnce(&mut TenantKeys) -> R,
    ) -> Option<R> {
        let k = self.tenants.get_mut(tenant)?;
        self.committed -= k.order.len();
        self.charged -= k.count().min(self.level);
        let r = change(k);
        self.committed += k.order.len();
        self.charged += k.count().min(self.level);
        Some(r)
    }

    fn set_level(&mut self, level: usize) {
        self.level = level;
        self.charged = self.tenants.values().map(|k| k.count().min(level)).sum();
    }

    /// The level with which the keys of all tenants add up to `total`.
    fn level_for(&self, total: usize) -> usize {
        let mut counts: Vec<usize> = self.tenants.values().map(TenantKeys::count).collect();
        counts.sort_unstable();
        level(&counts, total).max(1)
    }

    /// Forget the expired keys of all tenants, which may let the level rise.
    fn sweep(&mut self, now_ms: i64) {
        let cutoff = self.cutoff(now_ms);
        self.swept_ms = now_ms;
        let committed = &mut self.committed;
        self.tenants.retain(|_, k| {
            *committed -= k.order.len();
            k.expire(cutoff);
            *committed += k.order.len();
            !k.is_empty()
        });
        let level = if self.level == usize::MAX || self.dropped_ms >= cutoff {
            self.level
        } else {
            self.level.max(self.level_for(self.target()))
        };
        self.set_level(level);
    }

    /// Sweep from time to time.
    fn tick(&mut self, now_ms: i64) {
        let every = (self.window_ms / 256).clamp(1_000, 300_000);
        if now_ms >= self.swept_ms.saturating_add(every) {
            self.sweep(now_ms);
        }
    }

    fn lose_oldest(&mut self, tenant: &TenantId) {
        let span_ms = self.window_ms / 8;
        let lost = self.update(tenant, |k| {
            let ms = k.forget_oldest()?;
            k.lost.add(ms, 1, span_ms);
            Some(())
        });
        if lost.flatten().is_some() {
            self.evictions += 1;
        }
    }

    /// Bring the total down to `max_keys`, if it is above, by lowering the
    /// level to where `target` keys remain. Visits every tenant; a target below
    /// `max_keys` makes that rare.
    fn make_room(&mut self, now_ms: i64, target: usize) {
        if self.charged <= self.max_keys {
            return;
        }
        self.sweep(now_ms);
        if self.charged <= target {
            return;
        }
        self.set_level(self.level_for(target));
        let over: Vec<(TenantId, usize)> = self
            .tenants
            .iter()
            .filter(|(_, k)| k.order.len() > self.level)
            .map(|(t, k)| (t.clone(), k.order.len() - self.level))
            .collect();
        for (tenant, n) in over {
            for _ in 0..n {
                self.lose_oldest(&tenant);
            }
            if let Some(k) = self.tenants.get_mut(&tenant) {
                k.slots.shrink_to(self.level.saturating_mul(2));
                k.order.shrink_to(self.level.saturating_mul(2));
            }
        }
        if self.charged > target {
            // More tenants than keys: those that committed last keep theirs.
            let mut oldest: Vec<(u64, TenantId)> = self
                .tenants
                .iter()
                .filter_map(|(t, k)| k.order.front().map(|e| (e.0, t.clone())))
                .collect();
            oldest.sort_unstable_by_key(|e| e.0);
            for (_, tenant) in oldest.iter().take(self.committed.saturating_sub(target)) {
                self.lose_oldest(tenant);
            }
            let dropped_ms = &mut self.dropped_ms;
            self.tenants.retain(|_, k| {
                if k.slots.is_empty() {
                    *dropped_ms = (*dropped_ms).max(k.lost.newest().unwrap_or(i64::MIN));
                }
                !k.slots.is_empty()
            });
            self.set_level(self.level);
        }
    }

    pub fn reserve(
        &mut self,
        tenant: &TenantId,
        key: &IdempotencyKey,
        now_ms: i64,
    ) -> Result<Reservation> {
        self.tick(now_ms);
        let cutoff = self.cutoff(now_ms);
        self.update(tenant, |k| {
            k.expire(cutoff);
            k.expire_key(key.key(), cutoff);
        });
        if let Some(k) = self.tenants.get(tenant) {
            match k.slots.get(key.key()) {
                Some(Slot::Committed(c)) if c.digest == key.digest => {
                    return Ok(Reservation::Duplicate(BatchMeta {
                        key: key.key.clone(),
                        digest: c.digest,
                        commit_seq: c.commit_seq,
                        accepted: c.accepted,
                        committed_ms: c.committed_ms,
                    }));
                }
                Some(Slot::Committed(_)) => {
                    return Err(Error::new(
                        ErrorKind::AlreadyExists,
                        "idempotency key was already used with a different request body",
                    ))
                }
                Some(Slot::InFlight) => {
                    return Err(Error::unavailable(
                        "a request with this idempotency key is still being committed; retry",
                    ))
                }
                None => {}
            }
        }
        self.tenants
            .entry(tenant.clone())
            .or_default()
            .slots
            .insert(key.key().into(), Slot::InFlight);
        self.in_flight += 1;
        Ok(Reservation::Reserved)
    }

    pub fn abort(&mut self, tenant: &TenantId, key: &IdempotencyKey) {
        let Some(k) = self.tenants.get_mut(tenant) else {
            return;
        };
        if matches!(k.slots.get(key.key()), Some(Slot::InFlight)) {
            k.slots.remove(key.key());
            self.in_flight -= 1;
        }
        if k.is_empty() {
            self.tenants.remove(tenant);
        }
    }

    pub fn complete(&mut self, tenant: &TenantId, meta: BatchMeta) {
        self.tick(meta.committed_ms);
        if self.insert(tenant, &meta) > self.level {
            self.lose_oldest(tenant);
        }
        self.make_room(meta.committed_ms, self.target());
    }

    /// Add a committed key; returns how many the tenant has.
    fn insert(&mut self, tenant: &TenantId, m: &BatchMeta) -> usize {
        let commit = Commit {
            digest: m.digest,
            commit_seq: m.commit_seq,
            accepted: m.accepted,
            committed_ms: m.committed_ms,
        };
        if !self.tenants.contains_key(tenant) {
            self.tenants.insert(tenant.clone(), TenantKeys::default());
        }
        let done = self.update(tenant, |k| (k.commit(&m.key, commit), k.order.len()));
        let Some((old, kept)) = done else {
            return 0;
        };
        if let Some(Slot::InFlight) = old {
            self.in_flight -= 1;
        }
        kept
    }
}

/// The largest number of keys per tenant with which `counts` (ascending) add up
/// to at most `total`, tenants with fewer keeping what they have.
fn level(counts: &[usize], total: usize) -> usize {
    let mut left = total;
    for (i, &c) in counts.iter().enumerate() {
        let share = left / (counts.len() - i);
        if c > share {
            return share;
        }
        left -= c;
    }
    usize::MAX
}

/// Keep the newest `max` keys of a tenant, newest first. A key that is there
/// twice (lost and used again) counts once, with its last commit.
pub fn keep_newest(metas: &mut Vec<BatchMeta>, max: usize) {
    metas.sort_by_key(|m| Reverse(m.commit_seq));
    let mut seen = HashSet::new();
    metas.retain(|m| seen.len() < max && seen.insert(m.key.clone()));
}

/// Builds the index at startup from the keys found in the WAL and the segment
/// footers, in any order. The result answers for every key as the index before
/// the restart, or remembers a key which that one had lost for its capacity.
/// There may be many more keys on disk than the index holds: those that cannot
/// end up in it are dropped along the way.
#[derive(Debug)]
pub struct Recovery {
    index: DedupIndex,
    cutoff: i64,
    /// With the number and the newest commit time of those dropped.
    found: HashMap<TenantId, (Vec<BatchMeta>, usize, i64)>,
    count: usize,
    thin_at: usize,
}

impl Recovery {
    pub fn new(window_ms: i64, max_keys: usize, now_ms: i64) -> Self {
        let index = DedupIndex::new(window_ms, max_keys);
        Self {
            cutoff: index.cutoff(now_ms),
            found: HashMap::new(),
            count: 0,
            thin_at: index.max_keys.saturating_mul(2),
            index,
        }
    }

    pub fn add(&mut self, tenant: &TenantId, m: BatchMeta) {
        if m.committed_ms < self.cutoff {
            return;
        }
        match self.found.get_mut(tenant) {
            Some((v, ..)) => v.push(m),
            None => {
                let found = (vec![m], 0, i64::MIN);
                self.found.insert(tenant.clone(), found);
            }
        }
        self.count += 1;
        if self.count > self.thin_at {
            self.thin();
            self.thin_at = self.count.max(self.index.max_keys).saturating_mul(2);
        }
    }

    /// Drop what is beyond the level for the keys found so far. More keys only
    /// lower the level, so none of these can be in the index.
    fn thin(&mut self) {
        for (v, ..) in self.found.values_mut() {
            keep_newest(v, usize::MAX);
        }
        let mut counts: Vec<usize> = self.found.values().map(|(v, n, _)| v.len() + n).collect();
        counts.sort_unstable();
        let level = level(&counts, self.index.max_keys).max(1);
        self.count = 0;
        for (v, dropped, newest_ms) in self.found.values_mut() {
            for m in v.iter().skip(level) {
                *dropped += 1;
                *newest_ms = m.committed_ms.max(*newest_ms);
            }
            v.truncate(level);
            v.shrink_to_fit();
            self.count += v.len();
        }
    }

    pub fn finish(mut self, now_ms: i64) -> DedupIndex {
        self.thin();
        let mut ix = self.index;
        for (tenant, (metas, dropped, newest_ms)) in &self.found {
            for m in metas.iter().rev() {
                ix.insert(tenant, m);
            }
            if *dropped > 0 {
                ix.update(tenant, |k| k.lost.add(*newest_ms, *dropped, 0));
            }
        }
        ix.make_room(now_ms, ix.max_keys);
        // Those were lost, and counted, before the restart.
        ix.evictions = 0;
        ix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recover(
        window_ms: i64,
        max_keys: usize,
        found: impl IntoIterator<Item = (TenantId, BatchMeta)>,
        now_ms: i64,
    ) -> DedupIndex {
        let mut r = Recovery::new(window_ms, max_keys, now_ms);
        for (tenant, m) in found {
            r.add(&tenant, m);
            assert!(r.count <= 2 * max_keys.max(r.found.len()) + 1, "bounded");
        }
        r.finish(now_ms)
    }

    fn t() -> TenantId {
        TenantId::new("t").unwrap()
    }

    fn k(s: &str, d: u8) -> IdempotencyKey {
        IdempotencyKey::new(s, [d; 32]).unwrap()
    }

    fn meta(key: &str, d: u8, seq: u64, ms: i64) -> BatchMeta {
        BatchMeta {
            key: key.into(),
            digest: [d; 32],
            commit_seq: seq,
            accepted: 3,
            committed_ms: ms,
        }
    }

    #[test]
    fn key_validation() {
        assert!(IdempotencyKey::new("", [0; 32]).is_err());
        assert!(IdempotencyKey::new("a b", [0; 32]).is_err());
        assert!(IdempotencyKey::new("x".repeat(129), [0; 32]).is_err());
        assert!(IdempotencyKey::new("req-1:abc", [0; 32]).is_ok());
    }

    #[test]
    fn reserve_complete_duplicate_conflict() {
        let mut ix = DedupIndex::new(1000, 10);
        assert_eq!(
            ix.reserve(&t(), &k("a", 1), 0).unwrap(),
            Reservation::Reserved
        );
        assert_eq!(
            ix.reserve(&t(), &k("a", 1), 0).unwrap_err().kind(),
            ErrorKind::Unavailable
        );
        ix.complete(&t(), meta("a", 1, 5, 0));
        assert_eq!(
            ix.reserve(&t(), &k("a", 1), 10).unwrap(),
            Reservation::Duplicate(meta("a", 1, 5, 0))
        );
        assert_eq!(
            ix.reserve(&t(), &k("a", 2), 10).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        // Other tenants are independent.
        let other = TenantId::new("u").unwrap();
        assert_eq!(
            ix.reserve(&other, &k("a", 2), 10).unwrap(),
            Reservation::Reserved
        );
        ix.abort(&other, &k("a", 2));
        assert_eq!(
            ix.reserve(&other, &k("a", 2), 10).unwrap(),
            Reservation::Reserved
        );
    }

    #[test]
    fn window_and_capacity() {
        let mut ix = DedupIndex::new(100, 2);
        ix.complete(&t(), meta("a", 1, 1, 0));
        ix.complete(&t(), meta("b", 1, 2, 50));
        ix.complete(&t(), meta("c", 1, 3, 60)); // evicts "a" (capacity)
        assert_eq!(ix.evictions, 1);
        assert_eq!(
            ix.reserve(&t(), &k("a", 9), 60).unwrap(),
            Reservation::Reserved
        );
        ix.abort(&t(), &k("a", 9));
        // At t=155, "b" (50) is expired, "c" (60) is not.
        assert_eq!(
            ix.reserve(&t(), &k("b", 9), 155).unwrap(),
            Reservation::Reserved
        );
        assert!(matches!(
            ix.reserve(&t(), &k("c", 1), 155).unwrap(),
            Reservation::Duplicate(_)
        ));
        // Expired recovered entries are skipped.
        let mut ix = recover(100, 2, [(t(), meta("old", 1, 9, 0))], 1000);
        assert!(ix.is_empty());
        assert_eq!(
            ix.reserve(&t(), &k("old", 2), 1000).unwrap(),
            Reservation::Reserved
        );
    }

    fn known(ix: &mut DedupIndex, tenant: &TenantId, key: &str, now: i64) -> bool {
        let r = ix.reserve(tenant, &k(key, 1), now).unwrap();
        if r == Reservation::Reserved {
            ix.abort(tenant, &k(key, 1));
        }
        r != Reservation::Reserved
    }

    #[test]
    fn a_busy_tenant_loses_its_own_keys_and_not_those_of_others() {
        let (busy, quiet) = (t(), TenantId::new("quiet").unwrap());
        let mut ix = DedupIndex::new(1_000_000, 1000);
        for i in 0..400 {
            ix.complete(&quiet, meta(&format!("q{i}"), 1, i, i as i64));
        }
        for i in 0..5000u64 {
            ix.complete(&busy, meta(&format!("b{i}"), 1, 1000 + i, 1000 + i as i64));
            assert!(ix.len() <= 1000);
        }
        for i in 0..400 {
            assert!(known(&mut ix, &quiet, &format!("q{i}"), 7000), "q{i}");
        }
        // The busy one has what the other leaves, less a 64th of all.
        let kept = |ix: &mut DedupIndex, i: u64| known(ix, &busy, &format!("b{i}"), 7000);
        assert!(kept(&mut ix, 4999) && kept(&mut ix, 5000 - 585));
        assert!(!kept(&mut ix, 5000 - 586));
        assert_eq!(ix.evictions, 5000 - 585);
        // When the others' keys are gone it may use the whole again, once the
        // keys it lost are gone too.
        let late = 10_000 + 1_000_000;
        for i in 0..1000u64 {
            ix.complete(&busy, meta(&format!("c{i}"), 1, 9000 + i, late + i as i64));
        }
        assert!(known(&mut ix, &busy, "c0", late + 1000));
        assert!(!known(&mut ix, &busy, "b4000", late + 1000));
    }

    /// A clock that is set back makes a tenant at its limit lose its oldest
    /// keys all the same, not those it commits from then on; and a tenant keeps
    /// its share across a restart too.
    #[test]
    fn a_clock_set_back_costs_no_new_keys() {
        let mut x = 88172645463325252u64;
        let mut below = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut lost = 0;
        for round in 0..200 {
            let window = 1000 * (100 + below(400) as i64);
            let max = 1 + below(150) as usize;
            let n = 1 + below(12);
            let tenants: Vec<TenantId> = (0..n)
                .map(|i| TenantId::new(format!("t{i}")).unwrap())
                .collect();
            let mut ix = DedupIndex::new(window, max);
            let mut disk = Vec::new();
            // The latest time that was seen since a key was committed, by number.
            let mut latest = Vec::new();
            let mut now = 10_000_000i64;
            for seq in 0..500u64 {
                now += 1000 * below(3) as i64;
                if below(100) == 0 {
                    now -= below(window as u64) as i64;
                }
                latest.push(now);
                let t = &tenants[below(n) as usize];
                let name = format!("k{seq}");
                assert!(!known(&mut ix, t, &name, now));
                // The time is taken before the number, by several at once.
                let m = meta(&name, 1, seq, now - below(3) as i64);
                disk.push((t.clone(), m.clone()));
                ix.complete(t, m);
                assert!(ix.len() <= max, "round {round}");
                assert!(known(&mut ix, t, &name, now), "round {round}: {seq}");
            }
            lost += ix.evictions;
            for i in (1..latest.len()).rev() {
                latest[i - 1] = latest[i].max(latest[i - 1]);
            }
            let mut again = recover(window, max, disk.iter().rev().cloned(), now);
            for ix in [&mut ix, &mut again] {
                for t in &tenants {
                    let newest = disk.iter().rev().filter(|(of, _)| of == t);
                    for (rank, (_, m)) in newest.enumerate() {
                        let known = known(ix, t, &m.key, now);
                        if m.committed_ms < now - window {
                            assert!(!known, "round {round}: {t} {rank} is too old");
                        } else if m.committed_ms >= latest[m.commit_seq as usize] - window
                            && rank < (max - max / 64) / n as usize
                        {
                            assert!(known, "round {round}: {t} {rank} is within the share");
                        }
                    }
                }
            }
        }
        assert!(lost > 10_000, "{lost}");
    }

    /// One burst of another tenant costs a busy one its keys only as long as
    /// the burst is within the window, though it never stops losing some.
    #[test]
    fn the_share_grows_again_when_other_tenants_stop() {
        let (busy, other) = (t(), TenantId::new("other").unwrap());
        let mut ix = DedupIndex::new(1_000_000, 640);
        for i in 0..500 {
            ix.complete(&other, meta(&format!("o{i}"), 1, i, i as i64));
        }
        // 1000 keys per window, more than there can be.
        for i in 1..=3000u64 {
            let now = 1000 * i as i64;
            ix.complete(&busy, meta(&format!("b{i}"), 1, 1000 + i, now));
            let kept = ix.tenants[&busy].order.len();
            match i {
                640..=1000 => assert_eq!(kept, 315, "{i}"),
                1330.. => assert!(kept >= 630, "{i}: {kept}"),
                _ => {}
            }
        }
        assert!(ix.len() <= 640);
    }

    /// What many tenants had, one after the other, is given back.
    #[test]
    fn a_tenant_that_lost_most_keys_frees_their_memory() {
        let mut ix = DedupIndex::new(1_000_000, 6400);
        let mut seq = 0;
        for i in 0..50 {
            let tenant = TenantId::new(format!("t{i}")).unwrap();
            for _ in 0..6400 {
                seq += 1;
                ix.complete(&tenant, meta(&format!("k{seq}"), 1, seq, seq as i64));
            }
        }
        assert!(ix.len() <= 6400);
        let slots: usize = ix.tenants.values().map(|k| k.slots.capacity()).sum();
        let order: usize = ix.tenants.values().map(|k| k.order.capacity()).sum();
        assert!(slots <= 4 * 6400 && order <= 4 * 6400, "{slots} {order}");
    }

    #[test]
    fn more_tenants_than_keys_keep_the_latest() {
        let mut ix = DedupIndex::new(1000, 10);
        let tenant = |i: u64| TenantId::new(format!("t{i}")).unwrap();
        for i in 0..25 {
            ix.complete(&tenant(i), meta("k", 1, i, i as i64));
            assert!(ix.len() <= 10);
        }
        for i in 0..25 {
            assert_eq!(known(&mut ix, &tenant(i), "k", 30), i >= 15, "{i}");
        }
        assert_eq!(level(&[1, 1, 5, 9], 10), 4);
        assert_eq!(level(&[1, 1, 4, 4], 10), usize::MAX);
        assert_eq!(level(&[3, 3], 1), 0);
        assert_eq!(level(&[], 1), usize::MAX);
    }

    /// Keys lost by tenants that have no other, and keys that were lost before
    /// a restart, still hold the level down: a (second) restart finds them all.
    #[test]
    fn lost_keys_count_when_their_tenant_or_the_index_is_gone() {
        let tenant = |s: &str, i: u64| TenantId::new(format!("{s}{i}")).unwrap();
        let recovers = |ix: &mut DedupIndex, max, disk: &[(TenantId, BatchMeta)], now| {
            let mut again = recover(1_000_000, max, disk.iter().cloned(), now);
            for (t, m) in disk {
                if known(ix, t, &m.key, now) {
                    assert!(known(&mut again, t, &m.key, now), "{t} {}", m.key);
                }
            }
        };
        // One tenant more than keys; then the last one sends two more.
        let mut disk = Vec::new();
        let mut ix = DedupIndex::new(1_000_000, 128);
        let last = (0..129).map(|i| (i, i, i as i64));
        for (i, seq, ms) in last.chain([(128, 129, 10_000), (128, 130, 10_001)]) {
            disk.push((tenant("t", i), meta(&format!("k{seq}"), 1, seq, ms)));
            ix.complete(&tenant("t", i), disk[seq as usize].1.clone());
        }
        recovers(&mut ix, 128, &disk, 10_001);

        // A busy tenant is cut to a tenth by nine others and a restart. When
        // theirs have expired, another tenant comes.
        let mut disk = Vec::new();
        for seq in 0..390u64 {
            let (t, ms) = match seq {
                0..90 => (tenant("quiet", seq % 9), 0),
                _ => (tenant("busy", 0), 500_000),
            };
            disk.push((t, meta(&format!("k{seq}"), 1, seq, ms + seq as i64)));
        }
        let mut ix = recover(1_000_000, 100, disk.iter().cloned(), 500_400);
        assert!(known(&mut ix, &tenant("quiet", 0), "k0", 500_400));
        for seq in 390..470u64 {
            let m = meta(&format!("k{seq}"), 1, seq, 1_100_000 + seq as i64);
            ix.complete(&tenant("new", 0), m.clone());
            disk.push((tenant("new", 0), m));
        }
        recovers(&mut ix, 100, &disk, 1_100_470);
    }

    /// Whatever the tenants send, at any time: the bound holds, a tenant within
    /// its share loses nothing, and an index recovered from everything on disk
    /// remembers what this one does, also after several restarts.
    #[test]
    fn random_histories_recover_to_the_same_answers() {
        let mut x = 88172645463325252u64;
        let mut below = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let (mut lost, mut compared) = (0, 0);
        for round in 0..300 {
            let window = 1000 * (50 + below(400) as i64);
            let max = 1 + below(150) as usize;
            let n = 1 + below(12);
            let tenant = |i: u64| TenantId::new(format!("t{i}")).unwrap();
            let mut ix = DedupIndex::new(window, max);
            let mut disk: Vec<(TenantId, BatchMeta)> = Vec::new();
            let mut now = 0i64;
            let mut busiest = 0;
            for seq in 0..800u64 {
                now += 1000 * below(3) as i64 + if below(100) == 0 { window / 3 } else { 0 };
                if below(50) == 0 {
                    busiest = below(n);
                }
                let t = tenant(if below(3) == 0 { below(n) } else { busiest });
                // Some keys are used again after they were forgotten.
                let name = format!("k{}", if below(5) == 0 { below(seq + 1) } else { seq });
                if ix.reserve(&t, &k(&name, 1), now).unwrap() == Reservation::Reserved {
                    let m = meta(&name, 1, seq, now);
                    disk.push((t.clone(), m.clone()));
                    ix.complete(&t, m);
                    assert!(ix.len() <= max, "round {round}");
                    let kept = ix.tenants.values().map(|k| k.order.len());
                    assert_eq!(kept.sum::<usize>(), ix.committed);
                    let charged = ix.tenants.values().map(|k| k.count().min(ix.level));
                    assert_eq!(charged.sum::<usize>(), ix.charged);
                }
                if seq % 200 != 199 {
                    continue;
                }
                // Restart. Segments are read in no particular order.
                let mut found = disk.clone();
                for i in 1..found.len() {
                    found.swap(i, below(i as u64 + 1) as usize);
                }
                let mut again = recover(window, max, found, now);
                assert!(again.len() <= max && again.evictions == 0);
                let share = (max - max / 64) / n as usize;
                let mut newest: HashMap<&TenantId, usize> = HashMap::new();
                let mut seen = std::collections::HashSet::new();
                for (t, m) in disk.iter().rev() {
                    if !seen.insert((t, &m.key)) || m.committed_ms < now - window {
                        continue;
                    }
                    let before = ix.reserve(t, &k(&m.key, 1), now).unwrap();
                    let rank = newest.entry(t).or_default();
                    *rank += 1;
                    if before == Reservation::Reserved {
                        ix.abort(t, &k(&m.key, 1));
                        assert!(*rank > share, "round {round}: {t} {rank}");
                        continue;
                    }
                    assert_eq!(again.reserve(t, &k(&m.key, 1), now).unwrap(), before);
                    compared += 1;
                }
                lost += ix.evictions;
                ix = again;
            }
        }
        assert!(lost > 10_000 && compared > 5_000, "{lost} {compared}");
    }

    #[test]
    fn codecs_roundtrip_and_reject_garbage() {
        let m = vec![meta("a", 1, 7, -5), meta("bb", 2, 9, 1 << 40)];
        assert_eq!(decode_extension(&encode_extension(&m)).unwrap(), m);
        let rec = encode_record(&k("key", 3), 42, b"batch");
        let (key, d, ms, rest) = decode_record(&rec).unwrap();
        assert_eq!(
            (key.as_str(), d, ms, rest),
            ("key", [3; 32], 42, &b"batch"[..])
        );
        for cut in 0..rec.len() - 5 {
            assert!(decode_record(&rec[..cut]).is_err());
        }
        assert!(decode_extension(&[5]).is_err());
    }
}
