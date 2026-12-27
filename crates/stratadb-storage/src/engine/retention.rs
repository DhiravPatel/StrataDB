//! Retention (spec §16.4) in steps that are each complete on their own
//! (ADR-0071).
//!
//! 1. **Drop.** Segments whose rows are all expired leave the manifest in one
//!    commit, for all tenants together. Nothing is read, written or reserved,
//!    so neither memory nor a damaged segment can keep expired data.
//! 2. **Rewrite.** Segments with some expired rows are rewritten one by one,
//!    each under the manifest lock for itself, taking turns between tenants
//!    and starting after the tenant served last. One that does not fit the
//!    background memory region, or fails, is skipped and tried again by the
//!    next pass, after the others of its tenant; the others go on.
//!
//! Like compaction (ADR-0059), a pass ends after the rewrite in progress when
//! a flush is due or foreground work waits, and the next pass goes on.

use stratadb_common::cpu::thread_cpu_time;

use super::maintenance::is_memory_limit;
use super::*;
use crate::budget::MaintenanceCounters;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionReport {
    /// Segments dropped whole: every row was expired.
    pub segments_dropped: usize,
    /// Segments rewritten without their expired rows.
    pub segments_rewritten: usize,
    pub rows_deleted: u64,
    pub tenants_on_hold: usize,
    pub obsolete_deleted: usize,
    /// Segments with expired rows whose rewrite did not fit the background
    /// memory region (tried again by the next pass; dropped at the latest
    /// when all their rows are expired).
    pub deferred_for_memory: usize,
    /// Segments whose rewrite failed (tried again by the next pass), and why
    /// the first one did.
    pub failed: usize,
    pub first_error: Option<String>,
    /// The pass ended early for foreground work, or a segment changed
    /// meanwhile: there is more to do.
    pub paused: bool,
}

impl RetentionReport {
    fn progress(&self) -> bool {
        self.segments_dropped + self.segments_rewritten > 0
    }

    /// Add the pass that followed this one.
    fn then(&mut self, next: RetentionReport) {
        self.segments_dropped += next.segments_dropped;
        self.segments_rewritten += next.segments_rewritten;
        self.rows_deleted += next.rows_deleted;
        self.tenants_on_hold = next.tenants_on_hold;
        self.obsolete_deleted += next.obsolete_deleted;
        // Both passes may have met the same segments.
        self.deferred_for_memory = self.deferred_for_memory.max(next.deferred_for_memory);
        self.failed = self.failed.max(next.failed);
        self.first_error = self.first_error.take().or(next.first_error);
        self.paused = next.paused;
    }
}

/// A segment with expired and other rows.
type Straddler = (TenantId, Arc<SegmentHandle>);

/// Where the next pass goes on. Passes can keep ending after one rewrite, so
/// what was tried last waits longest: another tenant goes first, and within a
/// tenant a segment that could not be rewritten goes behind the others.
#[derive(Debug, Default)]
pub(super) struct Turns {
    /// The tenant served last.
    last: Option<TenantId>,
    /// Attempts that did not succeed, and the number of the latest one of
    /// each segment that still has expired rows.
    attempts: u64,
    failed: BTreeMap<u64, u64>,
}

impl Turns {
    /// The order of a pass over `items`, which are all there is to do.
    fn plan(&mut self, mut items: BTreeMap<TenantId, Vec<Arc<SegmentHandle>>>) -> Vec<Straddler> {
        let mut failed = BTreeMap::new();
        for segs in items.values_mut() {
            let ids = segs.iter().map(|s| s.entry.id);
            failed.extend(ids.filter_map(|id| Some((id, *self.failed.get(&id)?))));
            segs.sort_by_key(|s| failed.get(&s.entry.id).copied().unwrap_or(0));
        }
        self.failed = failed;
        in_turns(items, self.last.as_ref())
    }

    fn tried(&mut self, tenant: TenantId, segment: u64, failed: bool) {
        self.last = Some(tenant);
        if failed {
            self.attempts += 1;
            self.failed.insert(segment, self.attempts);
        }
    }
}

