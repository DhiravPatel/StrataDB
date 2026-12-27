//! Where a backup or a restored database may be put, and the `<name>.tmp`
//! beside it in which it is assembled (ADR-0070). Everything is refused before
//! the first byte is copied.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;

use super::*;

/// What a backup or a restore that did not finish may have left in its
/// `<name>.tmp`. A directory with anything else in it is not ours to delete.
const ASSEMBLED: &[&str] = &[
    "BACKUP",
    "BACKUP.tmp",
    "KEYRING",
    "MANIFEST",
    "MANIFEST.tmp",
    SEGMENTS_DIR,
    WAL_DIR,
];

/// Whether something can be assembled beside `dest` and renamed to it: `dest`
/// has a name of its own, is not a symbolic link, is absent or an empty
/// directory, and neither it nor its `.tmp` contains `source`, or is in it.
/// `what` and `source_is` name the two in messages.
pub(super) fn check(dest: &Path, what: &str, source: &Path, source_is: &str) -> Result<()> {
    let refuse = |why: String| {
        Err(Error::invalid_input(format!(
            "{what} {}: {why}",
            dest.display()
        )))
    };
    let typed = dest.as_os_str().as_bytes();
    let end = typed.iter().rposition(|b| *b != b'/').map_or(0, |i| i + 1);
    let name = typed[..end].rsplit(|b| *b == b'/').next();
    if matches!(name, None | Some(b"" | b"." | b"..")) {
        return refuse("must end in the name of a directory, not in \".\" or \"..\"".into());
    }
    // Without a trailing slash, which would follow a link.
    let dest = dest.components().as_path();
    if is_link(dest) {
        return refuse("is a symbolic link; give the directory itself".into());
    }
    let tmp = fsutil::tmp_path(dest);
    for p in [dest, &tmp] {
        let what_overlaps = match overlap(p, source)? {
            None => continue,
            Some(Overlap::Same) => "is",
            Some(Overlap::Inside) => "is inside",
            Some(Overlap::Contains) => "contains",
        };
        let whose = if p == dest {
            String::new()
        } else {
            format!("is assembled in {}, which ", p.display())
        };
        return refuse(format!(
            "{whose}{what_overlaps} {source_is} {}",
            source.display()
        ));
    }
    if fs::symlink_metadata(dest).is_ok() {
        let empty = dest.is_dir()
            && fs::read_dir(dest)
                .ctx(|| format!("listing {}", dest.display()))?
                .next()
                .is_none();
        if !empty {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "{what} {} already exists and is not empty; refusing to overwrite",
                    dest.display()
                ),
            ));
        }
    }
    if let Some(foreign) = not_ours(&tmp)? {
        return Err(Error::new(
            ErrorKind::AlreadyExists,
            format!(
                "{what} {} is assembled in {}, but that exists and is not what an unfinished \
                 backup or restore leaves ({foreign}); move it away",
                dest.display(),
                tmp.display()
            ),
        ));
    }
    Ok(())
}

fn is_link(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink())
}

/// Why `tmp`, if it exists, was not left by a backup or a restore.
fn not_ours(tmp: &Path) -> Result<Option<String>> {
    let Ok(m) = fs::symlink_metadata(tmp) else {
        return Ok(None);
    };
    if !m.is_dir() {
        return Ok(Some("not a directory".into()));
    }
    for entry in fs::read_dir(tmp).ctx(|| format!("listing {}", tmp.display()))? {
        let name = entry
            .ctx(|| format!("listing {}", tmp.display()))?
            .file_name();
        if !ASSEMBLED.iter().any(|a| name == *a) {
            return Ok(Some(format!("it holds {}", name.to_string_lossy())));
        }
    }
    Ok(None)
}

enum Overlap {
    Same,
    Inside,
    Contains,
}

/// How the place `a` lies to the place `b`, neither of which need exist, once
/// links on the way are followed.
fn overlap(a: &Path, b: &Path) -> Result<Option<Overlap>> {
    let (a, b) = (resolve(a)?, resolve(b)?);
    Ok(match (within(&a, &b), within(&b, &a)) {
        (true, true) => Some(Overlap::Same),
        (true, false) => Some(Overlap::Inside),
        (false, true) => Some(Overlap::Contains),
        (false, false) => None,
    })
}

/// Whether the resolved path `a` is `b` or in it. Directories are compared as
/// such too: a file system may ignore the case of names.
fn within(a: &Path, b: &Path) -> bool {
    let id = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let b_id = id(b);
    a.starts_with(b) || (b_id.is_some() && a.ancestors().any(|p| id(p) == b_id))
}

/// The absolute path of `p` without links, as far as it exists.
fn resolve(p: &Path) -> Result<PathBuf> {
    let p = std::path::absolute(p).ctx(|| format!("resolving {}", p.display()))?;
    for base in p.ancestors() {
        if let Ok(real) = fs::canonicalize(base) {
            let rest = p.strip_prefix(base).unwrap_or(Path::new(""));
            // Of a path that does not exist, `..` has no meaning yet.
            if rest.components().any(|c| c.as_os_str() == "..") {
                break;
            }
            return Ok(real.join(rest));
        }
    }
    Err(Error::invalid_input(format!(
        "cannot tell where {} is: \"..\" follows a directory that does not exist",
        p.display()
    )))
}

/// Assemble something in a new `<dest>.tmp` with `fill` and rename it to
/// `dest`. If that fails, the temporary directory is deleted, or named in the
/// error.
pub(super) fn assemble<T>(dest: &Path, fill: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let tmp = fsutil::tmp_path(dest);
    if tmp.exists() {
        fsutil::remove_dir_all(&tmp)?;
    }
    let done = (|| {
        fsutil::adopt_dir_durable(&tmp)?;
        let out = fill(&tmp)?;
        fsync_tree(&tmp)?;
        if dest.exists() {
            fsutil::remove_dir(dest).ctx(|| format!("removing empty {}", dest.display()))?;
        }
        fsutil::rename(&tmp, dest).ctx(|| format!("renaming {} into place", tmp.display()))?;
        Ok(out)
    })();
    let out = match done {
        Ok(out) => out,
        Err(e) if !tmp.exists() => return Err(e),
        Err(e) => {
            let Err(left) = fsutil::remove_dir_all(&tmp) else {
                return Err(e);
            };
            return Err(Error::new(
                e.kind(),
                format!("{e}; {} is left behind ({left}): delete it", tmp.display()),
            ));
        }
    };
    if let Some(parent) = dest.parent() {
        fsutil::fsync_dir(parent)?;
    }
    Ok(out)
}

fn fsync_tree(dir: &Path) -> Result<()> {
    for d in fsutil::list_dirs(dir)? {
        fsync_tree(&d)?;
    }
    fsutil::fsync_dir(dir)
}
