//! Crash tests with concurrent writers and several tenants (spec §26.5).
//!
//! `crash.rs` and `power_loss_sim.rs` crash one writer of one tenant with no
//! background thread. Here every crash hits the production setup: six writers
//! of three tenants share group commits while the background thread flushes and
//! compacts. Three kinds of crash:
//!
//! * a child process killed at a failpoint, or by `SIGKILL` after a number of
//!   acknowledgements, four times in a row on one data directory;
//! * the same while a backup is being taken;
//! * a simulated power loss at every fsync (`stratadb_common::simfs`).
//!
//! What must hold afterwards ([`audit`], [`compare`], [`retry`]):
//!
//! 1. every acknowledged batch is present, whole, exactly once, and under the
//!    sequence number of its receipt;
//! 2. no batch is partly visible, and every row is exactly the one written, in
//!    the tenant it was written for;
//! 3. per writer, at most the one batch in flight appears unacknowledged;
//! 4. the batches use the sequence numbers `1..=n`, each once, in the order
//!    each writer committed;
//! 5. recovery is idempotent and sets no file aside;
//! 6. a retry of any stored batch returns the original receipt and stores
//!    nothing, although all tenants use the same idempotency keys.
//!
//! Which failpoint hit or acknowledgement kills the child follows from a seed,
//! printed when a test fails; the interleaving of the threads does not.
//! `STRATADB_CRASH_SEED=<n>` selects another seed.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use stratadb_common::io::{IoEngine, IoStats, ReadReq, Submission, WriteFile};
use stratadb_common::simfs::{self, CrashImage, Variant};
use stratadb_common::{failpoint, io, ErrorKind, TenantId};
use stratadb_schema::{Event, Value};
use stratadb_storage::{
    read_backup_manifest, restore_backup, verify_backup, CommitLevel, Durability, Engine,
    EngineOptions, IdempotencyKey,
};

const DIR_ENV: &str = "STRATADB_CONCURRENT_CRASH_DIR";
/// First batch of each writer in this child, comma-separated.
const START_ENV: &str = "STRATADB_CONCURRENT_CRASH_START";
const BACKUP_ENV: &str = "STRATADB_CONCURRENT_CRASH_BACKUP";
/// `<failpoint>=<action>`, armed when the backup starts.
const BACKUP_FAILPOINT_ENV: &str = "STRATADB_CONCURRENT_CRASH_BACKUP_FAILPOINT";
const SEED_ENV: &str = "STRATADB_CRASH_SEED";

/// One test at a time: the power-loss recorder is process-global, and a child
/// being spawned briefly holds the parent's open lock files (see `crash.rs`).
static SERIAL: Mutex<()> = Mutex::new(());

const TENANTS: usize = 3;
const WRITERS: usize = 6;

// ---------------------------------------------------------------------------
// The workload: what writer `w` sends as its batch `b`

/// (writer, batch) → sequence number.
type Seqs = BTreeMap<(usize, u64), u64>;

/// Writers `w` and `w + TENANTS` share a tenant.
fn tenant(w: usize) -> TenantId {
    TenantId::new(["alpha", "beta", "gamma"][w % TENANTS]).unwrap()
}

/// Rows in the batch: 1 to 4.
fn size(w: usize, b: u64) -> usize {
    1 + (w + b as usize) % 4
}

fn batch(w: usize, b: u64) -> Vec<Event> {
    (0..size(w, b))
        .map(|k| {
            let t = 1_795_170_600_000_000_000 + b as i64 * 1_000 + (w * 10 + k) as i64;
            let mut e = Event::new(tenant(w), t, t);
            e.event_id = Some(format!("{w}.{b}.{k}"));
            e.body = Some(Value::from(format!(
                "writer {w} batch {b} event {k} {}",
                "x".repeat(40)
            )));
            e
        })
        .collect()
}

/// The tenants use the same key names for different content.
fn key(w: usize, b: u64) -> IdempotencyKey {
    let mut digest = [w as u8; 32];
    digest[..8].copy_from_slice(&b.to_le_bytes());
    IdempotencyKey::new(format!("client{}-{b}", w / TENANTS), digest).unwrap()
}

/// Batches of writer `w` in `s`.
fn count(s: &Seqs, w: usize) -> u64 {
    s.range((w, 0)..=(w, u64::MAX)).count() as u64
}