/// `items` of every tenant in turn, one at a time, starting with the first
/// tenant after `last`.
fn in_turns(
    items: BTreeMap<TenantId, Vec<Arc<SegmentHandle>>>,
    last: Option<&TenantId>,
) -> Vec<Straddler> {
    let mut tenants: Vec<_> = items.into_iter().collect();
    let first = tenants.partition_point(|(t, _)| last.is_some_and(|l| t <= l));
    tenants.rotate_left(first);
    let mut turns: Vec<(usize, usize, Straddler)> = Vec::new();
    for (i, (t, segs)) in tenants.into_iter().enumerate() {
        let segs = segs.into_iter().enumerate();
        turns.extend(segs.map(|(round, s)| (round, i, (t.clone(), s))));
    }
    turns.sort_by_key(|&(round, tenant, _)| (round, tenant));
    turns.into_iter().map(|(_, _, s)| s).collect()
}

impl Shared {
    /// The oldest event time (ns) `tenant` keeps at `now_ms`; `None` when
    /// nothing of it may be deleted (no policy, or a legal hold).
    fn retention_cutoff(&self, man: &Manifest, tenant: &TenantId, now_ms: i64) -> Option<i64> {
        self.retention_policy(man, tenant)
            .filter(|p| !p.hold)
            .map(|p| {
                now_ms
                    .saturating_sub(p.max_age_ms)
                    .saturating_mul(1_000_000)
            })
    }

    fn retention_policy(&self, man: &Manifest, tenant: &TenantId) -> Option<RetentionPolicy> {
        let default = || {
            self.opts.default_retention.map(|d| RetentionPolicy {
                max_age_ms: i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
                hold: false,
            })
        };
        man.retention.get(tenant).copied().or_else(default)
    }

    /// Apply retention policies as of `now_ms`: passes until nothing is left
    /// to do or one gets nowhere. Foreground work gets the manifest lock
    /// between them.
    pub(super) fn enforce_retention_fully(&self, now_ms: i64) -> Result<RetentionReport> {
        let mut report = self.enforce_retention(now_ms)?;
        while report.paused {
            let next = self.enforce_retention(now_ms)?;
            let stuck = !next.progress();
            report.then(next);
            if stuck {
                break;
            }
        }
        Ok(report)
    }

    /// One retention pass (see the module documentation).
    pub(super) fn enforce_retention(&self, now_ms: i64) -> Result<RetentionReport> {
        self.check_healthy()?;
        let mut report = RetentionReport::default();
        let steps = {
            let mut man = self.manifest.lock();
            let mut expired = Vec::new();
            let mut straddle: BTreeMap<TenantId, Vec<Arc<SegmentHandle>>> = BTreeMap::new();
            let by_tenant = self.state.lock().by_tenant.clone();
            for (tenant, segs) in by_tenant {
                let Some(cutoff) = self.retention_cutoff(&man, &tenant, now_ms) else {
                    let held = self.retention_policy(&man, &tenant).is_some();
                    report.tenants_on_hold += usize::from(held);
                    continue;
                };
                for s in segs.iter().filter(|s| s.entry.min_event_time < cutoff) {
                    if s.entry.max_event_time < cutoff {
                        expired.push(Arc::clone(s));
                    } else {
                        straddle
                            .entry(tenant.clone())
                            .or_default()
                            .push(Arc::clone(s));
                    }
                }
            }
            self.drop_expired(&mut man, &expired, &mut report)?;
            self.retention_turns.lock().plan(straddle)
        };
        for (n, (tenant, seg)) in steps.into_iter().enumerate() {
            // One rewrite per pass runs in any case, or flushes that are
            // always due would keep expired rows forever.
            if (n > 0 && self.must_yield()) || !self.within_budget() {
                report.paused = true;
                break;
            }
            let (id, mut read) = (seg.entry.id, seg.entry.file_bytes);
            let cpu = thread_cpu_time();
            let done = self.rewrite_straddler(&tenant, seg, now_ms, &mut report);
            if matches!(&done, Ok(false)) || matches!(&done, Err(e) if is_memory_limit(e)) {
                read = 0;
            }
            self.budget
                .charge(read, thread_cpu_time().saturating_sub(cpu));
            self.retention_turns
                .lock()
                .tried(tenant.clone(), id, done.is_err());
            if let Err(e) = done {
                self.check_healthy()?;
                if is_memory_limit(&e) {
                    if report.deferred_for_memory == 0 {
                        tracing::warn!(tenant = %tenant, segment = id, error = %e,
                            "expired rows stay for now: rewriting their segment does not fit the background memory region (merge_memory_ratio)");
                    }
                    report.deferred_for_memory += 1;
                } else {
                    tracing::error!(tenant = %tenant, segment = id, error = %e,
                        "expired rows stay: rewriting their segment failed");
                    report.failed += 1;
                    report.first_error.get_or_insert_with(|| e.to_string());
                }
            }
        }
        let m = &self.maintenance;
        MaintenanceCounters::add(&m.paused, usize::from(report.paused));
        MaintenanceCounters::add(&m.deferred_for_memory, report.deferred_for_memory);
        MaintenanceCounters::add(&m.retention_failures, report.failed);
        report.obsolete_deleted = self.reclaim_obsolete(&mut self.manifest.lock(), true)?;
        Ok(report)
    }

