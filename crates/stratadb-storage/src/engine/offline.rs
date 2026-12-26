//! Looking at a data directory without an engine.
//!
//! Opening an [`Engine`] runs recovery, which writes: it starts a WAL segment,
//! deletes leftovers, and creates the KEYRING when a key is given for a
//! plaintext directory. That cannot be undone, so dry runs and checks use this
//! module, which only reads.

use stratadb_common::io::{IoFile, RandomRead};

use super::maintenance::{rebuild_plan, upgrade_plan};
use super::*;
use crate::manifest::MANIFEST_FILE;

/// In the name of a discarded WAL tail saved in `quarantine/` when its records
/// are encrypted; other tails have `.from-` (`strata wal truncate-damaged`).
pub const ENCRYPTED_TAIL: &str = ".encrypted-from-";

/// The committed segments of a data directory, opened without an engine:
/// nothing is created, changed or deleted. Rows that only the WAL holds are
/// not seen.
#[derive(Debug)]
pub struct OfflineSegments {
    opts: EngineOptions,
    segments: Vec<Arc<SegmentHandle>>,
    /// The directory is encrypted, or opening an engine would encrypt it.
    encrypt: bool,
    /// Keeps engines out. `None`: no engine ever opened the directory.
    _lock: Option<File>,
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
        let segments = man
            .segments
            .iter()
            .map(|e| open_segment(dir, e, false, keys.as_ref(), &io).map(Arc::new))
            .collect::<Result<_>>()?;
        Ok(Self {
            segments,
            encrypt: opts.encryption.is_some(),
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
}

/// Files of the data directory `dir` that are in the clear: `MANIFEST`, WAL
/// segments, segments, and what was set aside in `quarantine/`. Judged by
/// their headers, so no key is needed; a file not recognised as encrypted
/// counts as plaintext.
pub fn plaintext_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let segments = dir.join(SEGMENTS_DIR);
    let mut dirs = vec![dir.join(WAL_DIR), dir.join(QUARANTINE_DIR)];
    if segments.is_dir() {
        dirs.extend(fsutil::list_dirs(&segments)?);
    }
    let mut files = vec![dir.join(MANIFEST_FILE)];
    for d in dirs.iter().filter(|d| d.is_dir()) {
        files.extend(fsutil::list_files(d)?);
    }
    let io = stratadb_common::io::default_io();
    let mut out = Vec::new();
    for f in files {
        match is_plaintext(&io, &f) {
            Ok(true) => out.push(f),
            Ok(false) => {}
            // Deleted meanwhile by a running engine.
            Err(e) if stratadb_common::io::is_not_found(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

fn is_plaintext(io: &Arc<dyn stratadb_common::io::IoEngine>, path: &Path) -> Result<bool> {
    use stratadb_wal::format::{decode_header, ENC_EXT_LEN, HEADER_LEN};
    let f = IoFile::open(Arc::clone(io), path)?;
    let head = f.read_vec(0, f.len().min((HEADER_LEN + ENC_EXT_LEN) as u64) as usize)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let encrypted = head.is_empty()
        || stratadb_crypto::container::is_sealed(&head)
        || decode_header(&head, &name).is_ok_and(|h| h.encryption.is_some())
        || name.contains(ENCRYPTED_TAIL);
    Ok(!encrypted)
}