fn opts(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.wal.durability = Durability::GroupCommit {
        max_delay: Duration::from_millis(2),
    };
    o.wal.segment_max_bytes = 8192; // a rotation every 25 batches or so
    o.memtable_max_rows = 64; // a background flush as often
    o.compaction.min_inputs = 2;
    o.old_segments_lifetime = Duration::ZERO; // delete replaced files at once
    o.background = false; // on in the child only
    o.flush_on_close = false;
    // A busy machine or a small volume must not refuse writes.
    o.write_stall_timeout = Duration::from_secs(100);
    o.disk_reserve_bytes = 0;
    o.disk_reserve_ratio = 0.0;
    o
}

// ---------------------------------------------------------------------------
// What must hold

/// The batches in a database, after checking that each is whole, unaltered,
/// there once and in its tenant, and that their sequence numbers are sane.
fn audit(e: &Engine) -> Result<Seqs, String> {
    let mut rows: BTreeMap<(usize, u64), Vec<(u64, usize)>> = BTreeMap::new();
    for t in 0..TENANTS {
        let all = e.snapshot(&tenant(t)).scan_all();
        for (seq, idx, ev) in all.map_err(|err| format!("scan failed: {err}"))? {
            let id: Vec<u64> = (ev.event_id.iter())
                .flat_map(|id| id.split('.'))
                .filter_map(|n| n.parse().ok())
                .collect();
            let [w, b, k] = id[..] else {
                return Err(format!("tenant {t} has an unknown row: {ev:?}"));
            };
            let (w, k) = (w as usize, k as usize);
            if w % TENANTS != t || batch(w, b).get(k) != Some(&ev) || k != idx as usize {
                return Err(format!(
                    "tenant {t} has a row nobody wrote there (seq {seq}, idx {idx}): {ev:?}"
                ));
            }
            rows.entry((w, b)).or_default().push((seq, k));
        }
    }
    let mut seqs = Seqs::new();
    for ((w, b), mut got) in rows {
        got.sort_unstable();
        let seq = got[0].0;
        if got != (0..size(w, b)).map(|k| (seq, k)).collect::<Vec<_>>() {
            return Err(format!(
                "batch {b} of writer {w} ({} rows) is not whole exactly once: (seq, row) {got:?}",
                size(w, b)
            ));
        }
        seqs.insert((w, b), seq);
    }
    let used: BTreeSet<u64> = seqs.values().copied().collect();
    if used.iter().copied().ne(1..=seqs.len() as u64) {
        return Err(format!(
            "{} batches do not use the sequence numbers 1..={0} once each: {used:?}",
            seqs.len()
        ));
    }
    for w in 0..WRITERS {
        let own: Vec<(u64, u64)> = (seqs.range((w, 0)..=(w, u64::MAX)))
            .map(|(&(_, b), &seq)| (b, seq))
            .collect();
        if own.iter().map(|x| x.0).ne(0..own.len() as u64) || !own.is_sorted_by_key(|x| x.1) {
            return Err(format!(
                "writer {w} wrote its batches in order, but (batch, seq) is {own:?}"
            ));
        }
    }
    Ok(seqs)
}

/// `found` holds every batch of `durable` under its sequence number, and per
/// writer at most one batch more than were `acked`.
fn compare(found: &Seqs, durable: &Seqs, acked: &[u64]) -> Result<(), String> {
    for (id, seq) in durable {
        if found.get(id) != Some(seq) {
            return Err(format!(
                "batch {} of writer {} was durable as seq {seq} but is now {:?}",
                id.1,
                id.0,
                found.get(id)
            ));
        }
    }
    for (w, acked) in acked.iter().enumerate() {
        if count(found, w) > acked + 1 {
            return Err(format!(
                "writer {w} has {} batches after {acked} acknowledgements",
                count(found, w)
            ));
        }
    }
    Ok(())
}

/// Every client sends its stored batches again, all at once: each must get
/// the original receipt.
fn retry(e: &Engine, stored: &Seqs) -> Result<(), String> {
    in_parallel(|w| {
        for (&(_, b), &seq) in stored.range((w, 0)..=(w, u64::MAX)) {
            let r = e
                .write_batch_idempotent(&tenant(w), batch(w, b), Some(key(w, b)))
                .map_err(|err| format!("retry of batch {b} of writer {w} failed: {err}"))?;
            if (r.duplicate, r.commit_seq, r.accepted, r.level)
                != (true, seq, size(w, b), CommitLevel::WalSynced)
            {
                return Err(format!(
                    "batch {b} of writer {w} is stored as seq {seq}, but its retry got {r:?}"
                ));
            }
        }
        Ok(())
    })
}