    /// Remove segments whose rows are all expired. Their files are deleted
    /// like those of any replaced segment: after this commit is durable, and
    /// once no snapshot reads them.
    ///
    /// Everything that must outlive them is in the manifest: the sequence
    /// numbers used (`flushed_through_seq`) and the segment ids
    /// (`next_segment_id`). Idempotency keys are not. The running engine
    /// still knows them, but after a restart the keys of a dropped segment
    /// are gone (ADR-0020).
    fn drop_expired(
        &self,
        man: &mut Manifest,
        expired: &[Arc<SegmentHandle>],
        report: &mut RetentionReport,
    ) -> Result<()> {
        if expired.is_empty() {
            return Ok(());
        }
        let next = man.clone();
        self.replace_segments(man, next, expired, &[], "retention::after_drop_commit")?;
        let rows = expired.iter().map(|s| s.entry.row_count).sum::<u64>();
        report.segments_dropped += expired.len();
        self.count_deleted(rows, report);
        MaintenanceCounters::add(&self.maintenance.segments_dropped, expired.len());
        Ok(())
    }

    /// Rewrite `seg` without the rows that are expired; false when that is no
    /// longer to be done. The policy is read again under the lock: a hold set
    /// since the plan was made is respected.
    fn rewrite_straddler(
        &self,
        tenant: &TenantId,
        seg: Arc<SegmentHandle>,
        now_ms: i64,
        report: &mut RetentionReport,
    ) -> Result<bool> {
        let mut man = self.manifest.lock();
        let Some(cutoff) = self.retention_cutoff(&man, tenant, now_ms) else {
            return Ok(false);
        };
        if !man.segments.iter().any(|s| s.id == seg.entry.id) {
            // Merged meanwhile: the output has the expired rows now.
            report.paused = true;
            return Ok(false);
        }
        let r = self.rewrite(&mut man, tenant, &[seg], &|e| e.event_time >= cutoff)?;
        report.segments_rewritten += 1;
        self.count_deleted(r.rows_dropped, report);
        Ok(true)
    }

