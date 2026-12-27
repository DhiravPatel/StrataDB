//! Compaction (spec §16), and the primitive it shares with retention
//! ([`super::retention`]), upgrades and index rebuilds: [`Shared::rewrite`].
//!
//! # Safety protocol (spec §16.3)
//! 1. Inputs stay committed and query-visible while the output is built.
//! 2. The output is written durably (tmp + fsync + rename + dir fsync) and
//!    fully verified by reading it back.
//! 3. One manifest commit atomically removes the inputs, adds the output, and
//!    records the inputs as `obsolete_segments`.
//! 4. The visible segment set is swapped under the state lock, so a snapshot
//!    sees either all inputs or the output — never both, never neither.
//! 5. An obsolete file is deleted only when no snapshot still holds its
//!    handle; after a crash, recovery deletes recorded obsolete files.
//!
//! Crash before step 3: the output id is >= the durable `next_segment_id`
//! (all maintenance and flushes are serialized by the manifest lock), so
//! recovery deletes it as an orphan and the inputs remain authoritative.
//! Crash after step 3: the output is committed; inputs are deleted on open.
//!
//! # Bounded work (ADR-0071)
//! A merge group is limited by the background memory region, so that it can
//! run at all; the manifest lock is held for one rewrite at a time; and the
//! read and CPU budgets are waited for between rewrites, without a lock.

use std::collections::BTreeSet;

use stratadb_common::cpu::thread_cpu_time;
use stratadb_common::memory::Reservation;
use stratadb_common::state::{MergeState, Tracker};
use stratadb_segment::index_memory::{IndexKinds, IndexLoad};
use stratadb_segment::{EventRef, SegmentRows, StoredRow};

use super::*;
use crate::budget::MaintenanceCounters;
use crate::manifest::{ObsoleteSegment, RetentionPolicy};

/// Compaction policy.
#[derive(Debug, Clone)]
pub struct CompactionOptions {
    pub enabled: bool,
    /// Merge only when a tenant has at least this many small segments.
    pub min_inputs: usize,
    pub max_inputs: usize,
    /// Segments smaller than this are compaction candidates.
    pub small_segment_bytes: u64,
    /// Stop adding inputs once their total size would exceed this.
    pub target_segment_bytes: u64,
}

impl Default for CompactionOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            min_inputs: 4,
            max_inputs: 32,
            small_segment_bytes: 16 * 1024 * 1024,
            target_segment_bytes: 64 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionReport {
    pub groups: usize,
    pub inputs: usize,
    pub outputs: usize,
    pub rows: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub obsolete_deleted: usize,
    /// Groups postponed because the background memory region was full, or too
    /// small for the segments of a tenant.
    pub deferred_for_memory: usize,
    /// Groups made smaller to fit the background memory region.
    pub split_for_memory: usize,
    /// The pass ended early because foreground work waited: there may be more
    /// to do.
    pub paused: bool,
}

/// Result of [`Shared::upgrade`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpgradeReport {
    /// Segments per on-disk format version before the run.
    pub versions_before: BTreeMap<u16, usize>,
    /// Segments to rewrite (older format, or plaintext while encryption is on).
    pub segments_to_upgrade: usize,
    pub segments_upgraded: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub dry_run: bool,
}

/// What an upgrade would do, and the segments it would rewrite: older formats,
/// and plaintext ones when `encrypt`.
pub(super) fn upgrade_plan(
    segs: &[Arc<SegmentHandle>],
    encrypt: bool,
) -> (UpgradeReport, Vec<Arc<SegmentHandle>>) {
    let mut report = UpgradeReport {
        dry_run: true,
        ..Default::default()
    };
    let mut old = Vec::new();
    for s in segs {
        *report
            .versions_before
            .entry(s.entry.segment_format_version)
            .or_insert(0) += 1;
        if s.entry.segment_format_version < stratadb_segment::FORMAT_VERSION
            || (encrypt && !s.reader.is_sealed())
        {
            report.segments_to_upgrade += 1;
            report.bytes_before += s.entry.file_bytes;
            old.push(Arc::clone(s));
        }
    }
    (report, old)
}

/// Index filters of one segment.
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentIndexes {
    pub segment_id: u64,
    pub tenant: TenantId,
    pub rows: u64,
    pub bloom_fields: Vec<String>,
    pub bloom_bytes: usize,
    pub ngram_fields: Vec<String>,
    pub ngram_bytes: usize,
    /// Fields with column statistics (ADR-0048), and their decoded size.
    pub stats_fields: usize,
    pub stats_bytes: usize,
    /// Fields with value distributions (ADR-0049), and their decoded size.
    pub sketch_fields: usize,
    pub sketch_bytes: usize,
    /// Present when verified.
    pub check: Option<IndexCheck>,
}

