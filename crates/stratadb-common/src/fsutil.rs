//! Durable filesystem primitives.
//!
//! Platform assumptions (documented in docs/storage-format/durability.md):
//! * `rename(2)` within one directory is atomic with respect to crashes on
//!   APFS, ext4, and XFS.
//! * A rename or file creation is only durable once the *parent directory*
//!   has been fsynced.
//! * `File::sync_all`/`sync_data` on Apple platforms issue `F_FULLFSYNC`
//!   (Rust std behaviour), which flushes the drive write cache. On Linux they
//!   call `fsync`/`fdatasync`.
//! * After an fsync failure the page-cache state is unknown; callers must
//!   treat the file as poisoned and never retry the fsync as if it succeeded.
//!
//! Everything that changes a data directory (writes, fsyncs, truncation,
//! creation, rename, removal) goes through this module, so that the power-loss
//! simulation sees all of it (`simfs`, test builds only; without that feature
//! these are the plain system calls).

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Error, IoResultExt, Result};

/// Permission bits for data files: owner read/write only (spec §18.9).
pub const FILE_MODE: u32 = 0o600;
/// Permission bits for data directories: owner only.
pub const DIR_MODE: u32 = 0o700;

static DIR_SYNCS: AtomicU64 = AtomicU64::new(0);

/// Directory fsyncs of this process so far. They do not go through an I/O
/// engine, whose counters cover files ([`crate::io::IoStats::syncs`]).
pub fn dir_syncs() -> u64 {
    DIR_SYNCS.load(Ordering::Relaxed)
}

/// Fsync a directory so that entries created, renamed, or removed in it are durable.
/// The empty path is the current directory: it is what [`Path::parent`]
/// returns for a bare relative name.
pub fn fsync_dir(dir: &Path) -> Result<()> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    #[cfg(feature = "simfs")]
    crate::simfs::dir_sync(dir, false);
    let f = File::open(dir).ctx(|| format!("opening directory {} for fsync", dir.display()))?;
    DIR_SYNCS.fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "simfs")]
    let recorded = crate::simfs::journal::sync_dir(dir);
    os_sync(&f, false).ctx(|| format!("fsyncing directory {}", dir.display()))?;
    #[cfg(feature = "simfs")]
    {
        recorded.done(dir);
        crate::simfs::dir_sync(dir, true);
    }
    Ok(())
}

fn os_sync(f: &File, data_only: bool) -> std::io::Result<()> {
    #[cfg(feature = "simfs")]
    if crate::simfs::journal::os_syncs_skipped() {
        return Ok(());
    }
    if data_only {
        f.sync_data()
    } else {
        f.sync_all()
    }
}

/// Fsync file data (`data_only`: `sync_data`, else `sync_all`). Every fsync
/// of a data file goes through here so power-loss simulation can observe it.
/// `path` is the file's current name (used only by the simulator).
pub fn sync_file(f: &File, path: &Path, data_only: bool) -> std::io::Result<()> {
    #[cfg(feature = "simfs")]
    crate::simfs::file_sync(path, false);
    #[cfg(feature = "simfs")]
    let recorded = crate::simfs::journal::sync_file(f, path);
    #[cfg(not(feature = "simfs"))]
    let _ = path;
    os_sync(f, data_only)?;
    #[cfg(feature = "simfs")]
    {
        recorded.done(path);
        crate::simfs::file_sync(path, true);
    }
    Ok(())
}

/// Write some prefix of `data` at `offset`; returns the bytes written. `path`
/// is as in [`sync_file`].
pub fn write_at(f: &File, path: &Path, data: &[u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(feature = "simfs")]
    return crate::simfs::journal::write_at(f, path, data, offset);
    #[cfg(not(feature = "simfs"))]
    {
        let _ = path;
        std::os::unix::fs::FileExt::write_at(f, data, offset)
    }
}

