//! Verifies and shows the audit log, all files, one line in memory at a time.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use stratadb_common::{Error, IoResultExt, Result};

use super::active::{check_format, REMOVED, ROTATED};
use super::chain::{Line, Position};
use super::files;
use super::scan::{End, Scanner, Step};
use super::AuditLog;

/// What reading the whole log found.
#[derive(Debug, Default)]
pub struct Summary {
    pub files: usize,
    pub bytes: u64,
    /// Records of the intact chain; with `broken` those before the break.
    pub records: u64,
    pub first_seq: Option<u64>,
    /// Number and hash of the last record of the intact chain. Kept
    /// elsewhere, they show later whether records were cut off the end.
    pub last: Option<(u64, String)>,
    /// Bytes at the end that a crash left of an append. The next process that
    /// writes to the log moves them to a file of their own.
    pub torn_bytes: u64,
    /// Where the chain breaks: something was altered or removed.
    pub broken: Option<Error>,
}

/// Which records [`show`] returns; the default is all.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Not older than this (ns since 1970).
    pub since_ns: Option<i64>,
    /// Older than this.
    pub until_ns: Option<i64>,
    /// One of these events (empty: any).
    pub events: Vec<String>,
    pub tenant: Option<String>,
}

impl Filter {
    fn matches(&self, line: &Line) -> bool {
        let ts = line.ts_ns();
        self.since_ns.is_none_or(|t| ts.is_some_and(|ts| ts >= t))
            && self.until_ns.is_none_or(|t| ts.is_some_and(|ts| ts < t))
            && (self.events.is_empty() || self.events.iter().any(|e| e == line.event()))
            && self
                .tenant
                .as_ref()
                .is_none_or(|t| line.record["tenant"].as_str() == Some(t))
    }
}

/// Verify the chain through all files; returns the number of records.
pub fn verify(data_dir: &Path) -> Result<u64> {
    let s = check(data_dir)?;
    s.broken.map_or(Ok(s.records), Err)
}

/// Verify the chain through all files. An error means it could not be read.
pub fn check(data_dir: &Path) -> Result<Summary> {
    walk(data_dir, None)
}

/// Give the stored line of every matching record to `each`, oldest first,
/// and verify the chain on the way. After a break the remaining lines whose
/// record matches its own hash still follow.
pub fn show(
    data_dir: &Path,
    filter: &Filter,
    mut each: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Summary> {
    let mut each = |line: &Line, raw: &[u8]| {
        if filter.matches(line) {
            each(raw)?;
        }
        Ok(())
    };
    walk(data_dir, Some(&mut each))
}

type Each<'a> = &'a mut dyn FnMut(&Line, &[u8]) -> Result<()>;

/// The chain so far.
#[derive(Debug, Default)]
struct Walk {
    out: Summary,
    /// The end of the last file, and its name.
    end: Option<(Position, String)>,
    /// The first record there is does not start the chain: a later one must
    /// say that the files before it were removed.
    unexplained: Option<Position>,
}

fn walk(data_dir: &Path, mut each: Option<Each<'_>>) -> Result<Summary> {
    let path = AuditLog::path_for(data_dir);
    let dir = path.parent().unwrap_or(data_dir);
    if !dir.is_dir() {
        // An error, not an empty log, if the data directory is not there.
        std::fs::metadata(data_dir).ctx(|| format!("reading {}", data_dir.display()))?;
        return Ok(Summary::default());
    }
    let (current, mut rotated) = files::open_for_reading(&path, dir)?;
    let mut w = Walk::default();
    if let (Some((f, _)), Some((seq, p))) = (&current, rotated.last()) {
        let first = files::first_line(f)?.and_then(|l| Position::before(&l).ok());
        if first.is_some_and(|first| first.seq == *seq) && files::is_leftover(p, f)? {
            rotated.pop();
        }
    }
    for (seq, p) in &rotated {
        let f = match File::open(p) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(Error::unavailable(format!(
                    "{} was removed while the log was read; try again",
                    p.display()
                )))
            }
            Err(e) => return Err(Error::io(format!("opening {}", p.display()), e)),
        };
        let len = f.metadata().ctx(|| format!("stat {}", p.display()))?.len();
        w.file(f, len, p, Some(*seq), &mut each)?;
    }
    match current {
        Some((f, len)) if len > 0 || rotated.is_empty() => {
            w.file(f, len, &path, None, &mut each)?
        }
        None if rotated.is_empty() => {}
        _ => {
            w.out.broken.get_or_insert_with(|| files::missing(&path));
        }
    }
    if let (Some(p), None) = (&w.unexplained, &w.out.broken) {
        w.out.broken = Some(Error::corruption(
            dir.display().to_string(),
            format!(
                "the records before number {} are missing, and no record says that their files were removed",
                p.seq
            ),
        ));
    }
    Ok(w.out)
}

