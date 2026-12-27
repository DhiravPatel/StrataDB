//! Temporary files of queries that outgrow their memory limit (ADR-0066).
//!
//! All files live in `<data_dir>/spill/`, are named `spill-<16 hex>.tmp`, and
//! belong to one running query: a file is unlinked when its last handle is
//! dropped, and [`SpillArea::open`] removes what a killed process left. Only
//! names of that pattern are ever removed. Nothing is fsynced and nothing
//! survives a restart, so this is **not a storage format**: it may change in
//! any release.
//!
//! ```text
//! payload | crc32c u32 LE (of offset ‖ payload)
//! payload: the block, or AES-256-GCM(block) ‖ tag in an encrypted database
//! ```
//!
//! **Encryption.** With a keyring, each file is sealed under a key of its own
//! that exists only in this process's memory ([`FrameKey`]; nonce = the
//! block's offset, used once). Nobody, including this server after a restart,
//! can read a file left behind.
//!
//! **Limits.** Bytes on disk are bounded per query and for the whole server,
//! and spilling stops above the engine's disk reserve with a margin, so that a
//! query is not the reason why ingest pauses.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use stratadb_common::checksum::{crc32c, crc32c_append};
use stratadb_common::io::{read_exact_at, write_all_at, FileRef, IoEngine, WriteFile};
use stratadb_common::spill::{BlockAddr, SpillFile, SpillStore};
use stratadb_common::{failpoint, fsutil, Error, Result};
use stratadb_crypto::{FrameKey, SecretKey, SALT_LEN, TAG_LEN};

pub const SPILL_DIR: &str = "spill";
const PREFIX: &str = "spill-";
const SUFFIX: &str = ".tmp";
const CRC_LEN: usize = 4;
const AAD: &[u8] = b"stratadb/spill";
/// Free space is measured again after this long or this many written bytes.
const DISK_CHECK_EVERY: Duration = Duration::from_millis(200);
const DISK_CHECK_BYTES: u64 = 64 << 20;

/// Counters of the area (monotonic except `bytes_in_use` and `files_open`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpillStats {
    pub bytes_in_use: u64,
    pub files_open: u64,
    pub files_created: u64,
    pub bytes_written: u64,
    pub bytes_read: u64,
    /// Blocks refused by a limit or the disk reserve.
    pub rejections: u64,
    /// Files of an earlier process removed at start-up.
    pub leftovers_removed: u64,
}

#[derive(Debug, Default)]
struct Counters {
    bytes_in_use: AtomicU64,
    files_open: AtomicU64,
    files_created: AtomicU64,
    bytes_written: AtomicU64,
    bytes_read: AtomicU64,
    rejections: AtomicU64,
}

#[derive(Debug, Default)]
struct Disk {
    measured: Option<Instant>,
    free: u64,
    reserve: u64,
    /// Bytes written since `free` was measured.
    since: u64,
}

/// The spill directory of one data directory.
pub struct SpillArea {
    dir: PathBuf,
    io: Arc<dyn IoEngine>,
    encrypted: bool,
    reserve_bytes: u64,
    reserve_ratio: f64,
    disk: Mutex<Disk>,
    next: AtomicU64,
    counters: Counters,
    leftovers_removed: u64,
}

