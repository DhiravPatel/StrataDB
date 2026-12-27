//! Moving everything to the newest data key (ADR-0070): `strata keys rewrite`.
//!
//! Segments are copied byte for byte under a new id
//! ([`SegmentReader::copy_sealed`]), a few at a time, with the safety protocol
//! of a compaction ([`maintenance`](super::maintenance)):
//! 1. the copies are written durably and read back completely;
//! 2. one manifest commit replaces the old segments by the copies and records
//!    the old ones as obsolete;
//! 3. only then are the old files deleted.
//!
//! A crash before step 2 leaves copies with ids the manifest never gave out:
//! recovery deletes them. After step 2 it deletes the old files. Either way
//! the next run goes on with the segments that are still under an older key.

use super::*;

/// Most segments, and most bytes unless one segment has more, that exist twice
/// at a time.
const BATCH_SEGMENTS: usize = 16;
const BATCH_BYTES: u64 = 64 * 1024 * 1024;

/// What [`Engine::rewrite_to_active_key`] has to do, and did so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyRewriteReport {
    pub active_data_key: u32,
    /// Segments under an older data key, or in the clear.
    pub segments_to_rewrite: usize,
    pub bytes_to_rewrite: u64,
    pub segments_rewritten: usize,
    pub bytes_rewritten: u64,
    /// Free space on the data volume, and how much there has to be: the disk
    /// reserve and room for the largest batch of copies.
    pub free_bytes: u64,
    pub free_bytes_needed: u64,
}

impl KeyRewriteReport {
    /// Fails when there is not enough free space for the copies.
    pub fn check_space(&self) -> Result<()> {
        if self.segments_to_rewrite > 0 && self.free_bytes < self.free_bytes_needed {
            return Err(Error::resource_exhausted(format!(
                "rewriting the segments needs {} B of free disk space (the reserve and the \
                 copies of one batch), but only {} B are free; nothing was rewritten",
                self.free_bytes_needed, self.free_bytes
            )));
        }
        Ok(())
    }
}

/// The segments of `segs` that are not under the data key `active`, in the
/// batches they are rewritten in.
fn old_segments(segs: &[Arc<SegmentHandle>], active: u32) -> Vec<Vec<Arc<SegmentHandle>>> {
    let mut batches: Vec<Vec<Arc<SegmentHandle>>> = Vec::new();
    let mut bytes = 0;
    for s in segs.iter().filter(|s| s.reader.data_key() != Some(active)) {
        let n = s.entry.file_bytes;
        match batches.last_mut() {
            Some(b) if b.len() < BATCH_SEGMENTS && bytes + n <= BATCH_BYTES => {
                b.push(Arc::clone(s));
                bytes += n;
            }
            _ => {
                batches.push(vec![Arc::clone(s)]);
                bytes = n;
            }
        }
    }
    batches
}

fn batch_bytes(batch: &[Arc<SegmentHandle>]) -> u64 {
    batch.iter().map(|s| s.entry.file_bytes).sum()
}

impl EngineOptions {
    /// What rewriting `segs` to the data key `active` takes; `(free, total)`
    /// bytes of the data volume.
    pub(super) fn key_rewrite_plan(
        &self,
        segs: &[Arc<SegmentHandle>],
        active: u32,
        (free, total): (u64, u64),
    ) -> KeyRewriteReport {
        let batches = old_segments(segs, active);
        let largest = batches.iter().map(|b| batch_bytes(b)).max().unwrap_or(0);
        KeyRewriteReport {
            active_data_key: active,
            segments_to_rewrite: batches.iter().map(Vec::len).sum(),
            bytes_to_rewrite: batches.iter().map(|b| batch_bytes(b)).sum(),
            free_bytes: free,
            free_bytes_needed: self.disk_reserve(total).saturating_add(largest),
            ..Default::default()
        }
    }
}