/// Every client sends the batch after its last stored one (the one whose
/// answer it never got): a new write. Returns `stored` with them added.
fn resume(e: &Engine, stored: &Seqs) -> Result<Seqs, String> {
    let new = Mutex::new(stored.clone());
    in_parallel(|w| {
        let b = count(stored, w);
        let r = e
            .write_batch_idempotent(&tenant(w), batch(w, b), Some(key(w, b)))
            .map_err(|err| format!("batch {b} of writer {w} failed after recovery: {err}"))?;
        if r.duplicate {
            return Err(format!("batch {b} of writer {w} is not stored, yet: {r:?}"));
        }
        new.lock().unwrap().insert((w, b), r.commit_seq);
        Ok(())
    })?;
    Ok(new.into_inner().unwrap())
}

/// `f(writer)` on one thread each; the first error.
fn in_parallel(f: impl Fn(usize) -> Result<(), String> + Sync) -> Result<(), String> {
    let f = &f;
    std::thread::scope(|s| {
        let all: Vec<_> = (0..WRITERS).map(|w| s.spawn(move || f(w))).collect();
        all.into_iter().try_for_each(|t| t.join().unwrap())
    })
}

/// Recover `dir` after a crash. `durable` must have survived; everything else
/// a client may do next must work. Returns the batches now stored.
fn recover(dir: &Path, o: &EngineOptions, durable: &Seqs, acked: &[u64]) -> Result<Seqs, String> {
    let open = || Engine::open(o.clone()).map_err(|err| format!("recovery failed: {err}"));
    let e = open()?;
    let aside = e.open_report().segments_quarantined;
    if aside > 0 {
        return Err(format!("recovery quarantined {aside} segments"));
    }
    let found = audit(&e)?;
    compare(&found, durable, acked)?;
    drop(e);
    // Recovering again changes nothing.
    let e = open()?;
    if audit(&e)? != found {
        return Err("a second recovery found other batches".into());
    }
    retry(&e, &found)?;
    let stored = resume(&e, &found)?;
    retry(&e, &stored)?;
    e.flush().map_err(|err| format!("flush failed: {err}"))?;
    e.verify().map_err(|err| format!("verify failed: {err}"))?;
    drop(e);
    // The keys now come from segments instead of the WAL.
    let e = open()?;
    if audit(&e)? != stored {
        return Err(format!("retries changed the data in {}", dir.display()));
    }
    retry(&e, &stored)?;
    Ok(stored)
}

// ---------------------------------------------------------------------------
// Child processes

/// One line to the parent, in one `write` so that a crash cannot tear it.
fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    out.write_all(format!("{line}\n").as_bytes()).unwrap();
    out.flush().unwrap();
}

/// Write one batch and tell the parent once it is acknowledged.
fn write_and_say(e: &Engine, w: usize, b: u64) {
    let r = e
        .write_batch_idempotent(&tenant(w), batch(w, b), Some(key(w, b)))
        .expect("child write");
    assert!(!r.duplicate && r.accepted == size(w, b), "{r:?}");
    say(&format!("ACK {w} {b} {}", r.commit_seq));
}

/// A child ends at once if any of its threads panics, or if it hangs.
fn fail_fast() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        report(p);
        std::process::exit(4);
    }));
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(120));
        eprintln!("child still running after 120 s");
        std::process::exit(3);
    });
}

