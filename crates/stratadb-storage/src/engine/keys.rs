//! Encryption keys of data directories at rest (ADR-0024, ADR-0070): which
//! file needs which data key, and rotations that cover several directories.
//!
//! The server keeps its query log in a directory of its own, with its own
//! KEYRING and data keys under the same key-encryption key. A rotation changes
//! one KEYRING after the other, each atomically. One that stops in between
//! leaves every directory usable, and repeating it does only what is missing.

use stratadb_common::io::{IoFile, RandomRead};
use stratadb_crypto::{container, KeyProvider, Keyring};

use super::*;
use crate::manifest::MANIFEST_FILE;

/// The data key a file needs, judged by its header (no key is used).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileKey {
    DataKey(u32),
    Plaintext,
    /// Encrypted, but nothing in the file says with which data key: a WAL tail
    /// set aside by `strata wal truncate-damaged`, or a damaged header.
    Encrypted,
    /// Neither recognised as encrypted nor as a StrataDB file in the clear.
    Unrecognized,
}

/// A file of a data directory that holds event data, or names of tenants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyedFile {
    pub path: PathBuf,
    /// `manifest`, `wal`, `segments` (obsolete ones too) or `quarantine`.
    pub kind: &'static str,
    pub bytes: u64,
    pub key: FileKey,
}

/// `dir` and every directory below it, in no particular order.
pub(super) fn with_subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut all = vec![dir.to_path_buf()];
    let mut next = 0;
    while let Some(d) = all.get(next) {
        let below = fsutil::list_dirs(d)?;
        all.extend(below);
        next += 1;
    }
    Ok(all)
}

/// The directories that hold the files of the data directory `dir`, with their
/// kind. An operator may have sorted files into directories below them.
fn data_dirs(dir: &Path) -> Result<Vec<(&'static str, PathBuf)>> {
    let mut dirs = Vec::new();
    for kind in [WAL_DIR, SEGMENTS_DIR, QUARANTINE_DIR] {
        let d = dir.join(kind);
        if d.is_dir() {
            dirs.extend(with_subdirs(&d)?.into_iter().map(|d| (kind, d)));
        }
    }
    Ok(dirs)
}