impl Shared {
    /// See [`Engine::rewrite_to_active_key`].
    pub(super) fn rewrite_to_active_key(
        &self,
        progress: &mut dyn FnMut(&KeyRewriteReport),
    ) -> Result<KeyRewriteReport> {
        self.check_healthy()?;
        let Some(keys) = self.keys.as_deref() else {
            return Err(Error::invalid_input(
                "the data directory is not encrypted, so it has no data keys",
            ));
        };
        let active = keys.active().0;
        let plan = |segs: &[Arc<SegmentHandle>]| {
            self.opts.key_rewrite_plan(segs, active, self.disk_space())
        };
        // Before anything is written.
        plan(&self.state.lock().all_segments()).check_space()?;
        // Rows that only the WAL holds go to segments under the active key.
        self.flush()?;
        let mut man = self.manifest.lock();
        let segs = self.state.lock().all_segments();
        let mut report = plan(&segs);
        let batches = old_segments(&segs, active);
        // A handle kept here would look like a reader of the old file.
        drop(segs);
        for batch in batches {
            let bytes = batch_bytes(&batch);
            self.check_disk(bytes)?;
            self.replace_by_copies(&mut man, keys, &batch)?;
            report.segments_rewritten += batch.len();
            report.bytes_rewritten += bytes;
            drop(batch);
            self.reclaim_obsolete_after(&mut man, Duration::ZERO, false)?;
            progress(&report);
        }
        // Nothing may be left to commit it when no segment was rewritten.
        self.seal_manifest(&mut man)?;
        failpoint::hit("rekey::before_wal_reclaim")?;
        // Everything in the WAL segments of earlier processes is flushed.
        self.wal.reclaim_through(man.flushed_through_seq)?;
        fsutil::fsync_dir(&self.dir.join(WAL_DIR))?;
        Ok(report)
    }

    /// Copy `batch` to new segments under the active data key and commit them
    /// in place of the old ones. Caller holds the manifest lock.
    fn replace_by_copies(
        &self,
        man: &mut Manifest,
        keys: &stratadb_crypto::Keyring,
        batch: &[Arc<SegmentHandle>],
    ) -> Result<()> {
        let io = self.opts.io_engine();
        let mut next = man.clone();
        let mut copies: Vec<Arc<SegmentHandle>> = Vec::with_capacity(batch.len());
        let mut written: Vec<PathBuf> = Vec::with_capacity(batch.len());
        let result = (|| -> Result<()> {
            for old in batch {
                let id = next.next_segment_id;
                next.next_segment_id = id + 1;
                let path = segment_path(&self.dir, &old.entry.tenant, id);
                written.push(path.clone());
                // Held twice while it is copied (ADR-0071): counted, but not
                // refused, since copying needs no memory to spare that a merge
                // of the same segment would not need.
                let _mem = self.hold_background_memory(old.entry.file_bytes.saturating_mul(2));
                let c = old.reader.copy_sealed(&*io, &path, id, keys)?;
                let entry = SegmentEntry {
                    id,
                    file_bytes: c.file_bytes,
                    footer_crc: c.footer_crc,
                    lineage: vec![old.entry.id],
                    ..old.entry.clone()
                };
                // Read everything back before the old file is given up.
                let copy = open_segment(&self.dir, &entry, true, Some(keys), &io)
                    // A damaged source shows here first: name that file.
                    .map_err(|e| old.reader.verify().err().unwrap_or(e))?
                    .tracked(self.opts.cache_memory.as_ref(), self.column_cache.as_ref());
                next.segments.push(entry);
                copies.push(Arc::new(copy));
            }
            failpoint::hit("rekey::after_copy")
        })();
        if let Err(e) = result {
            for p in written
                .iter()
                .flat_map(|p| [fsutil::tmp_path(p), p.clone()])
            {
                if let Err(re) = fsutil::remove_if_exists(&p) {
                    tracing::warn!(error = %re, file = %p.display(), "could not remove unpublished segment");
                }
            }
            return Err(e);
        }
        self.replace_segments(man, next, batch, &copies, "rekey::after_manifest_commit")
    }
}