    fn count_deleted(&self, rows: u64, report: &mut RetentionReport) {
        report.rows_deleted += rows;
        self.counters
            .retention_rows_deleted
            .fetch_add(rows, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures
    use super::*;
    use stratadb_schema::Event;

    /// Tenants take turns, and a pass that ended early goes on with the next
    /// tenant.
    #[test]
    fn tenants_take_turns() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        let e = Engine::open(o).unwrap();
        for (t, n) in [("a", 3), ("b", 1), ("c", 2)] {
            let t = TenantId::new(t).unwrap();
            for _ in 0..n {
                e.write_batch(&t, vec![Event::new(t.clone(), 1, 1)])
                    .unwrap();
                e.flush().unwrap();
            }
        }
        let by_tenant = e.shared.state.lock().by_tenant.clone();
        let items: BTreeMap<_, _> = by_tenant
            .into_iter()
            .map(|(t, l)| (t, l.to_vec()))
            .collect();
        let order = |last: Option<&str>| {
            let last = last.map(|t| TenantId::new(t).unwrap());
            let steps = in_turns(items.clone(), last.as_ref());
            assert_eq!(steps.len(), 6);
            let mut ids: Vec<u64> = steps.iter().map(|(_, s)| s.entry.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, [1, 2, 3, 4, 5, 6]);
            steps.iter().map(|(t, _)| t.as_str()).collect::<String>()
        };
        assert_eq!(order(None), "abcaca");
        assert_eq!(order(Some("a")), "bcacaa");
        assert_eq!(order(Some("b")), "cabcaa");
        assert_eq!(order(Some("c")), "abcaca");
        // A tenant that has nothing any more.
        assert_eq!(order(Some("bb")), "cabcaa");
    }

    /// While foreground work always waits, a pass ends after one segment. One
    /// that cannot be rewritten does not take every turn of its tenant.
    #[test]
    #[allow(clippy::disallowed_methods)] // damages a segment file
    fn a_segment_that_fails_goes_behind_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.default_retention = Some(Duration::from_secs(1));
        let e = Engine::open(o).unwrap();
        let t = TenantId::new("a").unwrap();
        for _ in 0..4 {
            let batch = [1, 1_000_000_000_000].map(|at| Event::new(t.clone(), at, 1));
            e.write_batch(&t, batch.to_vec()).unwrap();
            e.flush().unwrap();
        }
        for id in [1, 2] {
            let file = segment_path(dir.path(), &t, id);
            let mut b = std::fs::read(&file).unwrap();
            b[24] ^= 0xFF;
            std::fs::write(&file, b).unwrap();
        }
        e.shared.foreground_waiting.fetch_add(1, Ordering::AcqRel);
        let mut seen = Vec::new();
        for _ in 0..7 {
            let r = e.shared.enforce_retention(1_000_000).unwrap();
            seen.push((r.segments_rewritten, r.failed));
            assert!(e.shared.retention_turns.lock().failed.len() <= 2);
        }
        // Both damaged ones once, the two others, and then in turns again.
        let (ok, bad) = ((1, 0), (0, 1));
        assert_eq!(seen, [bad, bad, ok, ok, bad, bad, bad]);
        assert_eq!(e.snapshot(&t).segments().len(), 4);
        let turns = e.shared.retention_turns.lock();
        assert_eq!((turns.failed[&1], turns.failed[&2]), (5, 4));
    }

    /// No lock is held between the plan and a rewrite: a hold set meanwhile
    /// keeps the segment, and one that was merged is left to the next pass.
    #[test]
    fn a_rewrite_looks_again_at_the_policy_and_the_segment() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.default_retention = Some(Duration::from_secs(1));
        let e = Engine::open(o).unwrap();
        let t = TenantId::new("a").unwrap();
        for _ in 0..4 {
            let batch = [1, 1_000_000_000_000].map(|at| Event::new(t.clone(), at, 1));
            e.write_batch(&t, batch.to_vec()).unwrap();
            e.flush().unwrap();
        }
        let first = || Arc::clone(&e.shared.state.lock().by_tenant[&t][0]);
        let mut r = RetentionReport::default();
        let mut rewrite = |seg| {
            let done = e.shared.rewrite_straddler(&t, seg, 1_000_000, &mut r);
            (done.unwrap(), r.paused, r.rows_deleted)
        };
        let hold = RetentionPolicy {
            max_age_ms: 1_000,
            hold: true,
        };
        e.set_retention(&t, Some(hold)).unwrap();
        assert_eq!(rewrite(first()), (false, false, 0));
        e.set_retention(&t, None).unwrap();
        let old = first();
        assert_eq!(e.compact().unwrap().inputs, 4);
        assert_eq!(rewrite(old), (false, true, 0));
        assert_eq!(rewrite(first()), (true, true, 4));
        assert_eq!(e.snapshot(&t).scan_all().unwrap().len(), 4);
    }

    /// While foreground work always waits, a pass still deletes more files
    /// than it replaces.
    #[test]
    fn obsolete_files_do_not_pile_up_under_steady_ingest() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.old_segments_lifetime = Duration::ZERO;
        o.default_retention = Some(Duration::from_secs(1));
        let e = Engine::open(o).unwrap();
        let t = TenantId::new("a").unwrap();
        for _ in 0..70 {
            e.write_batch(&t, vec![Event::new(t.clone(), 1, 1)])
                .unwrap();
            e.flush().unwrap();
        }
        e.shared.foreground_waiting.fetch_add(1, Ordering::AcqRel);
        let pass = || {
            let r = e.shared.enforce_retention(1_000_000).unwrap();
            (r.segments_dropped, r.obsolete_deleted)
        };
        assert_eq!([pass(), pass(), pass()], [(70, 64), (0, 6), (0, 0)]);
    }
}
