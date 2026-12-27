//! Reads one file of the audit log line by line, checks the chain, and tells
//! an append cut off by a crash from an altered log.

use std::io::{BufRead, BufReader, Read};

use serde::de::IgnoredAny;
use stratadb_common::{Error, IoResultExt, Result};

use super::chain::{Line, Position, MAX_LINE};

/// More than this after the last good record is not the rest of one append.
pub(super) const MAX_TAIL: u64 = 16 << 20;

/// What the file ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    Clean,
    /// The last record is complete, only its newline is missing.
    Unterminated,
    /// `len` bytes from `offset` on are what a crash left of an append.
    Torn {
        offset: u64,
        len: u64,
    },
}

#[derive(Debug)]
pub(super) enum Step {
    Record(Line),
    End(End),
}

#[derive(Debug)]
pub(super) struct Scanner<R> {
    r: BufReader<R>,
    loc: String,
    /// A file that is still written to; only that one can have a torn tail.
    newest: bool,
    len: u64,
    /// The current line, its number from 1, and where it ends.
    buf: Vec<u8>,
    number: u64,
    end: u64,
    /// Where the next record must belong (`None`: anywhere).
    pos: Option<Position>,
    /// The current line has not been returned.
    refused: bool,
}

impl<R: Read> Scanner<R> {
    /// `r` holds `len` bytes; more of them would be a later append.
    pub fn new(r: R, len: u64, loc: String, newest: bool, pos: Option<Position>) -> Self {
        Self {
            r: BufReader::with_capacity(64 << 10, r),
            loc,
            newest,
            len,
            buf: Vec::new(),
            number: 0,
            end: 0,
            pos,
            refused: false,
        }
    }

    /// The current line as stored, without its newline.
    pub fn raw(&self) -> &[u8] {
        self.buf.strip_suffix(b"\n").unwrap_or(&self.buf)
    }

    /// After the last record returned.
    pub fn position(&self) -> Option<&Position> {
        self.pos.as_ref()
    }

    /// Read a line, at most `MAX_LINE` bytes of it; false at the end.
    fn read_line(&mut self) -> Result<bool> {
        self.buf.clear();
        let max = (MAX_LINE as u64).min(self.len - self.end);
        let n = (&mut self.r)
            .take(max)
            .read_until(b'\n', &mut self.buf)
            .ctx(|| format!("reading {}", self.loc))?;
        self.end += n as u64;
        self.number += u64::from(n > 0);
        Ok(n > 0)
    }

    /// The next record. A corruption error is a break in the chain;
    /// [`Scanner::next_after_break`] still returns what follows it.
    pub fn next(&mut self) -> Result<Step> {
        let start = self.end;
        let whole = self.buf.is_empty() || self.buf.ends_with(b"\n");
        if !self.read_line()? {
            return Ok(Step::End(if whole {
                End::Clean
            } else {
                End::Unterminated
            }));
        }
        let why = match self.check() {
            Ok(line) => return Ok(Step::Record(line)),
            Err(why) => why,
        };
        self.refused = true;
        let bad = Error::corruption(&self.loc, format!("audit line {}: {why}", self.number));
        if self.newest && self.is_torn() && self.len - start <= MAX_TAIL {
            // Records after it were written later: it was once complete.
            while self.read_line()? {
                if Line::parse(self.raw()).is_ok() {
                    return Err(bad);
                }
            }
            return Ok(Step::End(End::Torn {
                offset: start,
                len: self.len - start,
            }));
        }
        Err(bad)
    }