/// The files of the data directory `dir` and the data key each needs. Empty
/// files need none and are left out, and so are links. Works while an engine
/// uses the directory.
pub fn files_by_key(dir: &Path) -> Result<Vec<KeyedFile>> {
    let mut files = vec![("manifest", dir.join(MANIFEST_FILE))];
    for (kind, d) in data_dirs(dir)? {
        files.extend(fsutil::list_files(&d)?.into_iter().map(|f| (kind, f)));
    }
    let io = stratadb_common::io::default_io();
    let mut out = Vec::new();
    for (kind, path) in files {
        match file_key(&io, &path) {
            Ok(Some((bytes, key))) => out.push(KeyedFile {
                path,
                kind,
                bytes,
                key,
            }),
            Ok(None) => {}
            // Deleted meanwhile by a running engine.
            Err(e) if stratadb_common::io::is_not_found(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Size of the file `path` and the data key it needs; `None` if it is empty.
pub(super) fn file_key(
    io: &Arc<dyn stratadb_common::io::IoEngine>,
    path: &Path,
) -> Result<Option<(u64, FileKey)>> {
    use stratadb_wal::format::{decode_header, ENC_EXT_LEN, HEADER_LEN};
    let f = IoFile::open(Arc::clone(io), path)?;
    let bytes = f.len();
    let head = f.read_vec(0, bytes.min((HEADER_LEN + ENC_EXT_LEN) as u64) as usize)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if head.is_empty() {
        return Ok(None);
    }
    let key = if container::is_sealed(&head) {
        container::Header::decode(&head, &name)
            .map_or(FileKey::Encrypted, |h| FileKey::DataKey(h.dek_id))
    } else if let Ok(h) = decode_header(&head, &name) {
        h.encryption
            .map_or(FileKey::Plaintext, |e| FileKey::DataKey(e.dek_id))
    } else if name.contains(ENCRYPTED_TAIL) {
        FileKey::Encrypted
    } else if head.starts_with(&stratadb_segment::MAGIC)
        || head.starts_with(b"STRATADB-MANIFEST ")
        || name.contains(PLAINTEXT_TAIL)
    {
        FileKey::Plaintext
    } else {
        FileKey::Unrecognized
    };
    Ok(Some((bytes, key)))
}

/// What a rotation left in one directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotatedKeyring {
    /// Fingerprint of the key-encryption key.
    pub key_id: String,
    pub active_data_key: u32,
    /// `false`: an earlier rotation that stopped half-way had done it already.
    pub rotated: bool,
}

/// A directory, locked, and its KEYRING; `true` if there is nothing to do.
type Opened<'a> = (&'a Path, Option<(DirLock, Keyring, bool)>);

/// Lock and load every KEYRING of `dirs`, so that a directory in use or a
/// wrong key is found before anything changes.
fn open_all<'a>(
    dirs: &[&'a Path],
    load: impl Fn(&Path) -> Result<(Keyring, bool)>,
) -> Result<Vec<Opened<'a>>> {
    let open = |dir: &'a Path| -> Result<Opened<'a>> {
        if !Keyring::exists(dir) {
            return Ok((dir, None));
        }
        let lock = acquire_lock(dir)?;
        let (ring, done) = load(dir)?;
        Ok((dir, Some((lock, ring, done))))
    };
    dirs.iter().map(|d| open(d)).collect()
}

fn load(dir: &Path, key: &dyn KeyProvider) -> Result<Keyring> {
    Keyring::load(dir, key)?.ok_or_else(|| Error::internal("KEYRING disappeared"))
}

fn rotate_all(
    mut all: Vec<Opened<'_>>,
    rotate: impl Fn(&mut Keyring, &Path) -> Result<()>,
) -> Result<Vec<Option<RotatedKeyring>>> {
    let mut changed: Vec<String> = Vec::new();
    for (dir, opened) in &mut all {
        let Some((_, ring, done)) = opened else {
            continue;
        };
        let step = if *done {
            // The process that rotated it may have died before this.
            fsutil::fsync_dir(dir)
        } else {
            rotate(ring, dir)
        };
        if let Err(e) = step {
            if changed.is_empty() {
                return Err(e);
            }
            return Err(Error::new(
                e.kind(),
                format!(
                    "rotated in {}, but not in {}: {e}. Each is usable as it is; repeat the \
                     same command to finish, before the server starts",
                    changed.join(", "),
                    dir.display()
                ),
            ));
        }
        changed.push(dir.display().to_string());
    }
    Ok(all
        .into_iter()
        .map(|(_, opened)| {
            opened.map(|(_, ring, done)| RotatedKeyring {
                key_id: ring.kek_id().to_owned(),
                active_data_key: ring.active().0,
                rotated: !done,
            })
        })
        .collect())
}

/// Wrap the data keys of every directory in `dirs` with the key-encryption key
/// `new` instead of `old`. The result has `None` for a directory without a
/// KEYRING. One that is under `new` already is left alone.
pub fn rotate_key_encryption_key(
    dirs: &[&Path],
    old: &dyn KeyProvider,
    new: &dyn KeyProvider,
) -> Result<Vec<Option<RotatedKeyring>>> {
    let all = open_all(dirs, |dir| match Keyring::load(dir, new) {
        Ok(Some(ring)) => Ok((ring, true)),
        _ => Ok((load(dir, old)?, false)),
    })?;
    if !all.iter().any(|(_, o)| matches!(o, Some((_, _, false)))) {
        return Err(Error::invalid_input("the new key is the current key"));
    }
    rotate_all(all, |ring, dir| ring.rotate_kek(dir, new))
}

/// Give every directory in `dirs` a new data key for new files. The result has
/// `None` for a directory without a KEYRING.
///
/// No file needs the data key of a rotation until the next engine opens the
/// directory. So if some directories have such an unused key and others do not,
/// an earlier rotation stopped between them, and only the others get one.
pub fn rotate_data_keys(
    dirs: &[&Path],
    key: &dyn KeyProvider,
) -> Result<Vec<Option<RotatedKeyring>>> {
    let mut all = open_all(dirs, |dir| {
        let ring = load(dir, key)?;
        let active = FileKey::DataKey(ring.active().0);
        let unused = !files_by_key(dir)?.iter().any(|f| f.key == active);
        Ok((ring, unused))
    })?;
    if all.iter().all(|(_, o)| !matches!(o, Some((_, _, false)))) {
        // A rotation repeated after it was complete: a request for another one.
        for (_, _, unused) in all.iter_mut().filter_map(|(_, o)| o.as_mut()) {
            *unused = false;
        }
    }
    rotate_all(all, |ring, dir| ring.rotate_dek(dir).map(|_| ()))
}

/// Result of [`remove_unused_data_keys`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemovedKeys {
    pub removed: Vec<u32>,
    /// Older data keys that stay.
    pub kept: Vec<u32>,
    /// The files they stay for: under one of them, or encrypted in a way that
    /// does not tell the key, or not recognised, or a link.
    pub needed_by: Vec<PathBuf>,
}

/// The symbolic links in `dir`. They are not followed, so nothing is known of
/// the file behind one.
fn links(dir: &Path) -> Result<Vec<PathBuf>> {
    let listing = || format!("listing {}", dir.display());
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).ctx(listing)? {
        let entry = entry.ctx(listing)?;
        if entry.file_type().ctx(listing)?.is_symlink() {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

/// Remove from the KEYRING of `dir` every data key that no file needs any
/// more. The active one always stays, and so do all others while there is a
/// file whose key cannot be told, or a link, which may lead to one.
pub fn remove_unused_data_keys(dir: &Path, key: &dyn KeyProvider) -> Result<RemovedKeys> {
    let _lock = acquire_lock(dir)?;
    let mut ring = load(dir, key)?;
    let active = ring.active().0;
    // A file that power loss could still bring back needs its key too.
    fsutil::fsync_dir(dir)?;
    let mut out = RemovedKeys::default();
    // One of the directories may be a link to a disk that is not there now.
    let absent = links(dir)?.into_iter().filter(|l| !l.is_dir());
    out.needed_by.extend(absent);
    for (_, d) in data_dirs(dir)? {
        fsutil::fsync_dir(&d)?;
        out.needed_by.extend(links(&d)?);
    }
    let mut needed = BTreeSet::new();
    let mut unknown = !out.needed_by.is_empty();
    for f in files_by_key(dir)? {
        match f.key {
            FileKey::Plaintext => continue,
            FileKey::DataKey(id) if id == active => continue,
            FileKey::DataKey(id) => {
                needed.insert(id);
            }
            FileKey::Encrypted | FileKey::Unrecognized => unknown = true,
        }
        out.needed_by.push(f.path);
    }
    for id in ring.dek_ids().into_iter().filter(|id| *id != active) {
        if unknown || needed.contains(&id) {
            out.kept.push(id);
        } else {
            out.removed.push(id);
        }
    }
    if out.kept.is_empty() {
        // Nothing depends on what the files look like.
        out.needed_by.clear();
    }
    if !out.removed.is_empty() {
        ring.remove_deks(dir, &out.removed)?;
    }
    Ok(out)
}