/// Result of verifying one segment's filters against its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexCheck {
    /// Filters missing a value stored in the segment: queries could skip
    /// matching rows. Must be empty.
    pub false_negatives: Vec<String>,
    /// The stored filters are byte-identical to what the current
    /// configuration builds from the rows (false = stale settings).
    pub current: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexRebuildReport {
    pub segments_checked: usize,
    pub segments_stale: usize,
    pub segments_unsound: usize,
    pub segments_rebuilt: usize,
    pub dry_run: bool,
}

pub(super) struct Rewritten {
    pub output: Option<Arc<SegmentHandle>>,
    pub rows_kept: u64,
    pub rows_dropped: u64,
}

/// What the memory of a rewrite depends on, added up over its inputs.
#[derive(Debug, Clone, Copy, Default)]
struct RewriteLoad {
    /// Every input row decoded: encoded payload with header overhead, plus
    /// the row structs.
    rows_bytes: u64,
    index: IndexLoad,
}

impl RewriteLoad {
    fn of(h: &SegmentHandle) -> Self {
        let f = h.reader.footer();
        let payload: u64 = f.columns.iter().map(|c| c.raw_len).sum::<u64>()
            + f.shredded.iter().map(|c| c.raw_len).sum::<u64>();
        let structs = f
            .row_count
            .saturating_mul(std::mem::size_of::<StoredRow>() as u64);
        Self {
            rows_bytes: payload.saturating_mul(3).saturating_add(structs),
            index: IndexLoad::of_footer(f),
        }
    }

    fn plus(self, o: Self) -> Self {
        Self {
            rows_bytes: self.rows_bytes.saturating_add(o.rows_bytes),
            index: self.index.plus(o.index),
        }
    }

    fn of_all(inputs: &[Arc<SegmentHandle>]) -> Self {
        let each = inputs.iter().map(|h| Self::of(h));
        each.fold(Self::default(), Self::plus)
    }

    fn bytes(self, kinds: &IndexKinds) -> u64 {
        self.rows_bytes
            .saturating_add(self.index.memory_bytes(kinds))
    }
}

pub(super) fn is_memory_limit(e: &Error) -> bool {
    e.to_string().contains("MEMORY_LIMIT_EXCEEDED")
}

/// Files deleted of `n` obsolete ones before foreground work goes first. A pass
/// can replace more than one file, so under steady ingest, where a flush is
/// always due, a fixed number would let them pile up: with a share, what is
/// left stays at a few times what one pass replaces.
fn reclaim_at_least(n: usize) -> usize {
    (n / 8).max(64)
}

/// One merge: segments of a tenant, oldest first, and their file bytes.
type MergeGroup = (TenantId, Vec<Arc<SegmentHandle>>, u64);

