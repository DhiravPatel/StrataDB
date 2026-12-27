//! Replaying records on several threads (ADR-0072): decoding takes most of the
//! time and needs no order, applying does.

use std::path::Path;

use stratadb_common::{ordered, threads, Result};

use crate::format::{frame_aad, Frame};
use crate::RecordType;

/// Payload bytes that are decoded ahead of applying, except that one record
/// may be larger. What is decoded goes into the memtable anyway.
const WINDOW_BYTES: usize = 4 * 1024 * 1024;
/// Payload that is worth a thread of its own.
const BYTES_PER_THREAD: usize = 64 * 1024;
const MAX_THREADS: usize = 8;

/// A record as it is in the file.
struct Record<'a> {
    frame: Frame<'a>,
    rtype: RecordType,
}

/// Checked records of one segment on their way through `decode` and `apply`.
pub(crate) struct Replay<'a, 'f, D, A> {
    key: Option<&'a stratadb_crypto::FrameKey>,
    path: &'a Path,
    decode: &'f D,
    apply: &'f mut A,
    waiting: Vec<Record<'a>>,
    waiting_bytes: usize,
}

impl<'a, 'f, T, D, A> Replay<'a, 'f, D, A>
where
    T: Send + Sync,
    D: Fn(u64, RecordType, &[u8]) -> Result<T> + Sync,
    A: FnMut(u64, T) -> Result<()>,
{
    pub(crate) fn new(
        path: &'a Path,
        key: Option<&'a stratadb_crypto::FrameKey>,
        decode: &'f D,
        apply: &'f mut A,
    ) -> Self {
        Self {
            key,
            path,
            decode,
            apply,
            waiting: Vec::new(),
            waiting_bytes: 0,
        }
    }

    /// The next record in sequence.
    pub(crate) fn push(&mut self, frame: Frame<'a>, rtype: RecordType) -> Result<()> {
        self.waiting_bytes += frame.payload.len();
        self.waiting.push(Record { frame, rtype });
        if self.waiting_bytes >= WINDOW_BYTES {
            self.finish()?;
        }
        Ok(())
    }

    /// Apply everything pushed so far. If several records are bad, the error
    /// is that of the first.
    pub(crate) fn finish(&mut self) -> Result<()> {
        let records = std::mem::take(&mut self.waiting);
        let bytes = std::mem::take(&mut self.waiting_bytes);
        let n = (bytes / BYTES_PER_THREAD).min(threads::effective_cpus().min(MAX_THREADS));
        let (key, path, decode) = (self.key, self.path, self.decode);
        let decoded = ordered::try_map(&records, n, |r| {
            let Some(key) = key else {
                return decode(r.frame.seq, r.rtype, r.frame.payload);
            };
            let mut buf = r.frame.payload.to_vec();
            let plain = decrypt(key, path, &r.frame, &mut buf)?;
            decode(r.frame.seq, r.rtype, plain)
        })?;
        for (r, t) in records.iter().zip(decoded) {
            (self.apply)(r.frame.seq, t)?;
        }
        Ok(())
    }
}

/// The plaintext of `frame`, in `buf`, which holds its payload.
fn decrypt<'b>(
    key: &stratadb_crypto::FrameKey,
    path: &Path,
    frame: &Frame<'_>,
    buf: &'b mut [u8],
) -> Result<&'b [u8]> {
    let synced = frame.synced_through.unwrap_or(0);
    let aad = frame_aad(frame.record_type, frame.seq, synced);
    key.open(frame.seq, &aad, buf, &path.display().to_string())
}
