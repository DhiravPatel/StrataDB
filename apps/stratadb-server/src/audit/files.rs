//! The files of the audit log: names, locking, and reading their ends.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use stratadb_common::{fsutil, Error, IoResultExt, Result};

use super::chain::{Line, MAX_LINE};

/// Attempts to lock `audit.log` while other processes rotate it.
const LOCK_ATTEMPTS: usize = 100;
/// A reader waits this long for the lock.
const READ_LOCK_WAIT: Duration = Duration::from_secs(10);

/// Files with the number in their name, ascending.
pub(super) type Numbered = Vec<(u64, PathBuf)>;

/// Files beside `audit.log`.
#[derive(Debug, Default)]
pub(super) struct Files {
    /// `audit-<first seq>.log`: finished files, oldest first.
    pub rotated: Numbered,
    /// `audit-<seq>-<hash>.torn`: ends of appends cut off by a crash, with
    /// the number of the record that reports them.
    pub torn: Numbered,
    /// Unfinished copies of what is still in `audit.log`.
    pub tmp: Vec<PathBuf>,
}

pub(super) fn rotated_path(dir: &Path, first_seq: u64) -> PathBuf {
    dir.join(format!("audit-{first_seq:020}.log"))
}

pub(super) fn torn_path(dir: &Path, seq: u64, sha256: &str) -> PathBuf {
    let hash = sha256.get(..16).unwrap_or(sha256);
    dir.join(format!("audit-{seq:020}-{hash}.torn"))
}

fn parse_seq(digits: &str) -> Option<u64> {
    (digits.len() == 20 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

pub(super) fn name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl Files {
    pub fn list(dir: &Path) -> Result<Self> {
        let mut out = Self::default();
        for p in fsutil::list_files(dir)? {
            let name = name(&p);
            if name == "audit.log.tmp" || name.starts_with("audit-") && name.ends_with(".torn.tmp")
            {
                out.tmp.push(p);
                continue;
            }
            let Some(rest) = name.strip_prefix("audit-") else {
                continue;
            };
            if let Some(seq) = rest.strip_suffix(".log").and_then(parse_seq) {
                out.rotated.push((seq, p));
            } else if let Some((seq, _)) = rest
                .strip_suffix(".torn")
                .and_then(|r| r.split_once('-'))
                .and_then(|(seq, hash)| Some((parse_seq(seq)?, hash)))
            {
                out.torn.push((seq, p));
            }
        }
        Ok(out)
    }
}

/// `audit.log` is replaced, never removed.
pub(super) fn missing(path: &Path) -> Error {
    Error::corruption(
        path.display().to_string(),
        "missing or without a complete first record, although older audit files exist",
    )
}

/// Whether `path` still names the open file `f`.
fn is_current(f: &File, path: &Path) -> Result<bool> {
    let open = f.metadata().ctx(|| "stat audit log".to_owned())?;
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.dev() == open.dev() && m.ino() == open.ino()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io(format!("stat {}", path.display()), e)),
    }
}

fn busy(path: &Path) -> Error {
    Error::unavailable(format!("{} is locked by another process", path.display()))
}

/// `audit.log`, created if there is no log yet, open for appending and
/// locked against every other process.
pub(super) fn lock_for_append(path: &Path, dir: &Path) -> Result<File> {
    for _ in 0..LOCK_ATTEMPTS {
        let f = match OpenOptions::new().append(true).read(true).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if !Files::list(dir)?.rotated.is_empty() {
                    return Err(missing(path));
                }
                match fsutil::create_new_file(path) {
                    Err(Error::Io { source, .. }) if source.kind() == ErrorKind::AlreadyExists => {}
                    r => drop(r?),
                }
                continue;
            }
            Err(e) => return Err(Error::io(format!("opening {}", path.display()), e)),
        };
        f.lock().ctx(|| "locking audit log".to_owned())?;
        // Another process may have rotated the log while this one waited.
        if is_current(&f, path)? {
            return Ok(f);
        }
    }
    Err(busy(path))
}

/// `audit.log` with its length, and the rotated files, at a moment when nobody
/// was writing.
pub(super) fn open_for_reading(path: &Path, dir: &Path) -> Result<(Option<(File, u64)>, Numbered)> {
    let deadline = Instant::now() + READ_LOCK_WAIT;
    loop {
        let f = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok((None, Files::list(dir)?.rotated))
            }
            Err(e) => return Err(Error::io(format!("opening {}", path.display()), e)),
        };
        match f.try_lock_shared() {
            Ok(()) if is_current(&f, path)? => {
                let len = f.metadata().ctx(|| "stat audit log".to_owned())?.len();
                let rotated = Files::list(dir)?.rotated;
                f.unlock().ctx(|| "unlocking audit log".to_owned())?;
                return Ok((Some((f, len)), rotated));
            }
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
            Err(TryLockError::Error(e)) => return Err(Error::io("locking audit log", e)),
        }
        if Instant::now() >= deadline {
            return Err(busy(path));
        }
    }
}

/// The first line, if it is a record.
pub(super) fn first_line(f: &File) -> Result<Option<Line>> {
    let mut f = f;
    f.seek(SeekFrom::Start(0))
        .ctx(|| "seek audit log".to_owned())?;
    let mut buf = Vec::new();
    BufReader::new(f.take(MAX_LINE as u64))
        .read_until(b'\n', &mut buf)
        .ctx(|| "read audit log".to_owned())?;
    Ok(Line::parse(&buf).ok())
}

/// The last line, if it is a record and has its newline.
pub(super) fn last_line(f: &File) -> Result<Option<Line>> {
    let mut f = f;
    let len = f.metadata().ctx(|| "stat audit log".to_owned())?.len();
    let max = MAX_LINE as u64 + 1;
    let mut size = 4096;
    loop {
        size = size.min(max).min(len);
        f.seek(SeekFrom::Start(len - size))
            .ctx(|| "seek audit log".to_owned())?;
        let mut buf = Vec::new();
        f.take(size)
            .read_to_end(&mut buf)
            .ctx(|| "read audit log".to_owned())?;
        let Some(line) = buf.strip_suffix(b"\n") else {
            return Ok(None);
        };
        match line.iter().rposition(|b| *b == b'\n') {
            Some(p) => return Ok(Line::parse(&line[p + 1..]).ok()),
            None if size == len => return Ok(Line::parse(line).ok()),
            None if size == max => return Ok(None),
            None => size *= 8,
        }
    }
}

/// A rotation stopped by a crash leaves `audit.log` under both names; a copy
/// of such a directory may hold two files instead, one of them the start of
/// the other. Either way `rotated` holds nothing `audit.log` does not.
pub(super) fn is_leftover(rotated: &Path, current: &File) -> Result<bool> {
    if is_current(current, rotated)? {
        return Ok(true);
    }
    let ctx = || format!("comparing {} with audit.log", rotated.display());
    let old = File::open(rotated).ctx(ctx)?;
    let mut current = current;
    current.seek(SeekFrom::Start(0)).ctx(ctx)?;
    let mut a = BufReader::with_capacity(64 << 10, old);
    let mut b = BufReader::with_capacity(64 << 10, current);
    loop {
        let (x, y) = (a.fill_buf().ctx(ctx)?, b.fill_buf().ctx(ctx)?);
        if x.is_empty() {
            return Ok(true);
        }
        let n = x.len().min(y.len());
        if n == 0 || x[..n] != y[..n] {
            return Ok(false);
        }
        a.consume(n);
        b.consume(n);
    }
}