impl Shared {
    /// Rewrite `inputs` (one tenant, all currently committed) into at most one
    /// segment holding the rows for which `keep` is true. Caller holds the
    /// manifest lock, passed as `man`.
    pub(super) fn rewrite(
        &self,
        man: &mut Manifest,
        tenant: &TenantId,
        inputs: &[Arc<SegmentHandle>],
        keep: &dyn Fn(&EventRef<'_>) -> bool,
    ) -> Result<Rewritten> {
        self.check_healthy()?;
        let mut life = Tracker::new(MergeState::Planned);
        let input_ids: BTreeSet<u64> = inputs.iter().map(|h| h.entry.id).collect();
        if inputs.iter().any(|h| &h.entry.tenant != tenant)
            || input_ids
                .iter()
                .any(|id| !man.segments.iter().any(|s| s.id == *id))
        {
            return Err(Error::internal(
                "rewrite inputs must be committed segments of one tenant",
            ));
        }
        // Every input row is held in memory during the rewrite, and then the
        // index builders: reserve both on the background region first (spec
        // VIII.5.2 merge_memory_limit).
        let kinds = self.opts.index_kinds();
        let load = RewriteLoad::of_all(inputs);
        let _mem = match &self.opts.background_memory {
            Some(t) => match Reservation::new(t, load.bytes(&kinds), Duration::ZERO) {
                Ok(r) => Some(r),
                Err(e) => {
                    life.to(MergeState::Skipped, "background memory is full");
                    return Err(e);
                }
            },
            None => None,
        };
        life.to(MergeState::Reserved, "memory reserved");
        life.to(MergeState::Running, "rewriting");
        let life = &mut life;
        let out = (|| -> Result<Rewritten> {
            let mut segments = Vec::with_capacity(inputs.len());
            let mut metas = Vec::new();
            for h in inputs {
                segments.push(SegmentRows::read(&h.reader)?);
                if let Some(x) = h.reader.footer().extension(idempotency::EXT_IDEMPOTENCY) {
                    metas.extend(idempotency::decode_extension(&x.data)?);
                }
            }
            let total: usize = segments.iter().map(SegmentRows::len).sum();
            let mut rows: Vec<RowRef<'_>> = Vec::with_capacity(total);
            rows.extend(
                segments
                    .iter()
                    .flat_map(SegmentRows::iter)
                    .filter(|r| keep(&r.event)),
            );
            let rows_kept = rows.len() as u64;
            let now_ms = time::now_unix_millis();
            let window =
                i64::try_from(self.opts.idempotency_window.as_millis()).unwrap_or(i64::MAX);
            metas.retain(|m| m.committed_ms >= now_ms.saturating_sub(window));
            // No more than these are ever remembered.
            if metas.len() > self.opts.idempotency_max_keys {
                idempotency::keep_newest(&mut metas, self.opts.idempotency_max_keys);
            }
            metas.sort_by_key(|m| m.commit_seq);

            let mut next = man.clone();
            let mut output = None;
            if !rows.is_empty() {
                let id = man.next_segment_id;
                let path = segment_path(&self.dir, tenant, id);
                // The rows themselves may need more than their footers told.
                let more = IndexLoad::of_rows(&rows)
                    .memory_bytes(&kinds)
                    .saturating_sub(load.index.memory_bytes(&kinds));
                let _more = self.hold_background_memory(more);
                let extensions = self.segment_extensions(&rows, &metas);
                let created_ms = now_ms;
                // Paced by the rewrite throttle (ADR-0059), which steps aside
                // while a flush waits for the manifest lock held here, or
                // is due and waits for this thread, or the engine closes.
                let why = std::cell::Cell::new(None);
                let bypass = || {
                    let r = if self.foreground_work_waits() {
                        Some(crate::throttle::Bypass::ForegroundWaiting)
                    } else if self.closing.load(Ordering::Acquire) {
                        Some(crate::throttle::Bypass::Closing)
                    } else {
                        None
                    };
                    why.set(r);
                    r.is_some()
                };
                let ws = stratadb_segment::write_segment_throttled(
                    &*self.opts.io_engine(),
                    &path,
                    id,
                    tenant,
                    &mut rows,
                    created_ms,
                    extensions,
                    &self.segment_write_options(),
                    self.keys.as_deref(),
                    Some(&stratadb_segment::WriteThrottle {
                        limiter: self.merge.limiter(),
                        bypass: &bypass,
                    }),
                )?;
                if let (true, Some(w)) = (ws.throttle_bypassed, why.get()) {
                    self.merge.record_bypass(w);
                }
                // Not needed for the read-back below: free the inputs' rows.
                drop(rows);
                drop(segments);
                failpoint::hit("compaction::after_output_write")?;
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
                    lineage: input_ids.iter().copied().collect(),
                };
                let handle = match open_segment(
                    &self.dir,
                    &entry,
                    true,
                    self.keys.as_deref(),
                    &self.opts.io_engine(),
                ) {
                    Ok(h) => h.tracked(self.opts.cache_memory.as_ref(), self.column_cache.as_ref()),
                    Err(e) => {
                        let _ = fsutil::remove_if_exists(&path);
                        return Err(e);
                    }
                };
                next.next_segment_id = id + 1;
                next.segments.push(entry);
                output = Some(Arc::new(handle));
            }
            life.to(MergeState::Written, "output durable");
            self.replace_segments(
                man,
                next,
                inputs,
                output.as_slice(),
                "compaction::after_manifest_commit",
            )?;
            life.to(MergeState::Committed, "manifest committed");
            Ok(Rewritten {
                output,
                rows_kept,
                rows_dropped: total as u64 - rows_kept,
            })
        })();
        if let Err(e) = &out {
            // After WRITTEN the outcome is the manifest's (the engine is
            // failed on an indeterminate commit); only a running task fails.
            if life.state() == MergeState::Running {
                life.to(MergeState::Failed, &e.to_string());
                // The next rewrite, perhaps of another tenant, takes the same
                // id. An output left here would then look allocated, and
                // recovery would quarantine it: its rows would never expire.
                let path = segment_path(&self.dir, tenant, man.next_segment_id);
                if let Err(re) = fsutil::remove_if_exists(&path) {
                    tracing::warn!(error = %re, file = %path.display(), "could not remove unpublished segment");
                }
            }
        }
        out
    }

