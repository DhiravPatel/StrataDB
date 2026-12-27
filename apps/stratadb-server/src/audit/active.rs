//! Writes the audit log: repairs the end a crash left, appends, rotates and
//! removes old files (ADR-0069). Everything here runs under the exclusive
//! lock on `audit.log`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use stratadb_common::{failpoint, fsutil, Error, IoResultExt, Result};

use super::chain::{sha256_hex, Line, Position};
use super::files::{self, Files};
use super::scan::{End, Scanner, Step, MAX_TAIL};
use super::Entry;

/// Version of the first record of a rotated log's files.
const FORMAT: u64 = 2;
/// First record of a file that continues another one.
pub(super) const ROTATED: &str = "audit_rotated";
/// The end of an append cut off by a crash was moved to another file.
const TAIL_MOVED: &str = "audit_tail_moved";
/// A rotated file is about to be deleted.
pub(super) const REMOVED: &str = "audit_file_removed";

/// When the server starts a new audit file, and how many it keeps. Rotated
/// files are kept forever unless `keep_files` or `keep_age` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rotation {
    /// Rotate a file that has reached this size.
    pub max_bytes: Option<u64>,
    /// Rotate a file whose first record is this old.
    pub max_age: Option<Duration>,
    /// Keep at most this many rotated files.
    pub keep_files: Option<usize>,
    /// Remove a rotated file when its last record is this old.
    pub keep_age: Option<Duration>,
}

impl Default for Rotation {
    fn default() -> Self {
        Self {
            max_bytes: Some(64 << 20),
            max_age: None,
            keep_files: None,
            keep_age: None,
        }
    }
}

/// The file that begins with `first` is not of a later version: that one is
/// neither read nor written to.
pub(super) fn check_format(first: &Line) -> Result<()> {
    let format = first.record["details"]["format"].as_u64().unwrap_or(0);
    if first.event() == ROTATED && format > FORMAT {
        return Err(Error::FormatVersion {
            what: "audit log",
            found: u32::try_from(format).unwrap_or(u32::MAX),
            supported: format!("1..={FORMAT}"),
        });
    }
    Ok(())
}

fn older(ts_ns: Option<i64>, age: Duration, now_ns: i64) -> bool {
    let age = i64::try_from(age.as_nanos()).unwrap_or(i64::MAX);
    ts_ns.is_some_and(|t| now_ns.saturating_sub(t) >= age)
}

/// `audit.log`, locked and ending with a complete record (or empty).
#[derive(Debug)]
pub(super) struct Active {
    dir: PathBuf,
    path: PathBuf,
    file: File,
    /// Number and time of its first record.
    first: Option<(u64, Option<i64>)>,
    next: Position,
    files: Files,
}

impl Active {
    /// `known`: the hash of the last record the caller has fsynced itself.
    pub fn open(path: &Path, known: Option<&str>) -> Result<Self> {
        let dir = path.parent().unwrap_or(Path::new("")).to_path_buf();
        let file = files::lock_for_append(path, &dir)?;
        let mut a = Self {
            files: Files::list(&dir)?,
            dir,
            path: path.to_path_buf(),
            file,
            first: None,
            next: Position::start(),
        };
        if let Some(line) = files::first_line(&a.file)? {
            check_format(&line)?;
            let at = Position::before(&line).map_err(|why| Error::corruption(a.loc(), why))?;
            a.first = Some((at.seq, line.ts_ns()));
        }
        // Of a process that died: only the one with the lock writes them.
        for p in &a.files.tmp {
            fsutil::remove_if_exists(p)?;
        }
        if a.len()? > 0 {
            a.next = match files::last_line(&a.file)? {
                Some(line) => {
                    Position::after(&line).map_err(|why| Error::corruption(a.loc(), why))?
                }
                None => a.repair()?,
            };
        }
        if a.len()? == 0 && !a.files.rotated.is_empty() {
            return Err(files::missing(path));
        }
        // A file that is new, or was put in place by a rotation that may have
        // ended there, is only certain to survive once its directory entry is
        // durable.
        if a.first.is_none_or(|(seq, _)| a.next.seq == seq + 1) {
            fsutil::fsync_dir(&a.dir)?;
        }
        // Another process wrote what is there, and may have died before its
        // fsync. Appended to as it is, a power loss could take it and leave
        // the new record behind the gap.
        if known != Some(a.next.prev.as_str()) {
            a.sync()?;
        }
        a.report_torn()?;
        Ok(a)
    }

