//! Tamper-evident audit log (spec §18.7, ticket H-004, ADR-0022, ADR-0069).
//!
//! Files (0600) in `<data_dir>/audit`: `audit.log`, which is written to, and
//! the finished `audit-<first seq>.log` files a rotation leaves. One JSON
//! object per line: `{"hash": "<sha256 hex>", "record": {...}}` where
//! `record.prev` is the previous line's hash (`"genesis"` for the first) and
//! `hash = SHA-256(serialized record)`; the chain runs on from file to file
//! (docs/storage-format/audit-log-v2.md). Editing, reordering, or deleting a
//! line or a file breaks the chain, which [`verify`] detects. This is
//! tamper-*evident*, not tamper-proof: an attacker with write access could
//! rewrite the whole log; ship it to a separate system for stronger
//! guarantees.
//!
//! Records never contain secrets (tokens) or log payloads. Appends from
//! several processes (server + token CLI) are serialized with an exclusive
//! file lock, and the chain tail is re-read under the lock.
//!
//! The server writes through an [`Auditor`], which keeps the fsync off the
//! async threads and bounds what unauthenticated clients can make it write.

mod active;
mod chain;
mod files;
mod read;
mod scan;

use std::collections::{btree_map, BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use stratadb_common::{fsutil, time, Result};

pub use self::active::Rotation;
pub use self::read::{check, show, verify, Filter, Summary};
use crate::blocking::BlockingPool;

/// One record before it gets its place in the chain.
#[derive(Debug, Clone)]
pub struct Entry {
    at_ns: i64,
    event: String,
    /// `(token_id, tenant)` of the caller.
    actor: Option<(String, String)>,
    /// The client a failed login is counted for ([`Counter::clients`]).
    client: Option<String>,
    details: Value,
}

impl Entry {
    /// An event that happened now. `details` must not contain secrets.
    pub fn new(event: &str, actor: Option<(&str, &str)>, details: Value) -> Self {
        Self {
            at_ns: time::now_unix_nanos(),
            event: event.to_owned(),
            actor: actor.map(|(id, tenant)| (id.to_owned(), tenant.to_owned())),
            client: None,
            details,
        }
    }

    /// Name the client that a summary counts this event for.
    pub fn counted_for(mut self, client: Option<String>) -> Self {
        self.client = client;
        self
    }
}

/// Rotated files are checked against the limits after each rotation, and with
/// the first record after this long.
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);

#[derive(Debug)]
pub struct AuditLog {
    path: PathBuf,
    /// `None`: only append.
    rotation: Option<Rotation>,
    state: Mutex<LogState>,
}

#[derive(Debug, Default)]
struct LogState {
    /// Hash of the last record written here.
    last_hash: Option<String>,
    /// When the rotated files were last checked.
    pruned: Option<Instant>,
}

impl AuditLog {
    /// The file written to.
    pub fn path_for(data_dir: &Path) -> PathBuf {
        data_dir.join("audit").join("audit.log")
    }

    /// A log that is only appended to, whatever its size.
    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = Self::path_for(data_dir);
        // Until there is a log, the directories may be what a process left that
        // was killed between creating and fsyncing them.
        if let (false, Some(p)) = (path.exists(), path.parent()) {
            fsutil::adopt_dir_durable(p)?;
        }
        Ok(Self {
            path,
            rotation: None,
            state: Mutex::default(),
        })
    }

    /// Also rotate the log and remove old files, before a record is written.
    pub fn with_rotation(mut self, r: Rotation) -> Self {
        self.rotation = Some(r);
        self
    }

    /// Append a record and fsync it. `details` must not contain secrets.
    pub fn record(&self, event: &str, actor: Option<(&str, &str)>, details: Value) -> Result<()> {
        self.append(&[Entry::new(event, actor, details)])
    }

    /// Append records in order with one fsync.
    fn append(&self, entries: &[Entry]) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut log = active::Active::open(&self.path, state.last_hash.as_deref())?;
        if let Some(r) = &self.rotation {
            log = self.maintain(log, r, &mut state)?;
        }
        log.write(entries)?;
        state.last_hash = Some(log.last_hash().to_owned());
        Ok(())
    }

    /// Rotate and remove old files if due. A failure is reported and tried
    /// again with the next record; it does not keep this one from being
    /// written.
    fn maintain(
        &self,
        mut log: active::Active,
        r: &Rotation,
        state: &mut LogState,
    ) -> Result<active::Active> {
        let now = time::now_unix_nanos();
        let rotate = log.is_due(r, now)?;
        if rotate {
            if let Err(e) = log.rotate() {
                tracing::error!(component = "audit", error = %e, "the audit log could not be rotated");
            }
            // Whatever `audit.log` is now, maybe written to by others.
            log = active::Active::open(&self.path, None)?;
        }
        if rotate || state.pruned.is_none_or(|t| t.elapsed() >= PRUNE_INTERVAL) {
            state.pruned = Some(Instant::now());
            if let Err(e) = log.prune(r, now) {
                tracing::error!(component = "audit", error = %e, "old audit files could not be removed");
                drop(log);
                log = active::Active::open(&self.path, None)?;
            }
        }
        Ok(log)
    }
}