impl std::fmt::Debug for SpillArea {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpillArea")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

fn is_spill_name(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .and_then(|n| n.strip_suffix(SUFFIX))
        .is_some_and(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn checksum(offset: u64, payload: &[u8]) -> u32 {
    crc32c_append(crc32c(&offset.to_le_bytes()), payload)
}

fn add(c: &AtomicU64, n: u64) {
    c.fetch_add(n, Ordering::Relaxed);
}

impl SpillArea {
    /// The area below `data_dir`, whose lock the caller holds: files found
    /// there belong to a process that is gone and are removed. The directory
    /// itself is created by the first query that spills.
    pub(crate) fn open(
        data_dir: &Path,
        io: Arc<dyn IoEngine>,
        encrypted: bool,
        reserve_bytes: u64,
        reserve_ratio: f64,
    ) -> Result<Self> {
        let dir = data_dir.join(SPILL_DIR);
        let mut leftovers_removed = 0;
        if dir.is_dir() {
            for f in fsutil::list_files(&dir)? {
                let name = f.file_name().unwrap_or_default().to_string_lossy();
                if !is_spill_name(&name) {
                    continue;
                }
                // Only a waste of space: no reason not to start.
                match fsutil::remove_if_exists(&f) {
                    Ok(removed) => leftovers_removed += u64::from(removed),
                    Err(e) => tracing::warn!(error = %e, "temporary spill file left behind"),
                }
            }
        }
        Ok(Self {
            dir,
            io,
            encrypted,
            reserve_bytes,
            reserve_ratio,
            disk: Mutex::default(),
            // Later than the name of any file still there.
            next: AtomicU64::new(stratadb_common::time::now_unix_nanos() as u64),
            counters: Counters::default(),
            leftovers_removed,
        })
    }

    pub fn stats(&self) -> SpillStats {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let c = &self.counters;
        SpillStats {
            bytes_in_use: get(&c.bytes_in_use),
            files_open: get(&c.files_open),
            files_created: get(&c.files_created),
            bytes_written: get(&c.bytes_written),
            bytes_read: get(&c.bytes_read),
            rejections: get(&c.rejections),
            leftovers_removed: self.leftovers_removed,
        }
    }

    /// The files of one query: at most `max_query_bytes` on disk at a time,
    /// and `max_total_bytes` with those of all other queries.
    pub fn query(
        self: &Arc<Self>,
        max_query_bytes: u64,
        max_total_bytes: u64,
    ) -> Arc<dyn SpillStore> {
        Arc::new(QuerySpill {
            area: Arc::clone(self),
            quota: Arc::new(Quota {
                used: AtomicU64::new(0),
                max: max_query_bytes,
                max_total: max_total_bytes,
            }),
        })
    }

    /// Fail when `bytes` more would leave less free space than the disk
    /// reserve plus a quarter, which stays for ingest and flushes.
    fn check_disk(&self, bytes: u64) -> Result<()> {
        let mut d = self.disk.lock().unwrap_or_else(|e| e.into_inner());
        if d.since >= DISK_CHECK_BYTES || d.measured.is_none_or(|t| t.elapsed() >= DISK_CHECK_EVERY)
        {
            let measure =
                |r: std::io::Result<u64>| r.map_err(|e| Error::io("measuring free disk space", e));
            let total = measure(fs4::total_space(&self.dir))?;
            let reserve = self
                .reserve_bytes
                .max((total as f64 * self.reserve_ratio) as u64);
            *d = Disk {
                measured: Some(Instant::now()),
                free: measure(fs4::available_space(&self.dir))?,
                reserve: reserve.saturating_add(reserve / 4),
                since: 0,
            };
        }
        let left = d.free.saturating_sub(d.since);
        if left < d.reserve.saturating_add(bytes) {
            return Err(Error::resource_exhausted(format!(
                "SPILL_DISK_RESERVE: the query needs temporary disk space, but only {left} B are \
                 free and {} B are kept for the database",
                d.reserve
            )));
        }
        d.since += bytes;
        Ok(())
    }
}

#[derive(Debug)]
struct Quota {
    used: AtomicU64,
    max: u64,
    max_total: u64,
}

/// Add `bytes` to `used` unless that exceeds `max`.
fn take(used: &AtomicU64, bytes: u64, max: u64) -> bool {
    used.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |u| {
        u.checked_add(bytes).filter(|n| *n <= max)
    })
    .is_ok()
}

#[derive(Debug)]
struct QuerySpill {
    area: Arc<SpillArea>,
    quota: Arc<Quota>,
}

impl SpillStore for QuerySpill {
    fn create(&self) -> Result<Arc<dyn SpillFile>> {
        let area = &self.area;
        failpoint::hit("spill::create")?;
        fsutil::create_dir_durable(&area.dir)?;
        let n = area.next.fetch_add(1, Ordering::Relaxed);
        let path = area.dir.join(format!("{PREFIX}{n:016x}{SUFFIX}"));
        let key = if area.encrypted {
            let mut salt = [0u8; SALT_LEN];
            stratadb_crypto::random(&mut salt)?;
            Some(FrameKey::new(&SecretKey::generate()?, &salt)?)
        } else {
            None
        };
        let file = area.io.create_new(&path)?;
        add(&area.counters.files_open, 1);
        add(&area.counters.files_created, 1);
        Ok(Arc::new(TempFile {
            area: Arc::clone(area),
            quota: Arc::clone(&self.quota),
            file,
            path,
            key,
            len: AtomicU64::new(0),
            reader: Mutex::new(None),
        }))
    }
}

struct TempFile {
    area: Arc<SpillArea>,
    quota: Arc<Quota>,
    file: Arc<dyn WriteFile>,
    path: PathBuf,
    key: Option<FrameKey>,
    /// Bytes handed out to blocks (all counted in both quotas).
    len: AtomicU64,
    /// The file as opened for reading, as long as it was then.
    reader: Mutex<Option<FileRef>>,
}

impl std::fmt::Debug for TempFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TempFile").field(&self.path).finish()
    }
}