    fn sync(&self) -> Result<()> {
        fsutil::sync_file(&self.file, &self.path, false).ctx(|| "fsyncing audit log".to_owned())
    }

    fn loc(&self) -> String {
        self.path.display().to_string()
    }

    pub fn last_hash(&self) -> &str {
        &self.next.prev
    }

    fn len(&self) -> Result<u64> {
        let m = self.file.metadata().ctx(|| "stat audit log".to_owned())?;
        Ok(m.len())
    }

    /// The file does not end with a complete record. Finish the last one if
    /// only its newline is missing; move what a crash left of an append to a
    /// file of its own; refuse anything else.
    fn repair(&mut self) -> Result<Position> {
        let len = self.len()?;
        let mut f = &self.file;
        f.seek(SeekFrom::Start(0))
            .ctx(|| "seek audit log".to_owned())?;
        let mut scan = Scanner::new(f.take(len), len, self.loc(), true, None);
        let end = loop {
            if let Step::End(end) = scan.next()? {
                break end;
            }
        };
        let next = scan.position().cloned().unwrap_or_else(Position::start);
        match end {
            End::Clean => {}
            End::Unterminated => self.append(b"\n")?,
            // A rotation puts a file in place with its first record complete.
            End::Torn { offset: 0, .. } if !self.files.rotated.is_empty() => {
                return Err(files::missing(&self.path));
            }
            End::Torn { offset, len } => self.move_tail(offset, len, next.seq)?,
        }
        Ok(next)
    }

    /// Durable copy first, then cut the bytes off. Until `report_torn` has
    /// written the record about it, the number in the name of the copy is
    /// that of the next record, so a crash in between is noticed.
    fn move_tail(&mut self, offset: u64, len: u64, seq: u64) -> Result<()> {
        let mut tail = Vec::new();
        let mut f = &self.file;
        f.seek(SeekFrom::Start(offset))
            .ctx(|| "seek audit log".to_owned())?;
        f.take(len)
            .read_to_end(&mut tail)
            .ctx(|| "read audit log".to_owned())?;
        let to = files::torn_path(&self.dir, seq, &sha256_hex(&tail));
        fsutil::atomic_write(&to, &tail, "audit::tail")?;
        fsutil::set_len(&self.file, &self.path, offset)
            .ctx(|| format!("truncating {}", self.path.display()))?;
        failpoint::hit("audit::tail::after_truncate")?;
        tracing::warn!(
            component = "audit",
            bytes = len,
            moved_to = %to.display(),
            "the last audit record was cut off by a crash"
        );
        // A crash after the copy leaves it for the next process to find.
        if !self.files.torn.iter().any(|(_, p)| *p == to) {
            self.files.torn.push((seq, to));
        }
        Ok(())
    }

    /// Write the record about tails that were moved and not reported yet.
    fn report_torn(&mut self) -> Result<()> {
        let mut moved = Vec::new();
        for (_, p) in self.files.torn.iter().filter(|(s, _)| *s == self.next.seq) {
            let mut b = Vec::new();
            File::open(p)
                .and_then(|f| f.take(MAX_TAIL).read_to_end(&mut b))
                .ctx(|| format!("reading {}", p.display()))?;
            moved.push(json!({"file": files::name(p), "bytes": b.len(), "sha256": sha256_hex(&b)}));
        }
        if moved.is_empty() {
            return Ok(());
        }
        // The cut is durable before anything is written in its place.
        self.sync()?;
        self.write(&[Entry::new(TAIL_MOVED, None, json!({"files": moved}))])
    }