/// Child workload: concurrent writers, background flush and compaction, until
/// killed. A no-op unless launched by [`crash`].
#[test]
fn concurrent_child() {
    let Ok(dir) = std::env::var(DIR_ENV) else {
        return;
    };
    fail_fast();
    let start: Vec<u64> = (std::env::var(START_ENV).unwrap().split(','))
        .map(|n| n.parse().unwrap())
        .collect();
    let mut o = opts(Path::new(&dir));
    o.background = true;
    let e = Engine::open(o).expect("child open");
    std::thread::scope(|s| {
        for (w, &from) in start.iter().enumerate() {
            let e = &e;
            s.spawn(move || {
                for b in from.. {
                    // A full memtable only asks for a flush: where fsyncs are
                    // fast, writers outrun the background thread further and
                    // further, and it takes minutes to reach a crash point.
                    while e.stats().active_rows > 1_000 {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    write_and_say(e, w, b);
                }
            });
        }
    });
}

/// Child workload: a backup while every writer keeps writing. Only the backup
/// flushes, so a failpoint's hits can be counted from its start.
#[test]
fn backup_child() {
    let (Ok(dir), Ok(dest)) = (std::env::var(DIR_ENV), std::env::var(BACKUP_ENV)) else {
        return;
    };
    fail_fast();
    let e = Engine::open(opts(Path::new(&dir))).expect("child open");
    // Four segments per tenant: three here, one flushed by the backup.
    for b in 0..4 {
        for w in 0..WRITERS {
            write_and_say(&e, w, b);
        }
        if b < 3 {
            e.flush().expect("child flush");
        }
    }
    std::thread::scope(|s| {
        for w in 0..WRITERS {
            let e = &e;
            s.spawn(move || {
                for b in 4.. {
                    write_and_say(e, w, b);
                }
            });
        }
        if let Ok(spec) = std::env::var(BACKUP_FAILPOINT_ENV) {
            let (name, action) = spec.split_once('=').unwrap();
            assert!(failpoint::set(name, action));
        }
        say("BACKUP STARTED");
        e.backup(Path::new(&dest)).expect("child backup");
        say("BACKUP PUBLISHED");
    });
}

struct Died {
    /// Complete lines of its output.
    lines: Vec<String>,
    status: ExitStatus,
    stderr: String,
}

/// The batches acknowledged in a child's output.
fn acks(lines: &[String]) -> Seqs {
    lines
        .iter()
        // libtest may print "test ... " on the same line as the first ACK.
        .filter_map(|l| l.find("ACK ").map(|p| &l[p + 4..]))
        .map(|l| {
            let n: Vec<u64> = l.split(' ').map(|n| n.parse().unwrap()).collect();
            ((n[0] as usize, n[1]), n[2])
        })
        .collect()
}

/// Run a child test until it dies, or `SIGKILL` it when `kill` says so for a
/// line of its output.
fn run_child(test: &str, env: &[(&str, String)], mut kill: impl FnMut(&str) -> bool) -> Died {
    let mut log = tempfile::tempfile().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env_remove("STRATADB_FAILPOINTS")
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdout(Stdio::piped())
        .stderr(log.try_clone().unwrap())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut lines = Vec::new();
    let mut killed = false;
    loop {
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        // End of output, or a line cut off by the crash.
        let Some(line) = line.strip_suffix('\n') else {
            break;
        };
        if !killed && kill(line) {
            child.kill().unwrap();
            killed = true;
        }
        lines.push(line.to_owned());
    }
    let status = child.wait().unwrap();
    let mut stderr = String::new();
    log.rewind().unwrap();
    log.read_to_string(&mut stderr).unwrap();
    Died {
        lines,
        status,
        stderr,
    }
}

// ---------------------------------------------------------------------------
// Seeds

/// SplitMix64.
struct Rng(u64);

impl Rng {
    /// The seed of this run: `default`, or the environment's.
    fn seeded(default: u64) -> (u64, Self) {
        let seed = std::env::var(SEED_ENV).map_or(default, |s| s.parse().unwrap());
        (seed, Self(seed))
    }
    /// Uniform in `1..=max`.
    fn upto(&mut self, max: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        1 + (z ^ (z >> 31)) % max
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.upto(i as u64 + 1) as usize - 1);
        }
    }
}

// ---------------------------------------------------------------------------
// (a) Writers killed

#[derive(Debug, Clone, Copy)]
enum Kill {
    /// The process exits at this hit of a failpoint, whichever thread it is.
    Failpoint(&'static str, u64),
    /// `SIGKILL` once this many acknowledgements arrived.
    AfterAcks(u64),
}

/// Kill the workload on `dir` once, recover, and return the stored batches.
fn crash(dir: &Path, stored: &Seqs, kill: Kill) -> Result<Seqs, String> {
    let from: Vec<String> = (0..WRITERS).map(|w| count(stored, w).to_string()).collect();
    let mut env = vec![
        (DIR_ENV, dir.display().to_string()),
        (START_ENV, from.join(",")),
    ];
    let mut kill_after = u64::MAX;
    match kill {
        Kill::Failpoint(name, hit) => {
            env.push(("STRATADB_FAILPOINTS", format!("{name}=exit@{hit}")));
        }
        Kill::AfterAcks(n) => kill_after = n,
    }
    let died = run_child("concurrent_child", &env, |line| {
        kill_after -= u64::from(line.contains("ACK "));
        kill_after == 0
    });
    let as_planned = match kill {
        Kill::Failpoint(..) => died.status.code() == Some(failpoint::EXIT_CODE),
        Kill::AfterAcks(_) => died.status.signal() == Some(9),
    };
    if !as_planned {
        return Err(format!(
            "child ended with {} after {} acknowledgements: {}",
            died.status,
            acks(&died.lines).len(),
            died.stderr
        ));
    }
    let mut durable = stored.clone();
    durable.extend(acks(&died.lines));
    let acked: Vec<u64> = (0..WRITERS).map(|w| count(&durable, w)).collect();
    recover(dir, &opts(dir), &durable, &acked)
}

/// Crash databases over and over, four times each.
fn crash_all(name: &str, seed: u64, kills: &[Kill]) {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut batches = 0;
    for (d, kills) in kills.chunks(4).enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let mut stored = Seqs::new();
        for (i, &kill) in kills.iter().enumerate() {
            stored = crash(dir.path(), &stored, kill).unwrap_or_else(|why| {
                panic!(
                    "{SEED_ENV}={seed}: database {d}, crash {} of {:?}: {why}",
                    i + 1,
                    kills
                )
            });
        }
        batches += stored.len();
    }
    eprintln!(
        "{name}: seed {seed}, {} crashes, {batches} batches stored",
        kills.len()
    );
}

