//! Looking at a data directory without an engine.
//!
//! Opening an [`Engine`] runs recovery, which writes: it starts a WAL segment,
//! deletes leftovers, and creates the KEYRING when a key is given for a
//! plaintext directory. That cannot be undone, so dry runs and checks use this
//! module, which only reads.

use super::maintenance::{rebuild_plan, upgrade_plan};
use super::*;

/// In the name of a discarded WAL tail saved in `quarantine/` when its records
/// are encrypted (`strata wal truncate-damaged`); see [`PLAINTEXT_TAIL`].
pub const ENCRYPTED_TAIL: &str = ".encrypted-from-";
/// In the name of a discarded WAL tail whose records are in the clear.
pub const PLAINTEXT_TAIL: &str = ".from-";

/// The committed segments of a data directory, opened without an engine:
/// nothing is created, changed or deleted. Rows that only the WAL holds are
/// not seen.
#[derive(Debug)]
pub struct OfflineSegments {
    opts: EngineOptions,
    segments: Vec<Arc<SegmentHandle>>,
    /// The directory is encrypted, or opening an engine would encrypt it.
    encrypt: bool,
    /// The data key of new files, in an encrypted directory.
    active_key: Option<u32>,
    /// Keeps engines out. `None`: no engine ever opened the directory.
    _lock: Option<DirLock>,
}

impl OfflineSegments {
    /// Open the segments of `opts.data_dir`, which must exist. Fails like
    /// [`Engine::open`] while another process uses the directory, without the
    /// key of an encrypted one, or with a key that cannot be read.
    pub fn open(opts: EngineOptions) -> Result<Self> {
        let dir = &opts.data_dir;
        let lock = acquire_lock_read_only(dir)?;
        let keys = load_keyring(dir, opts.encryption.as_deref())?;
        if let (None, Some(key)) = (&keys, &opts.encryption) {
            key.kek()?;
        }
        let io = opts.io_engine();
        let man = Manifest::load_with(dir, keys.as_ref(), &*io)?
            .ok_or_else(|| Error::not_found("no MANIFEST in data directory"))?;
        let segments = startup::open_all(&man.segments, |e| {
            open_segment(dir, e, false, keys.as_ref(), &io).map(Arc::new)
        })?;
        Ok(Self {
            segments,
            encrypt: opts.encryption.is_some(),
            active_key: keys.as_ref().map(|k| k.active().0),
            _lock: lock,
            opts,
        })
    }

    /// Like [`Engine::verify`].
    pub fn verify(&self) -> Result<usize> {
        for s in &self.segments {
            s.reader.verify()?;
        }
        Ok(self.segments.len())
    }

    /// Like [`Engine::indexes`].
    pub fn indexes(&self, verify: bool) -> Result<Vec<SegmentIndexes>> {
        self.opts.segment_indexes(&self.segments, verify)
    }

    /// What [`Engine::rebuild_indexes`] would do.
    pub fn rebuild_plan(&self) -> Result<IndexRebuildReport> {
        Ok(rebuild_plan(&self.indexes(true)?).0)
    }

    /// What [`Engine::upgrade_segments`] would do. A key given for a plaintext
    /// directory counts as encryption being on.
    pub fn upgrade_plan(&self) -> UpgradeReport {
        upgrade_plan(&self.segments, self.encrypt).0
    }

    /// What [`Engine::rewrite_to_active_key`] would do, not counting rows that
    /// only the WAL holds.
    pub fn key_rewrite_plan(&self) -> Result<KeyRewriteReport> {
        let active = self
            .active_key
            .ok_or_else(|| Error::invalid_input("the data directory is not encrypted"))?;
        let dir = &self.opts.data_dir;
        let space = fs4::available_space(dir)
            .and_then(|free| Ok((free, fs4::total_space(dir)?)))
            .ctx(|| format!("measuring free space at {}", dir.display()))?;
        Ok(self.opts.key_rewrite_plan(&self.segments, active, space))
    }
}

/// Files of the data directory `dir` that are in the clear: `MANIFEST`, WAL
/// segments, segments, and what was set aside in `quarantine/`. Judged by
/// their headers, so no key is needed; a file not recognised as encrypted
/// counts as plaintext.
pub fn plaintext_files(dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(files_by_key(dir)?
        .into_iter()
        .filter(|f| matches!(f.key, FileKey::Plaintext | FileKey::Unrecognized))
        .map(|f| f.path)
        .collect())
}