    /// Replace the committed segments `inputs` by `outputs` (whose entries
    /// `next` already has), which may be none: commit `next` without them,
    /// recording them as obsolete, then swap the visible set. This is the only
    /// place where a segment leaves the manifest; its file is deleted later,
    /// by [`Self::reclaim_obsolete`] or by recovery.
    pub(super) fn replace_segments(
        &self,
        man: &mut Manifest,
        mut next: Manifest,
        inputs: &[Arc<SegmentHandle>],
        outputs: &[Arc<SegmentHandle>],
        committed: &str,
    ) -> Result<()> {
        let ids: BTreeSet<u64> = inputs.iter().map(|h| h.entry.id).collect();
        next.version = man.version + 1;
        next.segments.retain(|s| !ids.contains(&s.id));
        next.obsolete_segments
            .extend(inputs.iter().map(|h| ObsoleteSegment {
                id: h.entry.id,
                tenant: h.entry.tenant.clone(),
            }));
        if let Err(e) = next.commit_with(&self.dir, self.keys.as_deref(), &*self.opts.io_engine()) {
            let e = Error::indeterminate(format!("manifest commit failed during rewrite: {e}"));
            self.fail(&e);
            return Err(e);
        }
        *man = next;
        if let Err(e) = failpoint::hit(committed) {
            let e = Error::indeterminate(e.to_string());
            self.fail(&e);
            return Err(e);
        }
        let mut st = self.state.lock();
        let tenants: BTreeSet<&TenantId> = inputs.iter().map(|h| &h.entry.tenant).collect();
        for tenant in tenants {
            if let Some(list) = st.by_tenant.get_mut(tenant) {
                Arc::make_mut(list).retain(|s| !ids.contains(&s.entry.id));
                if list.is_empty() {
                    st.by_tenant.remove(tenant);
                }
            }
        }
        st.add_segments(outputs.iter().cloned());
        let now = Instant::now();
        st.obsolete
            .extend(inputs.iter().map(|h| (Arc::clone(h), now)));
        self.publish(&st);
        Ok(())
    }

    /// Track memory that is needed now whatever the background region has
    /// left: a flush that waited for room would stop ingest (ADR-0071).
    pub(super) fn hold_background_memory(&self, bytes: u64) -> Option<Reservation> {
        let t = self.opts.background_memory.as_ref()?;
        (bytes > 0).then(|| Reservation::forced(t, bytes))
    }

    /// Delete obsolete segment files that no snapshot references any more,
    /// then drop them from the manifest's obsolete list. With `may_stop` it
    /// ends early when foreground work waits, but not before
    /// [`reclaim_at_least`] files are gone.
    pub(super) fn reclaim_obsolete(&self, man: &mut Manifest, may_stop: bool) -> Result<usize> {
        self.reclaim_obsolete_after(man, self.opts.old_segments_lifetime, may_stop)
    }

    /// [`Self::reclaim_obsolete`] of files obsolete for at least `lifetime`.
    pub(super) fn reclaim_obsolete_after(
        &self,
        man: &mut Manifest,
        lifetime: Duration,
        may_stop: bool,
    ) -> Result<usize> {
        let mut deletable: Vec<(Arc<SegmentHandle>, Instant)> = {
            let mut st = self.state.lock();
            // Unreferenced (only this list holds it) and old enough
            // (STRATA-SYS-17-004). Once encryption is on, a replaced
            // plaintext segment is not kept for the lifetime: it would leave
            // readable data on disk after an encryption upgrade (ADR-0024).
            let encrypted = self.keys.is_some();
            let (del, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut st.obsolete)
                .into_iter()
                .partition(|(h, at)| {
                    Arc::strong_count(h) == 1
                        && (at.elapsed() >= lifetime || (encrypted && !h.reader.is_sealed()))
                });
            st.obsolete = keep;
            del
        };
        if deletable.is_empty() {
            return Ok(0);
        }
        let mut dirs = BTreeSet::new();
        let at_least = reclaim_at_least(deletable.len());
        for i in 0..deletable.len() {
            if may_stop && i >= at_least && self.must_yield() {
                // The rest is still on record, here and in the manifest.
                self.state.lock().obsolete.extend(deletable.drain(i..));
                break;
            }
            let h = &deletable[i].0;
            let path = segment_path(&self.dir, &h.entry.tenant, h.entry.id);
            if let Err(e) = fsutil::remove_if_exists(&path) {
                // Back on the list, eligible again at the next reclamation.
                let due = Instant::now()
                    .checked_sub(lifetime)
                    .unwrap_or_else(Instant::now);
                self.state
                    .lock()
                    .obsolete
                    .extend(deletable.iter().map(|(h, _)| (Arc::clone(h), due)));
                return Err(e);
            }
            failpoint::hit("compaction::after_delete_obsolete")?;
            dirs.insert(tenant_dir(&self.dir, &h.entry.tenant));
        }
        for d in &dirs {
            fsutil::fsync_dir(d)?;
        }
        let gone: BTreeSet<u64> = deletable.iter().map(|(h, _)| h.entry.id).collect();
        let mut next = man.clone();
        next.version += 1;
        next.obsolete_segments.retain(|o| !gone.contains(&o.id));
        if let Err(e) = next.commit_with(&self.dir, self.keys.as_deref(), &*self.opts.io_engine()) {
            let e = Error::indeterminate(format!("manifest commit failed after deletion: {e}"));
            self.fail(&e);
            return Err(e);
        }
        *man = next;
        self.counters
            .segments_deleted
            .fetch_add(gone.len() as u64, Ordering::Relaxed);
        Ok(gone.len())
    }