/// Append `data` to a file that nobody else writes to meanwhile. `path` is as
/// in [`sync_file`]. On failure some of it may be in the file.
pub fn append(f: &File, path: &Path, data: &[u8]) -> std::io::Result<()> {
    let end = f.metadata()?.len();
    let mut done = 0;
    while done < data.len() {
        match write_at(f, path, &data[done..], end + done as u64) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Truncate or extend to `len` bytes. `path` is as in [`sync_file`].
pub fn set_len(f: &File, path: &Path, len: u64) -> std::io::Result<()> {
    #[cfg(feature = "simfs")]
    return crate::simfs::journal::set_len(f, path, len);
    #[cfg(not(feature = "simfs"))]
    {
        let _ = path;
        f.set_len(len)
    }
}

/// Rename a file or directory, replacing a file at `to`. Durable once the
/// parent directory is fsynced.
pub fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(feature = "simfs")]
    return crate::simfs::journal::rename(from, to);
    #[cfg(not(feature = "simfs"))]
    fs::rename(from, to)
}

/// Give the file `path` a second name `to`, which must not exist. Durable once
/// the directory of `to` is fsynced.
pub fn hard_link(path: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(feature = "simfs")]
    return crate::simfs::journal::hard_link(path, to);
    #[cfg(not(feature = "simfs"))]
    fs::hard_link(path, to)
}

/// Remove an empty directory. Durable once the parent directory is fsynced.
pub fn remove_dir(dir: &Path) -> std::io::Result<()> {
    let remove = || fs::remove_dir(dir);
    #[cfg(feature = "simfs")]
    return crate::simfs::journal::remove(dir, remove);
    #[cfg(not(feature = "simfs"))]
    remove()
}

/// Remove a directory with everything in it (not durable, not atomic).
pub fn remove_dir_all(dir: &Path) -> Result<()> {
    // One by one, so that the simulation sees each.
    #[cfg(feature = "simfs")]
    {
        for f in list_files(dir)? {
            remove_if_exists(&f)?;
        }
        for d in list_dirs(dir)? {
            remove_dir_all(&d)?;
        }
    }
    #[cfg(feature = "simfs")]
    let removed = remove_dir(dir);
    #[cfg(not(feature = "simfs"))]
    let removed = fs::remove_dir_all(dir);
    removed.ctx(|| format!("removing {}", dir.display()))
}

/// Create `dir` (and parents) with owner-only permissions, fsyncing the parent
/// of every directory that had to be created.
pub fn create_dir_durable(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        if !parent.as_os_str().is_empty() {
            create_dir_durable(parent)?;
        }
    }
    let make = || fs::DirBuilder::new().mode(DIR_MODE).create(dir);
    #[cfg(feature = "simfs")]
    let made = crate::simfs::journal::create_dir(dir, make);
    #[cfg(not(feature = "simfs"))]
    let made = make();
    match made {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => return Ok(()),
        Err(e) => {
            return Err(Error::io(
                format!("creating directory {}", dir.display()),
                e,
            ))
        }
    }
    if let Some(parent) = dir.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

/// [`create_dir_durable`] for a directory that this process is about to rely on
/// and an earlier one may have created. A process killed before its fsync (or
/// `mkdir`) leaves a name that power loss can still take, with everything
/// fsynced in the directory since. So the parent of the nearest existing
/// directory is fsynced, too: a killed process leaves at most that one name.
pub fn adopt_dir_durable(dir: &Path) -> Result<()> {
    let found = dir.ancestors().find(|d| d.is_dir());
    if let Some(parent) = found.and_then(Path::parent) {
        use std::io::ErrorKind::{InvalidInput, PermissionDenied, ReadOnlyFilesystem, Unsupported};
        match fsync_dir(parent) {
            // Not ours: a directory we may not read, or a file system that
            // has no fsync for it (above a mount point, say).
            Err(Error::Io { source, .. })
                if matches!(
                    source.kind(),
                    PermissionDenied | InvalidInput | ReadOnlyFilesystem | Unsupported
                ) =>
            {
                tracing::warn!(dir = %parent.display(), error = %source,
                    "cannot fsync a parent directory: if a directory in it was created just now, power loss may take it");
            }
            r => r?,
        }
    }
    create_dir_durable(dir)
}

/// Path of the temporary sibling used by [`atomic_write`]. A trailing slash is
/// dropped: `dir/.tmp` would be inside `dir`, not beside it.
pub fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.components().as_path().as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Create a new file for writing with owner-only permissions. Fails if it exists.
pub fn create_new_file(path: &Path) -> Result<File> {
    let open = || {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(path)
    };
    #[cfg(feature = "simfs")]
    let f = crate::simfs::journal::create(path, open);
    #[cfg(not(feature = "simfs"))]
    let f = open();
    let f = f.ctx(|| format!("creating {}", path.display()))?;
    #[cfg(feature = "simfs")]
    crate::simfs::file_created(path);
    Ok(f)
}