/// Security events held while earlier ones are being written. At the limit,
/// further ones are only counted.
const MAX_PENDING: usize = 1024;
/// Distinct (event, token, permission) counters; beyond that, events are
/// counted per event name only.
const MAX_COUNTERS: usize = 1024;
/// Clients counted one by one within one counter; further ones only add to
/// its total.
const MAX_CLIENTS: usize = 1024;
/// Clients named in one summary record, those with the most events first.
const CLIENTS_LISTED: usize = 32;
/// Events over the limit are counted this long before the count is written.
const SUMMARY_WINDOW: Duration = Duration::from_secs(1);
/// Pause after a failed write.
const RETRY: Duration = Duration::from_secs(1);

/// Event name, caller, and the permission a known caller lacked. Failed
/// logins have no caller, so they share one counter, which tells their
/// clients apart: one record per second, however many clients there are.
type CounterKey = (String, Option<(String, String)>, Option<String>);

/// Events that did not get a record of their own.
#[derive(Debug, Clone)]
struct Counter {
    count: u64,
    from_ns: i64,
    to_ns: i64,
    /// Part of `count` by client, at most [`MAX_CLIENTS`].
    clients: BTreeMap<String, u64>,
}

impl Counter {
    fn summary(&self, (event, actor, permission): &CounterKey) -> Entry {
        let mut details = json!({
            "count": self.count,
            "from": time::format_rfc3339(self.from_ns),
            "to": time::format_rfc3339(self.to_ns),
        });
        if let Some(p) = permission {
            details["permission"] = json!(p);
        }
        if !self.clients.is_empty() {
            let mut clients: Vec<_> = self.clients.iter().collect();
            clients.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            clients.truncate(CLIENTS_LISTED);
            let listed: u64 = clients.iter().map(|c| c.1).sum();
            details["clients"] = clients
                .iter()
                .map(|(client, n)| json!({"client": client, "count": n}))
                .collect();
            details["other_clients_count"] = json!(self.count - listed);
        }
        Entry {
            at_ns: time::now_unix_nanos(),
            event: format!("{event}_suppressed"),
            actor: actor.clone(),
            client: None,
            details,
        }
    }
}

#[derive(Debug, Default)]
struct Pending {
    queue: VecDeque<Entry>,
    counters: BTreeMap<CounterKey, Counter>,
    /// When the counters are to be written (set while there are any).
    due: Option<Instant>,
    /// A task is writing this ([`Auditor::drive`]).
    driven: bool,
}

impl Pending {
    fn suppress(&mut self, e: Entry) {
        let permission = match &e.actor {
            Some(_) => e.details["permission"].as_str().map(str::to_owned),
            None => None,
        };
        let c = Counter {
            count: 1,
            from_ns: e.at_ns,
            to_ns: e.at_ns,
            clients: e.client.into_iter().map(|c| (c, 1)).collect(),
        };
        self.count((e.event, e.actor, permission), c);
    }