    /// Work that goes before a rewrite: a caller waiting for the manifest
    /// lock, or an automatic flush that is due (ADR-0059).
    fn foreground_work_waits(&self) -> bool {
        self.foreground_waiting.load(Ordering::Acquire) > 0 || self.flush_due()
    }

    /// A pass ends here: foreground work waits, or the engine closes.
    pub(super) fn must_yield(&self) -> bool {
        self.foreground_work_waits() || self.closing.load(Ordering::Acquire)
    }

    /// Wait until the budgets have been paid for earlier rewrites; the caller
    /// holds no lock. False when the pass must end first.
    pub(super) fn within_budget(&self) -> bool {
        if !self.budget.is_limited() {
            return true;
        }
        if self.merges_behind() {
            self.budget.suspend();
            return true;
        }
        self.budget.wait(&|| self.must_yield())
    }

    /// Whether some tenant has more small segments than one merge can take.
    fn merges_behind(&self) -> bool {
        let c = &self.opts.compaction;
        let view = self.view.load();
        c.enabled
            && view.by_tenant.values().any(|l| {
                let small = l.iter().filter(|s| self.is_merge_candidate(s));
                small.count() > c.max_inputs.max(2)
            })
    }

    /// The most memory a rewrite can ever get.
    fn rewrite_memory_limit(&self) -> u64 {
        let t = self.opts.background_memory.as_ref();
        t.and_then(|t| t.lowest_limit()).unwrap_or(u64::MAX)
    }

    /// Small, and two of its kind fit the background region: a segment that
    /// does not would stop its tenant's merges for good.
    fn is_merge_candidate(&self, s: &SegmentHandle) -> bool {
        s.entry.file_bytes < self.opts.compaction.small_segment_bytes
            && RewriteLoad::of(s).bytes(&self.opts.index_kinds()) <= self.rewrite_memory_limit() / 2
    }

    /// At most one merge group per tenant, each small enough for the
    /// background memory region.
    fn merge_plan(&self, report: &mut CompactionReport) -> Vec<MergeGroup> {
        let c = &self.opts.compaction;
        let min_inputs = c.min_inputs.max(2);
        let by_tenant = self.state.lock().by_tenant.clone();
        let mut small: Vec<(TenantId, Vec<Arc<SegmentHandle>>)> = by_tenant
            .into_iter()
            .map(|(tenant, segs)| {
                let small = segs
                    .iter()
                    .filter(|s| s.entry.file_bytes < c.small_segment_bytes);
                let small = small.cloned().collect::<Vec<_>>();
                (tenant, small)
            })
            .filter(|(_, small)| small.len() >= min_inputs)
            .collect();
        // Longest backlog first, counted before the group limits below:
        // passes that keep ending early still reach every tenant.
        small.sort_by(|(a, x), (b, y)| y.len().cmp(&x.len()).then_with(|| a.cmp(b)));
        let (kinds, room) = (self.opts.index_kinds(), self.rewrite_memory_limit());
        let mut plan = Vec::new();
        for (tenant, mut cands) in small {
            cands.retain(|s| self.is_merge_candidate(s));
            if cands.len() < min_inputs {
                Tracker::new(MergeState::Planned)
                    .to(MergeState::Skipped, "background memory is too small");
                tracing::debug!(tenant = %tenant, "compaction deferred: segments too large for the background memory region");
                report.deferred_for_memory += 1;
                continue;
            }
            cands.sort_by_key(|s| s.entry.min_seq);
            let mut group = Vec::new();
            let (mut bytes, mut load) = (0u64, RewriteLoad::default());
            for s in cands {
                if group.len() >= c.max_inputs
                    || (group.len() >= 2 && bytes + s.entry.file_bytes > c.target_segment_bytes)
                {
                    break;
                }
                let own = RewriteLoad::of(&s);
                let mut with = load.plus(own);
                if with.bytes(&kinds) > room {
                    if group.len() >= 2 {
                        report.split_for_memory += 1;
                        break;
                    }
                    // Two can need more than the sum of what each needs (many
                    // keys in one, many rows in the other). Start again here,
                    // or the oldest would end every group of this tenant.
                    group.clear();
                    (bytes, with) = (0, own);
                }
                load = with;
                bytes += s.entry.file_bytes;
                group.push(s);
            }
            if group.len() >= 2 {
                plan.push((tenant, group, bytes));
            } else {
                report.deferred_for_memory += 1;
            }
        }
        plan
    }