impl TempFile {
    /// Count `bytes` in both quotas, or neither.
    fn reserve(&self, bytes: u64) -> Result<()> {
        let (q, in_use) = (&self.quota, &self.area.counters.bytes_in_use);
        if !take(&q.used, bytes, q.max) {
            return Err(Error::limit_exceeded(format!(
                "SPILL_LIMIT_EXCEEDED: the query needs more than {} bytes of temporary disk space \
                 (limits.spill_max_bytes_per_query); narrow the time range, add filters or raise \
                 the limit",
                q.max
            )));
        }
        let room = if take(in_use, bytes, q.max_total) {
            self.area.check_disk(bytes).inspect_err(|_| {
                in_use.fetch_sub(bytes, Ordering::Relaxed);
            })
        } else {
            Err(Error::resource_exhausted(format!(
                "SPILL_LIMIT_EXCEEDED: running queries use the {} bytes of temporary disk space \
                 allowed together (limits.spill_max_bytes_total)",
                q.max_total
            )))
        };
        room.inspect_err(|_| {
            q.used.fetch_sub(bytes, Ordering::Relaxed);
        })
    }

    /// Bytes a block of `len` bytes takes in the file.
    fn stored_len(&self, len: usize) -> usize {
        len + CRC_LEN + if self.key.is_some() { TAG_LEN } else { 0 }
    }

    fn location(&self) -> String {
        format!("temporary spill file {}", self.path.display())
    }

    fn open_reader(&self, end: u64) -> Result<FileRef> {
        let mut r = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = r.as_ref().filter(|f| f.len() >= end) {
            return Ok(f.clone());
        }
        let f = self.area.io.open(&self.path)?;
        *r = Some(f.clone());
        Ok(f)
    }
}

impl SpillFile for TempFile {
    fn append(&self, block: &[u8]) -> Result<BlockAddr> {
        let len =
            u32::try_from(block.len()).map_err(|_| Error::internal("spill block over 4 GiB"))?;
        let stored = self.stored_len(block.len());
        self.reserve(stored as u64)
            .inspect_err(|_| add(&self.area.counters.rejections, 1))?;
        // From here the bytes stay counted until the file is dropped, also
        // when the write fails.
        let offset = self.len.fetch_add(stored as u64, Ordering::Relaxed);
        failpoint::hit("spill::write")?;
        let mut buf = Vec::with_capacity(stored);
        buf.extend_from_slice(block);
        if let Some(k) = &self.key {
            k.seal(offset, AAD, &mut buf)?;
        }
        buf.extend_from_slice(&checksum(offset, &buf).to_le_bytes());
        write_all_at(&*self.file, &buf, offset)?;
        add(&self.area.counters.bytes_written, stored as u64);
        Ok(BlockAddr { offset, len })
    }

