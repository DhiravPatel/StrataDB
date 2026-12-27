//! What [`Engine::open`](super::Engine::open) does to start quickly
//! (ADR-0072): the mark of a clean shutdown, and segments opened on several
//! threads.

use std::os::unix::fs::{FileExt, MetadataExt};

use stratadb_common::fsutil::write_at;

use super::*;

/// Where [`Engine::open`] spent its time, in order.
#[derive(Debug, Clone, Default)]
pub struct OpenSteps {
    /// Data directory, lock, keyring.
    pub directory: Duration,
    /// Manifest load and the deletions it still lists.
    pub manifest: Duration,
    /// Unreferenced files in `segments/`.
    pub cleanup: Duration,
    /// Every segment opened and checked against its manifest entry.
    pub segments: Duration,
    /// WAL recovery and replay, idempotency keys.
    pub wal: Duration,
}

/// Time since the previous lap.
pub(super) struct Laps(Instant);

impl Laps {
    pub(super) fn start(at: Instant) -> Self {
        Self(at)
    }

    pub(super) fn lap(&mut self) -> Duration {
        let now = Instant::now();
        let d = now.duration_since(self.0);
        self.0 = now;
        d
    }
}

/// Threads that open segments. They mostly wait for the device, so there may
/// be more of them than CPUs; the I/O engine bounds the calls in flight.
const OPEN_THREADS: usize = 8;
/// Fewer segments than this per thread are not worth starting one.
const SEGMENTS_PER_THREAD: usize = 8;

/// `open` applied to every entry. With several bad segments the error is that
/// of the first in `entries`, as if they were opened one by one.
pub(super) fn open_all<T: Send + Sync>(
    entries: &[SegmentEntry],
    open: impl Fn(&SegmentEntry) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let threads = (entries.len() / SEGMENTS_PER_THREAD).min(OPEN_THREADS);
    stratadb_common::ordered::try_map(entries, threads, open)
}

/// First line of the `LOCK` file after a clean shutdown.
const MARK: &str = "clean shutdown v1";
/// The mark is far smaller; anything longer is not one.
const MAX_MARK_BYTES: u64 = 4096;

/// The state of everything that [`Engine::open`] otherwise makes durable
/// before relying on it: the entries of the data directory, `segments/` and
/// `wal/`, and the last WAL segment. Creating, renaming or deleting an entry
/// changes a directory's inode change time, and writing changes the file's;
/// neither can be set by a user, and a copied directory has other inodes.
/// Renaming the data directory changes its own change time, so the mark also
/// stands for its name in the parent directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DirState {
    dirs: [(PathBuf, String); 3],
    last_wal: Option<(PathBuf, String)>,
}

fn stamp(p: &Path) -> Result<String> {
    let m = std::fs::metadata(p).ctx(|| format!("stat {}", p.display()))?;
    Ok(format!(
        "inode {} changed {}.{:09} bytes {}",
        m.ino(),
        m.ctime(),
        m.ctime_nsec(),
        m.len()
    ))
}

impl DirState {
    /// `None` while the directory is not complete (a new database).
    pub(super) fn read(dir: &Path) -> Result<Option<Self>> {
        let (segments, wal) = (dir.join(SEGMENTS_DIR), dir.join(WAL_DIR));
        if !segments.is_dir() || !wal.is_dir() {
            return Ok(None);
        }
        let last = fsutil::list_files(&wal)?
            .into_iter()
            .filter_map(|p| {
                let name = p.file_name()?.to_str()?;
                Some((stratadb_wal::format::parse_segment_file_name(name)?, p))
            })
            .max();
        let of = |p: PathBuf| stamp(&p).map(|s| (p, s));
        Ok(Some(Self {
            dirs: [of(dir.to_path_buf())?, of(segments)?, of(wal)?],
            last_wal: last.map(|(_, p)| of(p)).transpose()?,
        }))
    }

    fn mark(&self) -> String {
        let [(_, data), (_, segments), (_, wal)] = &self.dirs;
        let mut m = format!("{MARK}\ndata: {data}\nsegments: {segments}\nwal: {wal}\n");
        if let Some((p, s)) = &self.last_wal {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            m.push_str(&format!("{name}: {s}\n"));
        }
        m.push_str("end\n");
        m
    }
}

/// Whether the database was shut down cleanly and nothing changed since, so
/// that everything in it is durable (see [`mark_clean`]). Removes the mark:
/// the caller is about to change things. That needs no fsync. What matters is
/// what the next process sees, and a mark that power loss brings back is
/// harmless: after it, all that is visible was read from the disk.
// The LOCK file is outside the data path (see `lock_dir`).
#[allow(clippy::disallowed_methods)]
pub(super) fn take_clean_mark(dir: &Path, lock: &DirLock) -> Result<bool> {
    let ctx = || format!("reading {}", dir.join(LOCK_FILE).display());
    let len = lock.0.metadata().ctx(ctx)?.len();
    if len == 0 {
        return Ok(false);
    }
    let mut found = vec![0; len.min(MAX_MARK_BYTES) as usize];
    lock.0.read_exact_at(&mut found, 0).ctx(ctx)?;
    let clean = DirState::read(dir)?.is_some_and(|d| d.mark().as_bytes() == found);
    drop_clean_mark(dir, lock)?;
    Ok(clean)
}

/// Remove the mark, if there is one, before the directory is changed. Its
/// times would tell, but on some file systems only to a few milliseconds.
pub(super) fn drop_clean_mark(dir: &Path, lock: &DirLock) -> Result<()> {
    let p = dir.join(LOCK_FILE);
    if lock.0.metadata().is_ok_and(|m| m.len() == 0) {
        return Ok(());
    }
    fsutil::set_len(&lock.0, &p, 0).ctx(|| format!("truncating {}", p.display()))
}

/// Mark a clean shutdown in the `LOCK` file, for [`take_clean_mark`]. The
/// caller has made the WAL durable and holds the lock, and nothing writes any
/// more. A directory changed since `at_open` (when it was durable) is fsynced
/// first. The mark itself needs no fsync: without it, or with a part of it,
/// the next open does that work.
pub(super) fn mark_clean(dir: &Path, lock: &DirLock, at_open: Option<&DirState>) -> Result<()> {
    let Some(now) = DirState::read(dir)? else {
        return Ok(());
    };
    for (i, d) in now.dirs.iter().enumerate() {
        if at_open.is_none_or(|o| o.dirs[i] != *d) {
            fsutil::fsync_dir(&d.0)?;
        }
    }
    let (p, mark) = (dir.join(LOCK_FILE), now.mark());
    // A mark written in part does not fit.
    write_at(&lock.0, &p, mark.as_bytes(), 0).ctx(|| format!("writing {}", p.display()))?;
    Ok(())
}

/// A clean shutdown starts a new WAL segment when the active one is larger
/// than this and only holds flushed records: the next open would read it whole
/// to skip them.
const FLUSHED_WAL_BYTES_KEPT: u64 = 8 * 1024 * 1024;

impl Shared {
    /// The last step of a clean shutdown. The WAL is synced.
    pub(super) fn prepare_quick_start(&self) -> Result<()> {
        let flushed = self.manifest.lock().flushed_through_seq;
        if self.wal.last_seq() <= flushed && self.wal.rotate_if_larger(FLUSHED_WAL_BYTES_KEPT)? {
            self.wal.reclaim_through(flushed)?;
        }
        mark_clean(&self.dir, &self.lock_file, self.durable_layout.as_ref())
    }
}