    /// One compaction pass: at most one merge group per tenant, fewer when
    /// foreground work waits. A group that fails does not stop the others; the
    /// first error is returned at the end.
    pub(super) fn compact(&self) -> Result<CompactionReport> {
        self.check_healthy()?;
        let mut report = CompactionReport::default();
        let mut failed = None;
        // The groups are used up here: any handle clone kept alive would look
        // like a reader pin to `reclaim_obsolete`.
        let mut plan = VecDeque::from(self.merge_plan(&mut report));
        while let Some((tenant, group, bytes)) = plan.pop_front() {
            // The next pass takes the remaining groups.
            if (report.groups > 0 && self.must_yield()) || !self.within_budget() {
                report.paused = true;
                break;
            }
            let cpu = thread_cpu_time();
            let mut read = 0;
            match self.merge(&tenant, group, bytes, &mut read, &mut report) {
                Ok(true) => {}
                // Another pass was here first: see what it left.
                Ok(false) if plan.is_empty() && report.groups == 0 => {
                    plan = self.merge_plan(&mut report).into();
                }
                Ok(false) => {}
                Err(e) => {
                    self.check_healthy()?;
                    tracing::error!(tenant = %tenant, error = %e, "merge failed");
                    failed.get_or_insert(e);
                }
            }
            self.budget
                .charge(read, thread_cpu_time().saturating_sub(cpu));
        }
        let m = &self.maintenance;
        MaintenanceCounters::add(&m.paused, usize::from(report.paused));
        MaintenanceCounters::add(&m.deferred_for_memory, report.deferred_for_memory);
        MaintenanceCounters::add(&m.split_for_memory, report.split_for_memory);
        report.obsolete_deleted = self.reclaim_obsolete(&mut self.manifest.lock(), true)?;
        failed.map_or(Ok(report), Err)
    }