    fn check(&mut self) -> Result<Line, &'static str> {
        let line = Line::parse(self.raw())?;
        match &mut self.pos {
            Some(p) => p.follow(&line)?,
            None => {
                Position::before(&line)?;
                self.pos = Some(Position::after(&line)?);
            }
        }
        Ok(line)
    }

    /// Whether the current line, which is not a record, can be what a crash
    /// left: it stops in the middle of the JSON, or holds zero bytes (blocks
    /// the disk never got), which no record does. Anything else was altered.
    fn is_torn(&self) -> bool {
        let stops = !self.buf.ends_with(b"\n")
            && self.end == self.len
            && serde_json::from_slice::<IgnoredAny>(&self.buf).is_err_and(|e| e.is_eof());
        stops || self.buf.contains(&0)
    }

    /// The current record is no part of the chain.
    pub fn refuse(&mut self) {
        self.refused = true;
    }

    /// The next line that is a record by itself, wherever it belongs.
    pub fn next_after_break(&mut self) -> Result<Option<Line>> {
        loop {
            if !std::mem::take(&mut self.refused) && !self.read_line()? {
                return Ok(None);
            }
            if let Ok(line) = Line::parse(self.raw()) {
                return Ok(Some(line));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::Entry;

    fn log(records: usize) -> Vec<u8> {
        let (mut pos, mut out) = (Position::start(), Vec::new());
        for i in 0..records {
            let e = Entry::new(
                "test",
                None,
                serde_json::json!({"i": i, "text": "\u{0}\n\u{e9}"}),
            );
            pos.write(&e, &mut out).unwrap();
        }
        out
    }

    /// The records before the end, and the end (`Err`: refused).
    fn scan(b: &[u8], newest: bool) -> (usize, Result<End>) {
        let mut s = Scanner::new(b, b.len() as u64, "x".into(), newest, None);
        let mut n = 0;
        loop {
            match s.next() {
                Ok(Step::Record(_)) => n += 1,
                Ok(Step::End(end)) => return (n, Ok(end)),
                Err(e) => return (n, Err(e)),
            }
        }
    }

    /// Cut anywhere, a log ends torn, with every complete record kept; a
    /// finished file is not allowed to.
    #[test]
    fn every_cut_keeps_the_complete_records() {
        let b = log(3);
        let ends: Vec<usize> = (0..b.len()).filter(|i| b[*i] == b'\n').collect();
        assert_eq!(ends.len(), 3);
        for cut in 0..=b.len() {
            let whole = ends.iter().filter(|e| **e < cut).count();
            let start = if whole == 0 { 0 } else { ends[whole - 1] + 1 };
            let (n, end) = scan(&b[..cut], true);
            let end = end.unwrap();
            if ends.contains(&cut) {
                assert_eq!((n, end), (whole + 1, End::Unterminated));
            } else if start == cut {
                assert_eq!((n, end), (whole, End::Clean));
            } else {
                let torn = End::Torn {
                    offset: start as u64,
                    len: (cut - start) as u64,
                };
                assert_eq!((n, end), (whole, torn));
                assert!(scan(&b[..cut], false).1.is_err());
            }
        }
    }

    /// No single changed byte passes, whichever it is and wherever.
    #[test]
    fn every_changed_byte_is_noticed() {
        let b = log(3);
        let ends: Vec<usize> = (0..b.len()).filter(|i| b[*i] == b'\n').collect();
        for i in 0..b.len() {
            for to in [b'x', b'"', b'\n', b' ', 0] {
                let mut c = b.clone();
                c[i] = to;
                if c == b {
                    continue;
                }
                let (n, end) = scan(&c, true);
                let whole = b[..i].iter().filter(|b| **b == b'\n').count();
                match end {
                    Err(_) => assert!(n <= whole),
                    // What nobody can tell from a crash: zeros in the last
                    // record or right before it, or an end without its newline.
                    Ok(End::Torn { .. }) => {
                        assert!(to == 0 && i >= ends[1], "{i} {to}");
                        assert_eq!(n, whole);
                    }
                    Ok(End::Unterminated) => assert!(i == b.len() - 1 && to == b' '),
                    Ok(end) => panic!("byte {i} changed to {to}: {n} records, {end:?}"),
                }
            }
        }
    }

    /// One line is held in memory, not the file: a long log needs no more
    /// than a short one, and an endless line is given up.
    #[test]
    fn memory_is_bounded_by_one_line() {
        let b = log(2000);
        let mut s = Scanner::new(&b[..], b.len() as u64, "x".into(), true, None);
        while let Step::Record(_) = s.next().unwrap() {}
        assert!(s.buf.capacity() < 4096, "{}", s.buf.capacity());
        let len = 8 << 20;
        let mut s = Scanner::new(std::io::repeat(b'x'), len, "x".into(), true, None);
        assert!(s.next().is_err());
        assert!(s.buf.capacity() <= 2 * MAX_LINE);
        assert!(s.end <= MAX_LINE as u64);
    }
}