/// Atomically replace `path` with `contents`:
/// write `path.tmp`, fsync it, rename over `path`, fsync the parent directory.
///
/// After a crash, `path` holds either the complete old contents or the complete
/// new contents. A stale `path.tmp` may remain and must be ignored/removed by
/// the caller's recovery logic.
pub fn atomic_write(path: &Path, contents: &[u8], failpoint_prefix: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::internal(format!("{} has no parent", path.display())))?;
    let tmp = tmp_path(path);
    remove_if_exists(&tmp)?;
    let f = create_new_file(&tmp)?;
    let mut done = 0;
    while done < contents.len() {
        match write_at(&f, &tmp, &contents[done..], done as u64) {
            Ok(0) => {
                return Err(Error::io(
                    format!("writing {}", tmp.display()),
                    std::io::ErrorKind::WriteZero.into(),
                ))
            }
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::io(format!("writing {}", tmp.display()), e)),
        }
    }
    sync_file(&f, &tmp, false).ctx(|| format!("fsyncing {}", tmp.display()))?;
    drop(f);
    crate::failpoint::hit(&format!("{failpoint_prefix}::before_rename"))?;
    rename(&tmp, path).ctx(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
    crate::failpoint::hit(&format!("{failpoint_prefix}::after_rename"))?;
    fsync_dir(parent)
}

/// Remove a file, treating "not found" as success.
pub fn remove_if_exists(path: &Path) -> Result<bool> {
    let remove = || fs::remove_file(path);
    #[cfg(feature = "simfs")]
    let removed = crate::simfs::journal::remove(path, remove);
    #[cfg(not(feature = "simfs"))]
    let removed = remove();
    match removed {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io(format!("removing {}", path.display()), e)),
    }
}

/// List regular files in `dir` (non-recursive), sorted by name.
pub fn list_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).ctx(|| format!("listing {}", dir.display()))? {
        let entry = entry.ctx(|| format!("reading entry in {}", dir.display()))?;
        let ft = entry
            .file_type()
            .ctx(|| format!("stat {}", entry.path().display()))?;
        // Symlinks are deliberately not followed (spec §18.1 symlink attacks).
        if ft.is_file() {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

/// List subdirectories of `dir`, sorted by name. Symlinks are ignored.
pub fn list_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).ctx(|| format!("listing {}", dir.display()))? {
        let entry = entry.ctx(|| format!("reading entry in {}", dir.display()))?;
        let ft = entry
            .file_type()
            .ctx(|| format!("stat {}", entry.path().display()))?;
        if ft.is_dir() {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn atomic_write_replaces_contents() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("MANIFEST");
        atomic_write(&p, b"one", "test").unwrap();
        atomic_write(&p, b"two", "test").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        assert!(!tmp_path(&p).exists());
        let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, FILE_MODE);
    }

    #[test]
    fn atomic_write_tolerates_stale_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("X");
        fs::write(tmp_path(&p), b"garbage").unwrap();
        atomic_write(&p, b"ok", "test").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"ok");
    }

    #[test]
    fn create_dir_durable_sets_mode() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("a/b/c");
        create_dir_durable(&d).unwrap();
        let mode = fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, DIR_MODE);
        create_dir_durable(&d).unwrap();
    }

    #[test]
    fn adopt_dir_durable_accepts_parents_it_may_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let d = parent.join("mine");
        adopt_dir_durable(&d).unwrap();
        assert!(d.is_dir());
        let mode = |m| fs::set_permissions(&parent, fs::Permissions::from_mode(m)).unwrap();
        mode(0o311);
        let r = adopt_dir_durable(&d);
        mode(0o700);
        r.unwrap();
        // Relative names and the root.
        adopt_dir_durable(Path::new("src")).unwrap();
        adopt_dir_durable(Path::new("/")).unwrap();
    }

    #[test]
    fn fsync_dir_works_on_this_platform() {
        let dir = tempfile::tempdir().unwrap();
        fsync_dir(dir.path()).unwrap();
        // The parent of a bare relative name.
        fsync_dir(Path::new("name").parent().unwrap()).unwrap();
    }
}