/// Every durability transition of commits, rotation, flush and compaction,
/// with the highest hit to crash at (the workload passes each soon enough).
const FAILPOINTS: [(&str, u64); 16] = [
    ("wal::before_write", 200),
    ("wal::torn_write", 200),
    ("wal::before_sync", 50),
    ("wal::after_sync", 50),
    ("engine::after_wal_commit", 200),
    ("wal::rotate::after_create", 8),
    ("flush::after_freeze", 6),
    ("segment::torn_write", 10),
    ("flush::after_segment_write", 6),
    ("manifest::before_rename", 12),
    ("manifest::after_rename", 12),
    ("flush::after_manifest_commit", 6),
    ("wal::reclaim::after_delete", 6),
    ("compaction::after_output_write", 5),
    ("compaction::after_manifest_commit", 5),
    ("compaction::after_delete_obsolete", 5),
];

#[test]
fn concurrent_writers_killed_at_every_failpoint() {
    let (seed, mut rng) = Rng::seeded(1);
    let mut kills = FAILPOINTS.map(|(name, max)| Kill::Failpoint(name, rng.upto(max)));
    rng.shuffle(&mut kills);
    crash_all("failpoints", seed, &kills);
}

#[test]
fn concurrent_writers_killed_at_random_moments() {
    let (seed, mut rng) = Rng::seeded(2);
    let kills = [(); 12].map(|()| Kill::AfterAcks(rng.upto(250)));
    crash_all("SIGKILL", seed, &kills);
}

// ---------------------------------------------------------------------------
// (c) A backup killed