    fn count(&mut self, mut key: CounterKey, c: Counter) {
        if self.counters.len() >= MAX_COUNTERS && !self.counters.contains_key(&key) {
            key = (key.0, None, None);
        }
        match self.counters.entry(key) {
            btree_map::Entry::Vacant(e) => {
                e.insert(c);
            }
            btree_map::Entry::Occupied(mut e) => {
                let s = e.get_mut();
                s.count += c.count;
                s.from_ns = s.from_ns.min(c.from_ns);
                s.to_ns = s.to_ns.max(c.to_ns);
                for (client, n) in c.clients {
                    if s.clients.len() < MAX_CLIENTS || s.clients.contains_key(&client) {
                        *s.clients.entry(client).or_insert(0) += n;
                    }
                }
            }
        }
        self.set_due();
    }

    fn set_due(&mut self) {
        self.due
            .get_or_insert_with(|| Instant::now() + SUMMARY_WINDOW);
    }
}

/// The server's writer of the audit log (ADR-0022).
///
/// Security events seen while authenticating ([`Auditor::event`]) are queued
/// in memory and written by one job at a time on the blocking pool, so a
/// request never waits for the disk and a flood of them holds one pool
/// thread at most. Events over the caller's limit, or arriving while the
/// queue is full, are counted; the counts are written as one summary record
/// per second and kind. A failed write is retried, so nothing is lost
/// unless the process dies first.
#[derive(Debug)]
pub struct Auditor {
    log: AuditLog,
    /// Held while appending, so records keep their order. Only taken on
    /// threads that may block.
    writer: Mutex<()>,
    pending: Mutex<Pending>,
}

impl Auditor {
    pub fn new(log: AuditLog) -> Self {
        Self {
            log,
            writer: Mutex::default(),
            pending: Mutex::default(),
        }
    }

    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Accept a security event without waiting for it to be written; with
    /// `over_limit` it is only counted. Call it on the async runtime.
    pub fn event(self: &Arc<Self>, blk: &Arc<BlockingPool>, e: Entry, over_limit: bool) {
        let driven = {
            let mut p = self.pending();
            if over_limit || p.queue.len() >= MAX_PENDING {
                p.suppress(e);
            } else {
                p.queue.push_back(e);
            }
            std::mem::replace(&mut p.driven, true)
        };
        if !driven {
            tokio::spawn(Arc::clone(self).drive(Arc::clone(blk)));
        }
    }