    /// Merge one group of `bytes` under the manifest lock; `read` is what it
    /// read of them. False: another rewrite replaced a part of it since the
    /// plan was made.
    fn merge(
        &self,
        tenant: &TenantId,
        group: Vec<Arc<SegmentHandle>>,
        bytes: u64,
        read: &mut u64,
        report: &mut CompactionReport,
    ) -> Result<bool> {
        let mut man = self.manifest.lock();
        let committed = |h: &Arc<SegmentHandle>| man.segments.iter().any(|s| s.id == h.entry.id);
        if !group.iter().all(committed) {
            return Ok(false);
        }
        // The output can be as large as the inputs until they are deleted.
        if let Err(e) = self.check_disk(bytes) {
            Tracker::new(MergeState::Planned).to(MergeState::Skipped, "not enough disk space");
            tracing::warn!(error = %e, "skipping compaction: not enough disk space");
            return Ok(true);
        }
        let r = match self.rewrite(&mut man, tenant, &group, &|_| true) {
            Err(e) if is_memory_limit(&e) => {
                tracing::debug!(error = %e, "compaction deferred: background memory is full");
                report.deferred_for_memory += 1;
                return Ok(true);
            }
            r => {
                *read = bytes;
                r?
            }
        };
        report.groups += 1;
        report.inputs += group.len();
        report.rows += r.rows_kept;
        report.bytes_in += bytes;
        if let Some(o) = &r.output {
            report.outputs += 1;
            report.bytes_out += o.entry.file_bytes;
        }
        self.counters.compactions.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Rewrite every segment older than the current format (spec §30.2).
    /// Each segment is rewritten with the crash-safe `rewrite` protocol, so
    /// an interrupted upgrade leaves a consistent mix of versions.
    ///
    /// With encryption on, no event data may stay in the clear (ADR-0024):
    /// 1. flush: rows only the WAL holds go to a sealed segment;
    /// 2. rewrite plaintext segments and delete the replaced files;
    /// 3. delete the WAL segments the durable manifest covers.
    ///
    /// An engine opened with a key appends to a new, encrypted WAL segment, so
    /// step 3 leaves no plaintext one. A crash leaves a subset of the old
    /// files; the next upgrade deletes them.
    pub(super) fn upgrade(&self, dry_run: bool) -> Result<UpgradeReport> {
        self.check_healthy()?;
        let encrypt = self.keys.is_some();
        if encrypt && !dry_run {
            self.flush()?;
        }
        let mut man = self.manifest.lock();
        let (mut report, old) = upgrade_plan(&self.state.lock().all_segments(), encrypt);
        if dry_run {
            return Ok(report);
        }
        report.dry_run = false;
        for seg in old {
            // Old and new copies coexist until the old one is reclaimed.
            self.check_disk(seg.entry.file_bytes)?;
            let tenant = seg.entry.tenant.clone();
            let r = self.rewrite(&mut man, &tenant, &[seg], &|_| true)?;
            report.segments_upgraded += 1;
            report.bytes_after += r.output.as_ref().map_or(0, |o| o.entry.file_bytes);
        }
        self.reclaim_obsolete(&mut man, false)?;
        if encrypt {
            self.seal_manifest(&mut man)?;
            failpoint::hit("upgrade::before_wal_reclaim")?;
            // `flush` does this only after flushing rows, and only logs that a
            // file could not be deleted.
            self.wal.reclaim_through(man.flushed_through_seq)?;
            // Also when `flush` deleted them all but could not sync the directory.
            fsutil::fsync_dir(&self.dir.join(WAL_DIR))?;
        }
        Ok(report)
    }

    /// Commit the manifest again if the one on disk is in the clear, or under an
    /// older data key: nothing else was committed since encryption was turned
    /// on, or the key rotated (an empty database).
    pub(super) fn seal_manifest(&self, man: &mut Manifest) -> Result<()> {
        use stratadb_crypto::container::Header;
        let raw = crate::manifest::read_raw(&self.dir)?;
        let active = self.keys.as_ref().map(|k| k.active().0);
        if Header::decode(&raw, "MANIFEST").is_ok_and(|h| Some(h.dek_id) == active) {
            return Ok(());
        }
        let mut next = man.clone();
        next.version += 1;
        if let Err(e) = next.commit_with(&self.dir, self.keys.as_deref(), &*self.opts.io_engine()) {
            let e = Error::indeterminate(format!("manifest commit failed: {e}"));
            self.fail(&e);
            return Err(e);
        }
        *man = next;
        Ok(())
    }

    pub(super) fn set_retention(
        &self,
        tenant: &TenantId,
        policy: Option<RetentionPolicy>,
    ) -> Result<()> {
        self.check_healthy()?;
        if let Some(p) = policy {
            if p.max_age_ms <= 0 {
                return Err(Error::invalid_input("retention max age must be positive"));
            }
        }
        let mut man = self.manifest_foreground();
        let mut next = man.clone();
        next.version += 1;
        match policy {
            Some(p) => {
                next.retention.insert(tenant.clone(), p);
            }
            None => {
                next.retention.remove(tenant);
            }
        }
        if let Err(e) = next.commit_with(&self.dir, self.keys.as_deref(), &*self.opts.io_engine()) {
            let e = Error::indeterminate(format!("manifest commit failed: {e}"));
            self.fail(&e);
            return Err(e);
        }
        *man = next;
        Ok(())
    }

    pub(super) fn indexes(&self, verify: bool) -> Result<Vec<SegmentIndexes>> {
        self.check_healthy()?;
        let segs = self.state.lock().all_segments();
        self.opts.segment_indexes(&segs, verify)
    }
}

impl EngineOptions {
    /// What [`Self::index_extensions`] builds, for the memory it takes.
    pub(super) fn index_kinds(&self) -> IndexKinds {
        let bloom = 3 + self.bloom_attribute_keys.len() + self.bloom_resource_keys.len();
        IndexKinds {
            bloom_fields: if self.bloom_enabled { bloom as u64 } else { 0 },
            ngram_body: self.ngram_enabled,
            ngram_attributes: self.ngram_attribute_keys.len() as u64,
            summaries: self.column_stats || self.column_sketches,
        }
    }