#[derive(Debug, Clone, Copy)]
enum KillBackup {
    /// At this hit of a failpoint, counted from the start of the backup.
    Failpoint(&'static str, u64),
    /// `SIGKILL` at this acknowledgement after the backup started.
    AfterAcks(u64),
    /// `SIGKILL` once the backup is assembled but maybe not yet published.
    Assembled,
    /// `SIGKILL` as soon as the backup is published.
    Published,
}

/// Kill a backup, check what is left of it, and take it again. Returns
/// whether the killed process had published it.
fn crash_backup(kill: KillBackup, into_empty_dir: bool) -> Result<bool, String> {
    let root = tempfile::tempdir().unwrap();
    let (data, dest) = (root.path().join("data"), root.path().join("nightly"));
    let tmp = root.path().join("nightly.tmp");
    if into_empty_dir {
        std::fs::create_dir(&dest).unwrap();
    }
    let mut env = vec![
        (DIR_ENV, data.display().to_string()),
        (BACKUP_ENV, dest.display().to_string()),
    ];
    if let KillBackup::Failpoint(name, hit) = kill {
        env.push((BACKUP_FAILPOINT_ENV, format!("{name}=exit@{hit}")));
    }
    let (mut started, mut since) = (false, 0);
    let died = run_child("backup_child", &env, |line| {
        started |= line == "BACKUP STARTED";
        since += u64::from(started && line.contains("ACK "));
        // At the latest when the backup is done: the writers go on.
        line == "BACKUP PUBLISHED"
            || match kill {
                KillBackup::Failpoint(..) => false,
                KillBackup::AfterAcks(n) => since == n,
                KillBackup::Assembled => tmp.join("BACKUP").exists(),
                KillBackup::Published => dest.join("BACKUP").exists(),
            }
    });
    let published = dest.join("BACKUP").exists();
    let as_planned = match kill {
        KillBackup::Failpoint(..) => died.status.code() == Some(failpoint::EXIT_CODE) && !published,
        KillBackup::Published => died.status.signal() == Some(9) && published,
        _ => died.status.signal() == Some(9),
    };
    if !as_planned {
        return Err(format!(
            "child ended with {} (published: {published}): {}",
            died.status, died.stderr
        ));
    }
    let started = (died.lines.iter()).position(|l| l == "BACKUP STARTED");
    let Some(started) = started else {
        return Err("the child died before its backup".into());
    };

    if published {
        // Complete, whatever interrupted the process.
        verify_backup(&dest, None).map_err(|e| format!("published but broken: {e}"))?;
    } else {
        // Neither a listing nor a restore may take it for a backup.
        if dest.exists() && std::fs::read_dir(&dest).unwrap().next().is_some() {
            return Err("the destination holds an unfinished backup".into());
        }
        if read_backup_manifest(&dest).is_ok() || verify_backup(&dest, None).is_ok() {
            return Err("an unfinished backup looks complete".into());
        }
        let target = root.path().join("from-unfinished");
        if restore_backup(&dest, &target, None).is_ok() || target.exists() {
            return Err("an unfinished backup was restored".into());
        }
    }

    // The database itself recovers like after any other crash.
    let durable = acks(&died.lines);
    let acked: Vec<u64> = (0..WRITERS).map(|w| count(&durable, w)).collect();
    let stored = recover(&data, &opts(&data), &durable, &acked)?;

    // The operator runs the backup again.
    let e = Engine::open(opts(&data)).unwrap();
    let again = e.backup(&dest);
    let must_hold = if published {
        match again {
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            other => return Err(format!("a published backup was replaced: {other:?}")),
        }
        // What the call promises: everything acknowledged before it.
        acks(&died.lines[..started])
    } else {
        again.map_err(|err| format!("the backup failed again: {err}"))?;
        stored
    };
    drop(e);
    if tmp.exists() {
        return Err("the unfinished backup was left behind".into());
    }
    let target = root.path().join("restored");
    restore_backup(&dest, &target, None).map_err(|err| format!("restore failed: {err}"))?;
    let e = Engine::open(opts(&target)).unwrap();
    let restored = audit(&e).map_err(|why| format!("restored database: {why}"))?;
    compare(&restored, &must_hold, &[]).map_err(|why| format!("restored database: {why}"))?;
    retry(&e, &restored).map_err(|why| format!("restored database: {why}"))?;
    Ok(published)
}

fn crash_backups(name: &str, seed: u64, kills: &[KillBackup]) {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut published = 0;
    for (i, &kill) in kills.iter().enumerate() {
        let into_empty_dir = i % 2 == 1;
        published += usize::from(crash_backup(kill, into_empty_dir).unwrap_or_else(|why| {
            panic!("{SEED_ENV}={seed}: backup {i} ({kill:?}, into an empty directory: {into_empty_dir}): {why}")
        }));
    }
    eprintln!(
        "{name}: seed {seed}, {} backups killed, {published} of them after publication",
        kills.len()
    );
}

#[test]
fn backup_killed_at_every_failpoint() {
    let (seed, mut rng) = Rng::seeded(3);
    // The child's backup holds 12 segments; its own flush commits the live
    // manifest first (hit 1), then the backup its copy (hit 2).
    let kills = [
        KillBackup::Failpoint("backup::after_segment_copy", 1),
        KillBackup::Failpoint("backup::after_segment_copy", 1 + rng.upto(10)),
        KillBackup::Failpoint("backup::after_segment_copy", 12),
        KillBackup::Failpoint("manifest::before_rename", 2),
        KillBackup::Failpoint("manifest::after_rename", 2),
        KillBackup::Failpoint("backup::before_rename", 1),
        KillBackup::Failpoint("backup::after_rename", 1),
    ];
    crash_backups("backup failpoints", seed, &kills);
}

#[test]
fn backup_killed_at_random_moments() {
    let (seed, mut rng) = Rng::seeded(4);
    let kills = [
        KillBackup::AfterAcks(rng.upto(40)),
        KillBackup::AfterAcks(rng.upto(80)),
        KillBackup::AfterAcks(rng.upto(160)),
        KillBackup::Assembled,
        KillBackup::Assembled,
        KillBackup::Published,
        KillBackup::Published,
    ];
    crash_backups("backup SIGKILL", seed, &kills);
}

/// A backup killed once its BACKUP file is written stays behind as
/// `<name>.tmp`. `GET /api/v1/admin/backup` lists every directory under the
/// backup root that [`read_backup_manifest`] accepts: not this one.
#[test]
fn killed_backup_is_not_listed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    let backups = root.path().join("backups");
    std::fs::create_dir(&backups).unwrap();
    let env = [
        (DIR_ENV, root.path().join("data").display().to_string()),
        (BACKUP_ENV, backups.join("nightly").display().to_string()),
        (
            BACKUP_FAILPOINT_ENV,
            "backup::after_rename=exit@1".to_owned(),
        ),
    ];
    let died = run_child("backup_child", &env, |_| false);
    assert_eq!(died.status.code(), Some(failpoint::EXIT_CODE));
    let listed: Vec<_> = std::fs::read_dir(&backups)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| read_backup_manifest(p).is_ok())
        .collect();
    assert!(listed.is_empty(), "never published, but listed: {listed:?}");
    // Its files are all there, so an operator who names it can still check and
    // restore it.
    let left = backups.join("nightly.tmp");
    verify_backup(&left, None).unwrap();
    let target = root.path().join("restored");
    restore_backup(&left, &target, None).unwrap();
    let restored = audit(&Engine::open(opts(&target)).unwrap()).unwrap();
    let started = died.lines.iter().position(|l| l == "BACKUP STARTED");
    let before = acks(&died.lines[..started.unwrap()]);
    compare(&restored, &before, &[]).unwrap();
}