    fn read(&self, at: BlockAddr) -> Result<Vec<u8>> {
        failpoint::hit("spill::read")?;
        let stored = self.stored_len(at.len as usize);
        let file = self.open_reader(at.offset + stored as u64)?;
        let mut buf = read_exact_at(&*self.area.io, &file, at.offset, stored)?;
        add(&self.area.counters.bytes_read, stored as u64);
        let crc = buf.split_off(stored - CRC_LEN);
        if crc != checksum(at.offset, &buf).to_le_bytes() {
            return Err(Error::corruption(
                self.location(),
                "block checksum mismatch; stored events are not affected, but check the disk",
            ));
        }
        if let Some(k) = &self.key {
            k.open(at.offset, AAD, &mut buf, &self.location())?;
            buf.truncate(at.len as usize);
        }
        Ok(buf)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(f) = self
            .reader
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            self.area.io.forget(&f);
        }
        if let Err(e) = fsutil::remove_if_exists(&self.path) {
            tracing::warn!(error = %e, "could not remove a temporary spill file");
        }
        let n = *self.len.get_mut();
        self.quota.used.fetch_sub(n, Ordering::Relaxed);
        let c = &self.area.counters;
        c.bytes_in_use.fetch_sub(n, Ordering::Relaxed);
        c.files_open.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures
    #![allow(clippy::disallowed_methods)] // looks at and damages files behind the engine's back

    use std::os::unix::fs::PermissionsExt;

    use stratadb_common::io::PreadEngine;
    use stratadb_common::ErrorKind;

    use super::*;

    fn area(dir: &Path, encrypted: bool) -> Arc<SpillArea> {
        let io = Arc::new(PreadEngine::new(64));
        Arc::new(SpillArea::open(dir, io, encrypted, 0, 0.0).unwrap())
    }

    fn files(dir: &Path) -> Vec<PathBuf> {
        fsutil::list_files(&dir.join(SPILL_DIR)).unwrap()
    }

    fn block(i: u32, len: usize) -> Vec<u8> {
        let mut b = format!("plain block {i} ").into_bytes();
        b.resize(len, i as u8);
        b
    }