    /// Write on the blocking pool until nothing is waiting.
    async fn drive(self: Arc<Self>, blk: Arc<BlockingPool>) {
        loop {
            let a = Arc::clone(&self);
            let wait = match blk.run(move || a.write(false, None)).await {
                Ok(()) => {
                    let mut p = self.pending();
                    match p.due {
                        _ if !p.queue.is_empty() => Duration::ZERO,
                        Some(due) => due.saturating_duration_since(Instant::now()),
                        None => {
                            p.driven = false;
                            return;
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(component = "audit", error = %e, "audit records could not be written; retrying");
                    RETRY
                }
            };
            tokio::time::sleep(wait).await;
        }
    }

    /// Make a record durable, after every event accepted before it. Blocks
    /// on the disk.
    pub fn record(&self, e: Entry) -> Result<()> {
        self.write(false, Some(e))
    }

    /// Make everything accepted so far durable, including counts whose
    /// window is still open (shutdown). Blocks on the disk.
    pub fn flush(&self) -> Result<()> {
        self.write(true, None)
    }

    /// Append the queue, the counters if due (or `all`) and `last` with one
    /// fsync. On failure all but `last` stay for the next attempt.
    fn write(&self, all: bool, last: Option<Entry>) -> Result<()> {
        let _order = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let (mut entries, counters) = {
            let mut p = self.pending();
            let counters = if all || p.due.is_some_and(|d| d <= Instant::now()) {
                p.due = None;
                std::mem::take(&mut p.counters)
            } else {
                BTreeMap::new()
            };
            (p.queue.iter().cloned().collect::<Vec<_>>(), counters)
        };
        let queued = entries.len();
        entries.extend(counters.iter().map(|(k, c)| c.summary(k)));
        entries.extend(last);
        if entries.is_empty() {
            return Ok(());
        }
        let r = self.log.append(&entries);
        let mut p = self.pending();
        if r.is_ok() {
            p.queue.drain(..queued);
        } else if !counters.is_empty() {
            // Put back as they were, then add what was counted meanwhile.
            let newer = std::mem::replace(&mut p.counters, counters);
            p.set_due();
            for (k, c) in newer {
                p.count(k, c);
            }
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_detects_edits_deletions_and_reordering() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::open(dir.path()).unwrap();
        for i in 0..4 {
            log.record("test", Some(("tok1", "acme")), json!({"i": i}))
                .unwrap();
        }
        assert_eq!(verify(dir.path()).unwrap(), 4);
        let path = AuditLog::path_for(dir.path());
        let orig = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = orig.lines().collect();
        let cases = [
            orig.replace("\"i\":2", "\"i\":9"),
            format!("{}\n{}\n{}\n", lines[0], lines[1], lines[3]),
            format!("{}\n{}\n{}\n{}\n", lines[0], lines[2], lines[1], lines[3]),
        ];
        for bad in cases {
            std::fs::write(&path, bad).unwrap();
            assert!(verify(dir.path()).is_err());
        }
        // Truncating the tail is detectable only by an external record of the
        // latest seq/hash; the remaining prefix still verifies.
        std::fs::write(&path, format!("{}\n", lines[0])).unwrap();
        assert_eq!(verify(dir.path()).unwrap(), 1);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// Failed appends leave nothing behind, so retries do not grow the file
    /// and later records still find the end of the chain.
    #[test]
    fn a_failed_append_is_undone() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::open(dir.path()).unwrap();
        log.record("first", None, json!({})).unwrap();
        let path = AuditLog::path_for(dir.path());
        let before = std::fs::read(&path).unwrap();
        for _ in 0..3 {
            let f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            let failed = active::append_or_undo(&f, &path, b"{\"hash\": \"half a li", |f| {
                assert!(f.metadata().unwrap().len() > before.len() as u64);
                Err(stratadb_common::Error::internal("injected failure"))
            });
            assert!(failed.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        log.record("second", None, json!({})).unwrap();
        assert_eq!(verify(dir.path()).unwrap(), 2);
    }

    /// With the log unwritable, memory stays bounded; once it is writable
    /// again every event is accounted for, in a record or in a count.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unwritable_log_loses_nothing_and_holds_bounded_memory() {
        const EVENTS: u64 = 3000;
        let dir = tempfile::tempdir().unwrap();
        let path = AuditLog::path_for(dir.path());
        let a = Arc::new(Auditor::new(AuditLog::open(dir.path()).unwrap()));
        let blk = Arc::new(BlockingPool::start(2, 8));
        std::fs::create_dir(&path).unwrap();
        for i in 0..EVENTS {
            let id = format!("tok{i}");
            let e = Entry::new(
                "permission_denied",
                Some((&id, "acme")),
                json!({"permission": "query"}),
            );
            a.event(&blk, e, false);
        }
        assert!(a.flush().is_err());
        assert!(a.record(Entry::new("admin", None, json!({}))).is_err());
        {
            let _no_retry_running = a.writer.lock().unwrap();
            let p = a.pending();
            assert_eq!(p.queue.len(), MAX_PENDING);
            // One more for events beyond the counters.
            assert_eq!(p.counters.len(), MAX_COUNTERS + 1);
        }
        std::fs::remove_dir(&path).unwrap();
        a.flush().unwrap();
        let n = verify(dir.path()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let records: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["record"].clone())
            .collect();
        assert_eq!(records.len() as u64, n);
        let total: u64 = records
            .iter()
            .map(|r| r["details"]["count"].as_u64().unwrap_or(1))
            .sum();
        assert_eq!(total, EVENTS, "the refused admin record is not written");
        assert_eq!(records[0]["token_id"], "tok0");
        let counted = records
            .iter()
            .find(|r| r["event"] == "permission_denied_suppressed" && !r["token_id"].is_null())
            .unwrap();
        assert_eq!(counted["details"]["permission"], "query");
        assert_eq!(counted["tenant"], "acme");
    }
}