// ---------------------------------------------------------------------------
// (b) Power loss under concurrent writers

/// Makes the recorder exact with several writers. After an fsync the recorder
/// reads the file back as its durable content, and around it copies the whole
/// tree; a frame appended by another writer in between would wrongly count as
/// durable. So no write overlaps an fsync here: a writer's append lands before
/// it or right after it, while the group's leader has yet to publish the
/// result. Renames and unlinks do not pass through this interface; the
/// workload keeps them apart from other writers (see [`record`]).
#[derive(Debug, Clone)]
struct OrderedIo {
    inner: Arc<dyn IoEngine>,
    order: Arc<Mutex<()>>,
}

#[derive(Debug)]
struct OrderedFile {
    inner: Arc<dyn WriteFile>,
    order: Arc<Mutex<()>>,
}

impl OrderedIo {
    fn file(&self, inner: Arc<dyn WriteFile>) -> Arc<dyn WriteFile> {
        Arc::new(OrderedFile {
            inner,
            order: Arc::clone(&self.order),
        })
    }
}

impl IoEngine for OrderedIo {
    fn name(&self) -> &'static str {
        "ordered"
    }
    fn open(&self, path: &Path) -> stratadb_common::Result<io::FileRef> {
        self.inner.open(path)
    }
    fn submit(&self, reqs: Vec<ReadReq>) -> Submission {
        self.inner.submit(reqs)
    }
    fn complete(&self, s: Submission) -> Vec<stratadb_common::Result<Vec<u8>>> {
        self.inner.complete(s)
    }
    fn create_new(&self, path: &Path) -> stratadb_common::Result<Arc<dyn WriteFile>> {
        self.inner.create_new(path).map(|f| self.file(f))
    }
    fn open_write(&self, path: &Path) -> stratadb_common::Result<Arc<dyn WriteFile>> {
        self.inner.open_write(path).map(|f| self.file(f))
    }
    fn stats(&self) -> IoStats {
        self.inner.stats()
    }
    fn forget(&self, file: &io::FileRef) {
        self.inner.forget(file);
    }
}

impl WriteFile for OrderedFile {
    fn path(&self) -> &Path {
        self.inner.path()
    }
    fn write_at(&self, data: &[u8], offset: u64) -> stratadb_common::Result<usize> {
        let _g = self.order.lock().unwrap();
        self.inner.write_at(data, offset)
    }
    fn sync(&self, data_only: bool) -> stratadb_common::Result<()> {
        let _g = self.order.lock().unwrap();
        self.inner.sync(data_only)
    }
    fn set_len(&self, len: u64) -> stratadb_common::Result<()> {
        let _g = self.order.lock().unwrap();
        self.inner.set_len(len)
    }
    fn len(&self) -> stratadb_common::Result<u64> {
        self.inner.len()
    }
}

const ROUNDS: u64 = 8;
const PER_ROUND: u64 = 3;

struct Recording {
    images: Vec<CrashImage>,
    /// Acknowledged batches in order. An image's tag holds two lengths of it:
    /// `durable << 32 | acknowledged` when the power failed.
    log: Vec<((usize, u64), u64)>,
    /// Batches the largest group commit made durable together.
    largest_group: f64,
}