    #[test]
    fn blocks_come_back_from_private_files_that_do_not_outlive_the_query() {
        for encrypted in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let a = area(d.path(), encrypted);
            assert!(!d.path().join(SPILL_DIR).exists(), "made when needed");
            let q = a.query(1 << 30, 1 << 30);
            let f = q.create().unwrap();
            let sizes = [20usize, 0, 70_000, 5000];
            let at: Vec<BlockAddr> = (0..40u32)
                .map(|i| f.append(&block(i, sizes[i as usize % 4])).unwrap())
                .collect();
            for (i, at) in at.iter().enumerate().rev() {
                assert_eq!(f.read(*at).unwrap(), block(i as u32, sizes[i % 4]));
            }
            // More after reading, from several threads.
            std::thread::scope(|s| {
                for t in 0..4u32 {
                    let f = &f;
                    s.spawn(move || {
                        for i in 0..50 {
                            let b = block(t * 100 + i, 333);
                            assert_eq!(f.read(f.append(&b).unwrap()).unwrap(), b);
                        }
                    });
                }
            });
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            let [path] = &files(d.path())[..] else {
                panic!("one file")
            };
            assert_eq!(mode(path), 0o600);
            assert_eq!(mode(&d.path().join(SPILL_DIR)), 0o700);
            let raw = std::fs::read(path).unwrap();
            let plain = raw.windows(11).any(|w| w == b"plain block");
            assert_eq!(plain, !encrypted);
            let s = a.stats();
            assert_eq!((s.files_created, s.files_open), (1, 1));
            assert_eq!(s.bytes_in_use, raw.len() as u64);
            assert_eq!(s.bytes_written, raw.len() as u64);
            assert!(s.bytes_read > 0);

            drop(q);
            assert_eq!(files(d.path()).len(), 1, "in use");
            drop(f);
            assert!(files(d.path()).is_empty());
            assert_eq!((a.stats().bytes_in_use, a.stats().files_open), (0, 0));
        }
    }

    #[test]
    fn a_changed_or_moved_block_is_corruption() {
        for encrypted in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let a = area(d.path(), encrypted);
            let f = a.query(1 << 30, 1 << 30).create().unwrap();
            let one = f.append(&block(1, 300)).unwrap();
            let two = f.append(&block(2, 300)).unwrap();
            let path = files(d.path()).remove(0);
            let good = std::fs::read(&path).unwrap();
            let check = |bytes: &[u8], what: &str| {
                std::fs::write(&path, bytes).unwrap();
                let e = f.read(one).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::Corruption, "{what}: {e}");
                assert!(e.to_string().contains("temporary spill file"), "{e}");
            };
            for at in [0, 150, 299, two.offset as usize - 1] {
                let mut b = good.clone();
                b[at] ^= 1;
                check(&b, "changed");
            }
            // The second block, whole and valid, in place of the first.
            let mut b = good.clone();
            b.copy_within(two.offset as usize.., 0);
            check(&b, "moved");
            std::fs::write(&path, &good).unwrap();
            assert_eq!(f.read(one).unwrap(), block(1, 300));
        }
    }

    #[test]
    fn limits_and_the_disk_reserve() {
        let d = tempfile::tempdir().unwrap();
        let a = area(d.path(), false);
        // 100 bytes and a checksum per block.
        let (p, q) = (a.query(520, 730), a.query(520, 730));
        let f = p.create().unwrap();
        for i in 0..5 {
            f.append(&block(i, 100)).unwrap();
        }
        let e = f.append(&block(6, 100)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::ResourceExhausted);
        assert!(!e.is_retryable());
        let text = "SPILL_LIMIT_EXCEEDED: the query needs more than 520 bytes";
        assert!(e.to_string().contains(text), "{e}");
        // What does not fit takes nothing: a second file of the query and a
        // second query see the same limits.
        assert!(p.create().unwrap().append(&[]).is_err());
        let g = q.create().unwrap();
        for i in 0..2 {
            g.append(&block(i, 100)).unwrap();
        }
        let e = g.append(&block(3, 100)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::ResourceExhausted);
        assert!(e.is_retryable());
        assert!(e.to_string().contains("spill_max_bytes_total"), "{e}");
        assert_eq!(a.stats().rejections, 3);
        assert_eq!(a.stats().bytes_in_use, 7 * 104);
        // Room again when a file goes.
        drop(f);
        for i in 0..3 {
            g.append(&block(i, 100)).unwrap();
        }
        drop(g);

        // The reserve of the storage engine is not touched.
        let free = fs4::available_space(d.path()).unwrap();
        let io = Arc::new(PreadEngine::new(64));
        for (bytes, ratio) in [(free, 0.0), (0, 0.9999)] {
            let a = Arc::new(SpillArea::open(d.path(), io.clone(), false, bytes, ratio).unwrap());
            let f = a.query(1 << 30, 1 << 30).create().unwrap();
            let e = f.append(&block(0, 100)).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::ResourceExhausted);
            assert!(e.to_string().contains("SPILL_DISK_RESERVE"), "{e}");
            assert_eq!(a.stats().bytes_in_use, 0);
        }
        assert!(files(d.path()).is_empty());
    }

    #[test]
    fn only_left_over_spill_files_are_removed() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(SPILL_DIR);
        std::fs::create_dir(&dir).unwrap();
        let theirs = [
            "notes.txt",
            "spill-1.tmp",
            "spill-0123456789abcdeg.tmp",
            "spill-0123456789abcdef.tmp.bak",
            "spill-0123456789abcdef",
        ];
        for n in theirs {
            std::fs::write(dir.join(n), "x").unwrap();
        }
        for n in ["spill-0123456789abcdef.tmp", "spill-0000000000000000.tmp"] {
            std::fs::write(dir.join(n), "x").unwrap();
        }
        std::fs::create_dir(dir.join("spill-00000000000000aa.tmp")).unwrap();
        std::os::unix::fs::symlink(d.path().join("x"), dir.join("spill-00000000000000bb.tmp"))
            .unwrap();
        std::fs::write(d.path().join("spill-0123456789abcdef.tmp"), "x").unwrap();
        let a = area(d.path(), false);
        assert_eq!(a.stats().leftovers_removed, 2);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut want: Vec<String> = theirs.iter().map(|n| (*n).to_owned()).collect();
        want.extend(["aa", "bb"].map(|n| format!("spill-00000000000000{n}.tmp")));
        want.sort();
        assert_eq!(left, want);
        assert!(d.path().join("spill-0123456789abcdef.tmp").exists());
    }
}