impl Walk {
    /// Read one file; `seq` is the number in the name of a rotated one.
    fn file(
        &mut self,
        mut f: File,
        len: u64,
        path: &Path,
        seq: Option<u64>,
        each: &mut Option<Each<'_>>,
    ) -> Result<()> {
        let loc = path.display().to_string();
        f.seek(SeekFrom::Start(0))
            .ctx(|| format!("reading {loc}"))?;
        self.out.files += 1;
        self.out.bytes += len;
        let from = self.end.as_ref().map(|(p, _)| p.clone());
        let mut scan = Scanner::new(f.take(len), len, loc.clone(), seq.is_none(), from);
        let mut first = true;
        while self.out.broken.is_none() {
            let step = match scan.next() {
                Ok(Step::Record(line)) if first => match self.first(&line, seq, &loc) {
                    Ok(()) => Ok(Some(line)),
                    Err(e) => {
                        scan.refuse();
                        Err(e)
                    }
                },
                Ok(Step::Record(line)) => Ok(Some(line)),
                Ok(Step::End(End::Unterminated)) if seq.is_some() => {
                    Err(Error::corruption(&loc, "the end is missing"))
                }
                Ok(Step::End(End::Torn { offset: 0, .. })) if self.end.is_some() => {
                    Err(files::missing(path))
                }
                Ok(Step::End(end)) => {
                    if let End::Torn { len, .. } = end {
                        self.out.torn_bytes = len;
                    }
                    Ok(None)
                }
                Err(e) => Err(e),
            };
            match step {
                Ok(Some(line)) => {
                    first = false;
                    self.record(&line);
                    if let Some(each) = each {
                        each(&line, scan.raw())?;
                    }
                }
                Ok(None) => break,
                Err(e @ Error::Corruption { .. }) => self.out.broken = Some(e),
                Err(e) => return Err(e),
            }
        }
        if self.out.broken.is_some() {
            if let Some(each) = each {
                while let Some(line) = scan.next_after_break()? {
                    each(&line, scan.raw())?;
                }
            }
        } else if let Some(p) = scan.position() {
            self.end = Some((p.clone(), files::name(path)));
        }
        Ok(())
    }

    /// The first record of a file ties it to the file before it.
    fn first(&mut self, line: &Line, seq: Option<u64>, loc: &str) -> Result<()> {
        let bad = |why: &str| Err(Error::corruption(loc, format!("audit line 1: {why}")));
        let at = match Position::before(line) {
            Ok(at) => at,
            Err(why) => return bad(why),
        };
        if seq.is_some_and(|seq| seq != at.seq) {
            return bad("the file name does not match the first record");
        }
        let details = &line.record["details"];
        check_format(line)?;
        if at.seq > 0 && line.event() != ROTATED {
            return bad("does not continue an older file");
        }
        match &self.end {
            Some((end, name))
                if details["previous_file"].as_str() != Some(name)
                    || details["previous_hash"].as_str() != Some(&end.prev) =>
            {
                return bad("names another file as the previous one");
            }
            Some(_) => {}
            None if at.seq > 0 => self.unexplained = Some(at.clone()),
            None => {}
        }
        if self.end.is_none() {
            self.out.first_seq = Some(at.seq);
        }
        Ok(())
    }

    fn record(&mut self, line: &Line) {
        self.out.records += 1;
        self.out.last = Position::after(line).ok().map(|p| (p.seq - 1, p.prev));
        if line.event() == REMOVED {
            let details = &line.record["details"];
            let explains = |p: &Position| {
                details["last_seq"].as_u64() == Some(p.seq - 1)
                    && details["last_hash"].as_str() == Some(&p.prev)
            };
            if self.unexplained.as_ref().is_some_and(explains) {
                self.unexplained = None;
            }
        }
    }
}