/// Run the workload under the recorder. Writers of one round run at once and
/// rotate the WAL among themselves (with the WAL locked, so the recorder sees
/// a consistent tree). Flushes and compactions run between rounds: their
/// renames and unlinks would change the tree while the recorder copies it.
fn record(root: &Path, d: Durability) -> Recording {
    std::fs::create_dir_all(root).unwrap();
    simfs::enable(root, 5000);
    let mut o = opts(root);
    o.wal.durability = d;
    o.wal.segment_max_bytes = 4096;
    o.io = Some(Arc::new(OrderedIo {
        inner: io::default_io(),
        order: Arc::default(),
    }));
    let e = Engine::open(o).unwrap();
    let log = Mutex::new(Vec::new());
    let mut flushed = 0; // batches in segments, durable even with `async`
    for round in 0..ROUNDS {
        std::thread::scope(|s| {
            for w in 0..WRITERS {
                let (e, log) = (&e, &log);
                s.spawn(move || {
                    for b in round * PER_ROUND..(round + 1) * PER_ROUND {
                        let r = e
                            .write_batch_idempotent(&tenant(w), batch(w, b), Some(key(w, b)))
                            .unwrap();
                        let mut log = log.lock().unwrap();
                        log.push(((w, b), r.commit_seq));
                        let acked = log.len() as u64;
                        let volatile = d == Durability::Async;
                        let durable = if volatile { flushed } else { acked };
                        simfs::set_tag(durable << 32 | acked);
                    }
                });
            }
        });
        if round % 2 == 1 {
            e.flush().unwrap();
            flushed = log.lock().unwrap().len() as u64;
            simfs::set_tag(flushed << 32 | flushed);
        }
        if round % 4 == 3 {
            e.compact().unwrap();
        }
    }
    let groups = e.stats().wal_metrics.group_size;
    let largest_group = (groups.bounds.iter().chain([&f64::INFINITY]))
        .zip(&groups.buckets)
        .filter(|(_, n)| **n > 0)
        .fold(0.0, |_, (le, _)| *le);
    drop(e);
    Recording {
        images: simfs::disable(),
        log: log.into_inner().unwrap(),
        largest_group,
    }
}

fn power_loss(d: Durability) {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (seed, mut rng) = Rng::seeded(5);
    let work = tempfile::tempdir().unwrap();
    let rec = record(&work.path().join("live"), d);
    assert!(
        rec.images.len() > 50,
        "only {} crash points",
        rec.images.len()
    );
    let (mut states, mut failures) = (0, Vec::new());
    for (i, img) in rec.images.iter().enumerate() {
        let first = |n: u64| rec.log[..n as usize].iter().copied().collect::<Seqs>();
        let durable = first(img.tag >> 32);
        let acked = first(img.tag & 0xffff_ffff);
        let acked: Vec<u64> = (0..WRITERS).map(|w| count(&acked, w)).collect();
        let random = Variant::Random(rng.upto(u64::MAX));
        // The process-kill tests cover `Variant::Current`, everything written.
        for v in [Variant::Durable, random] {
            let dir = work.path().join(format!("{i}-{states}"));
            img.materialize(v, &dir).unwrap();
            let mut o = opts(&dir);
            o.wal.durability = d;
            // The data on all; everything a client may do next on a sample. Not
            // with `async`, whose receipts say less: see `power_loss_sim.rs`.
            let r = if states % 13 == 0 && d != Durability::Async {
                recover(&dir, &o, &durable, &acked).map(|_| ())
            } else {
                Engine::open(o)
                    .map_err(|err| format!("open failed: {err}"))
                    .and_then(|e| compare(&audit(&e)?, &durable, &acked))
            };
            if let Err(why) = r {
                failures.push(format!("[{i}] {} / {v:?}: {why}", img.label));
            }
            states += 1;
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    eprintln!(
        "{d:?}, {WRITERS} writers: {} crash points, {states} recovered states, {} failures; \
         largest group <= {} batches",
        rec.images.len(),
        failures.len(),
        rec.largest_group
    );
    assert!(
        failures.is_empty(),
        "{SEED_ENV}={seed}: {} of {states} power-loss states violated invariants; first 20:\n{}",
        failures.len(),
        failures[..failures.len().min(20)].join("\n")
    );
    assert!(
        rec.largest_group > 1.0,
        "no two batches shared a group commit"
    );
}

#[test]
fn power_loss_concurrent_group_commit() {
    power_loss(Durability::GroupCommit {
        max_delay: Duration::from_millis(2),
    });
}

#[test]
fn power_loss_concurrent_async() {
    power_loss(Durability::Async);
}