    /// Index filters of `segs`, with `verify` checked against their rows and
    /// against what these options build.
    pub(super) fn segment_indexes(
        &self,
        segs: &[Arc<SegmentHandle>],
        verify: bool,
    ) -> Result<Vec<SegmentIndexes>> {
        let mut out = Vec::with_capacity(segs.len());
        for h in segs.iter() {
            let bloom = h.bloom();
            let ngram = h.ngram();
            let stats = h.column_stats();
            let sketch = h.distributions();
            let check = if verify {
                // One segment at a time, and never refused: an operator asked.
                let load = RewriteLoad::of(h).bytes(&self.index_kinds());
                let _mem = self
                    .background_memory
                    .as_ref()
                    .map(|t| Reservation::forced(t, load));
                let rows = SegmentRows::read(&h.reader)?;
                let refs: Vec<RowRef<'_>> = rows.iter().collect();
                let mut false_negatives =
                    bloom.map(|b| b.false_negatives(&refs)).unwrap_or_default();
                false_negatives.extend(ngram.map(|n| n.false_negatives(&refs)).unwrap_or_default());
                false_negatives.extend(stats.map(|s| s.false_negatives(&refs)).unwrap_or_default());
                let expected = self.index_extensions(&refs);
                let footer = h.reader.footer();
                let current = [
                    stratadb_segment::bloom::EXT_BLOOM,
                    stratadb_segment::ngram::EXT_NGRAM,
                    stratadb_segment::stats::EXT_STATS,
                    stratadb_segment::sketch::EXT_SKETCH,
                ]
                .iter()
                .all(|tag| {
                    footer.extension(*tag).map(|x| &x.data)
                        == expected.iter().find(|x| x.tag == *tag).map(|x| &x.data)
                });
                Some(IndexCheck {
                    false_negatives,
                    current,
                })
            } else {
                None
            };
            out.push(SegmentIndexes {
                segment_id: h.entry.id,
                tenant: h.entry.tenant.clone(),
                rows: h.entry.row_count,
                bloom_fields: bloom
                    .map(|b| b.fields().map(|f| f.describe()).collect())
                    .unwrap_or_default(),
                bloom_bytes: bloom.map_or(0, |b| b.size_bytes()),
                ngram_fields: ngram
                    .map(|n| n.fields().map(|f| f.describe()).collect())
                    .unwrap_or_default(),
                ngram_bytes: ngram.map_or(0, |n| n.size_bytes()),
                stats_fields: stats.map_or(0, |s| s.fields.len()),
                stats_bytes: stats.map_or(0, |s| s.size_bytes()),
                sketch_fields: sketch.map_or(0, |s| s.fields.len()),
                sketch_bytes: sketch.map_or(0, |s| s.size_bytes()),
                check,
            });
        }
        Ok(out)
    }
}

/// What a rebuild would do about `checked` (verified filters), and the
/// segments it would rewrite.
pub(super) fn rebuild_plan(checked: &[SegmentIndexes]) -> (IndexRebuildReport, BTreeSet<u64>) {
    let mut report = IndexRebuildReport {
        segments_checked: checked.len(),
        dry_run: true,
        ..Default::default()
    };
    let mut targets = BTreeSet::new();
    for s in checked {
        let Some(c) = &s.check else { continue };
        if !c.false_negatives.is_empty() {
            report.segments_unsound += 1;
            tracing::error!(segment = s.segment_id, filters = ?c.false_negatives,
                "index filters miss stored values");
        }
        if !c.current {
            report.segments_stale += 1;
        }
        if !c.current || !c.false_negatives.is_empty() {
            targets.insert(s.segment_id);
        }
    }
    (report, targets)
}

impl Shared {
    pub(super) fn rebuild_indexes(&self, dry_run: bool) -> Result<IndexRebuildReport> {
        let (mut report, targets) = rebuild_plan(&self.indexes(true)?);
        report.dry_run = dry_run;
        if dry_run || targets.is_empty() {
            return Ok(report);
        }
        let mut man = self.manifest.lock();
        for id in targets {
            // The segment may have been compacted away since the check.
            let seg = {
                let segs = self.state.lock().all_segments();
                segs.iter().find(|h| h.entry.id == id).cloned()
            };
            let Some(seg) = seg else { continue };
            self.check_disk(seg.entry.file_bytes)?;
            let tenant = seg.entry.tenant.clone();
            self.rewrite(&mut man, &tenant, &[seg], &|_| true)?;
            report.segments_rebuilt += 1;
        }
        self.reclaim_obsolete(&mut man, true)?;
        Ok(report)
    }

    /// Opportunistic deletion of obsolete files (background loop).
    pub(super) fn reclaim_obsolete_now(&self) -> Result<usize> {
        if self.state.lock().obsolete.is_empty() {
            return Ok(0);
        }
        let mut man = self.manifest.lock();
        self.reclaim_obsolete(&mut man, true)
    }
}