    /// Append `entries` with one fsync; on failure none of them stays.
    pub fn write(&mut self, entries: &[Entry]) -> Result<()> {
        let mut next = self.next.clone();
        let mut bytes = Vec::new();
        for e in entries {
            next.write(e, &mut bytes)?;
        }
        if let Some(action) = failpoint::eval("audit::torn_write") {
            // A crash in the middle of write(2).
            let _ = fsutil::append(&self.file, &self.path, &bytes[..bytes.len() / 2]);
            failpoint::fire("audit::torn_write", action)?;
        }
        self.append(&bytes)?;
        failpoint::hit("audit::after_sync")?;
        self.next = next;
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> Result<()> {
        append_or_undo(&self.file, &self.path, bytes, |f| {
            failpoint::hit("audit::before_sync")?;
            fsutil::sync_file(f, &self.path, true).ctx(|| "fsyncing audit log".to_owned())
        })
    }

    pub fn is_due(&self, r: &Rotation, now_ns: i64) -> Result<bool> {
        let Some((first, ts)) = self.first else {
            return Ok(false);
        };
        let len = self.len()?;
        // A file with one record would be replaced by one like it.
        Ok(self.next.seq > first + 1
            && (r.max_bytes.is_some_and(|max| len >= max)
                || r.max_age.is_some_and(|age| older(ts, age, now_ns))))
    }

    /// Give `audit.log` its final name and replace it with a file that
    /// continues it. `audit.log` exists at every moment, and is complete
    /// under its final name before the replacement.
    pub fn rotate(self) -> Result<()> {
        let Some((first, _)) = self.first else {
            return Ok(());
        };
        if self.path.is_symlink() {
            return Err(Error::unsupported(format!(
                "{} is a symbolic link; it is not rotated",
                self.path.display()
            )));
        }
        let to = files::rotated_path(&self.dir, first);
        // The name exists after an earlier attempt.
        if self
            .files
            .rotated
            .last()
            .is_some_and(|(seq, _)| *seq == first)
        {
            if !files::is_leftover(&to, &self.file)? {
                return Err(Error::corruption(
                    to.display().to_string(),
                    "not the audit log being rotated",
                ));
            }
            fsutil::remove_if_exists(&to)?;
        }
        fsutil::hard_link(&self.path, &to)
            .ctx(|| format!("linking {} to {}", self.path.display(), to.display()))?;
        failpoint::hit("audit::rotate::after_link")?;
        fsutil::fsync_dir(&self.dir)?;
        let mut next = self.next.clone();
        let header = Entry::new(
            ROTATED,
            None,
            json!({
                "format": FORMAT,
                "previous_file": files::name(&to),
                "previous_hash": next.prev.clone(),
            }),
        );
        let mut line = Vec::new();
        next.write(&header, &mut line)?;
        fsutil::atomic_write(&self.path, &line, "audit::rotate")
    }

    /// Delete the oldest rotated files `r` does not keep. The record about a
    /// file is durable before the file is deleted, and one deletion before
    /// the next, so what is left is always the end of the chain. The records
    /// are written one by one: of several, a power loss could keep a later one
    /// and lose an earlier one.
    pub fn prune(&mut self, r: &Rotation, now_ns: i64) -> Result<()> {
        if r.keep_files.is_none() && r.keep_age.is_none() {
            return Ok(());
        }
        let mut rotated = std::mem::take(&mut self.files.rotated);
        // Left by a rotation that did not finish: another name of audit.log.
        rotated.retain(|(seq, _)| self.first.is_some_and(|(first, _)| *seq != first));
        let mut doomed = Vec::new();
        for (i, (seq, path)) in rotated.iter().enumerate() {
            let corrupt = |why: &str| Error::corruption(path.display().to_string(), why);
            let f = File::open(path).ctx(|| format!("opening {}", path.display()))?;
            let last = files::last_line(&f)?.ok_or_else(|| corrupt("last record damaged"))?;
            let excess = r.keep_files.is_some_and(|keep| rotated.len() - i > keep);
            if !excess
                && !r
                    .keep_age
                    .is_some_and(|age| older(last.ts_ns(), age, now_ns))
            {
                break;
            }
            let end = Position::after(&last).map_err(corrupt)?;
            let continued = match rotated.get(i + 1) {
                Some((_, p)) => {
                    files::first_line(&File::open(p).ctx(|| format!("opening {}", p.display()))?)?
                }
                None => files::first_line(&self.file)?,
            };
            if continued.and_then(|l| Position::before(&l).ok()).as_ref() != Some(&end) {
                return Err(corrupt("not removed: the next file does not continue it"));
            }
            let bytes = f.metadata().ctx(|| "stat audit file".to_owned())?.len();
            let torn: Vec<_> = self
                .files
                .torn
                .iter()
                .filter(|(s, _)| (*seq..end.seq).contains(s))
                .map(|(_, p)| p.clone())
                .collect();
            let entry = Entry::new(
                REMOVED,
                None,
                json!({
                    "file": files::name(path),
                    "bytes": bytes,
                    "first_seq": seq,
                    "last_seq": end.seq - 1,
                    "last_hash": end.prev,
                    "torn_files": torn.iter().map(|p| files::name(p)).collect::<Vec<_>>(),
                }),
            );
            doomed.push((entry, path, torn));
        }
        for (entry, path, torn) in doomed {
            self.write(&[entry])?;
            failpoint::hit("audit::prune::after_record")?;
            for p in &torn {
                fsutil::remove_if_exists(p)?;
            }
            if !torn.is_empty() {
                // Not left without the file that mentions them.
                fsutil::fsync_dir(&self.dir)?;
            }
            fsutil::remove_if_exists(path)?;
            failpoint::hit("audit::prune::after_delete")?;
            fsutil::fsync_dir(&self.dir)?;
        }
        Ok(())
    }
}

/// Append `bytes` and `sync`. On failure the file gets its old length back:
/// a retry would repeat the lines already in the file.
pub(super) fn append_or_undo(
    f: &File,
    path: &Path,
    bytes: &[u8],
    sync: impl FnOnce(&File) -> Result<()>,
) -> Result<()> {
    let len = f.metadata().ctx(|| "stat audit log".to_owned())?.len();
    let written = fsutil::append(f, path, bytes)
        .ctx(|| "appending audit record".to_owned())
        .and_then(|()| sync(f));
    if written.is_err() {
        let undone = fsutil::set_len(f, path, len).and_then(|()| fsutil::sync_file(f, path, true));
        if let Err(e) = undone {
            tracing::error!(component = "audit", error = %e, "a failed append could not be undone");
        }
    }
    written
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::audit::{check, AuditLog};
    use stratadb_common::ErrorKind;

    #[test]
    fn a_file_of_a_later_format_is_neither_read_nor_written() {
        for (format, supported) in [(FORMAT, true), (FORMAT + 1, false)] {
            let dir = tempfile::tempdir().unwrap();
            let log = AuditLog::open(dir.path()).unwrap();
            let details = json!({"format": format, "previous_file": "x", "previous_hash": "y"});
            log.record(ROTATED, None, details).unwrap();
            let path = AuditLog::path_for(dir.path());
            // Nor is what a crash left at its end touched.
            let mut f = File::options().append(true).open(&path).unwrap();
            f.write_all(b"{\"ha").unwrap();
            let before = std::fs::read(&path).unwrap();
            let written = log.record("test", None, json!({}));
            if supported {
                written.unwrap();
                assert_eq!(check(dir.path()).unwrap().records, 3);
                continue;
            }
            for e in [written.unwrap_err(), check(dir.path()).unwrap_err()] {
                assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
            }
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn a_file_must_name_the_one_before_it() {
        let dir = tempfile::tempdir().unwrap();
        AuditLog::open(dir.path())
            .unwrap()
            .record("test", None, json!({}))
            .unwrap();
        let path = AuditLog::path_for(dir.path());
        let old = files::rotated_path(path.parent().unwrap(), 0);
        std::fs::rename(&path, &old).unwrap();
        let last = files::last_line(&File::open(&old).unwrap())
            .unwrap()
            .unwrap();
        let (name, hash) = (files::name(&old), last.hash.clone());
        for (previous, previous_hash, intact) in [
            (name.as_str(), hash.as_str(), true),
            ("audit-00000000000000000001.log", &hash, false),
            (&name, "genesis", false),
        ] {
            let details = json!({
                "format": FORMAT, "previous_file": previous, "previous_hash": previous_hash,
            });
            let mut line = Vec::new();
            Position::after(&last)
                .unwrap()
                .write(&Entry::new(ROTATED, None, details), &mut line)
                .unwrap();
            std::fs::write(&path, &line).unwrap();
            let s = check(dir.path()).unwrap();
            assert_eq!(s.broken.is_none(), intact, "{:?}", s.broken);
        }
    }
}
