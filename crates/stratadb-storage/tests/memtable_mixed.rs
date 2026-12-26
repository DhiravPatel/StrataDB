//! Batches of any size share the memtable's row slots and column parts
//! (ADR-0033). Whatever the mix, a snapshot holds exactly the batches
//! committed before it, in order, also next to a writer and a flush.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use proptest::prelude::*;
use stratadb_common::TenantId;
use stratadb_schema::column::{ColumnData, ColumnId};
use stratadb_schema::{Event, Severity, Value};
use stratadb_storage::{
    ColumnRequest, Durability, Engine, EngineOptions, Pruning, ScanSource, Snapshot,
};

/// Row `i` of `t`; event times ascend, so rows sorted by time are in the
/// order they were written.
fn event(t: &TenantId, i: i64) -> Event {
    let mut e = Event::new(t.clone(), 1_000 + i, i);
    e.severity = [Severity::Info, Severity::Warn, Severity::Error][(i % 3) as usize];
    e.service = (i % 5 != 0).then(|| format!("{t}-{}", i % 4));
    e.trace_id = (i % 3 == 0).then(|| format!("{i:032x}"));
    e.body = Some(Value::String(format!("message {i} of {t}")));
    if i % 2 == 0 {
        e.attributes.insert("k".into(), Value::Int(i));
    }
    e
}

/// The plain reference of one tenant: every row it will have, with the
/// position in its batch, and the row counts at which a batch ends.
struct Reference {
    tenant: TenantId,
    rows: Vec<(u32, Event)>,
    ends: BTreeSet<usize>,
    /// Rows acknowledged so far.
    acked: AtomicUsize,
}

impl Reference {
    fn new(k: usize, batches: &[(usize, usize)]) -> Self {
        let tenant = TenantId::new(format!("t{k}")).unwrap();
        let (mut rows, mut ends) = (Vec::new(), BTreeSet::from([0]));
        for (_, n) in batches.iter().filter(|b| b.0 == k) {
            for idx in 0..*n {
                rows.push((idx as u32, event(&tenant, rows.len() as i64)));
            }
            ends.insert(rows.len());
        }
        Self {
            tenant,
            rows,
            ends,
            acked: AtomicUsize::new(0),
        }
    }

    /// Check `snap`, taken when at least `acked` rows were acknowledged.
    fn check(&self, snap: &Snapshot, acked: usize, window: usize) {
        let got = snap.scan_all().unwrap();
        let n = got.len();
        assert!(n >= acked, "{n} rows visible, {acked} acknowledged");
        assert!(self.ends.contains(&n), "part of a batch is visible");
        let mut last = 0;
        for ((seq, idx, e), (want_idx, want)) in got.iter().zip(&self.rows) {
            assert_eq!((idx, e), (want_idx, want));
            assert!(if *idx == 0 { *seq > last } else { *seq == last });
            last = *seq;
        }
        // The columns a query reads, over the rows still in memory.
        let none = BTreeSet::new();
        let req = ColumnRequest {
            columns: &[
                ColumnId::Seq,
                ColumnId::Idx,
                ColumnId::EventTime,
                ColumnId::Severity,
                ColumnId::Body,
            ],
            attr_keys: &none,
            whole_attributes: false,
            resource_keys: &none,
            whole_resource: false,
            raw_attr_keys: &none,
            raw_resource_keys: &none,
            projection: false,
        };
        let mut at = n - snap.memory_row_count();
        for w in snap.memory_chunks(window) {
            let want = &got[at..at + w.rows() as usize];
            at += want.len();
            // What a window says about its rows holds for each of them.
            let (times, seqs) = (w.event_time_range(), w.seq_range());
            for (seq, _, e) in want {
                assert!((times.0..=times.1).contains(&e.event_time));
                assert!((seqs.0..=seqs.1).contains(seq));
                let mut p = Pruning::default();
                (p.time_lo, p.time_hi) = (Some(e.event_time), Some(e.event_time));
                p.severities = Some(BTreeSet::from([e.severity.as_u8()]));
                assert!(w.prune(&p).is_none(), "a window with matches is pruned");
            }
            let b = w.read(&self.tenant, &req).unwrap();
            let ints = |f: &dyn Fn(&(u64, u32, Event)) -> i64| {
                ColumnData::Ints(std::sync::Arc::new(want.iter().map(f).collect()))
            };
            assert_eq!(b.columns[&ColumnId::Seq], ints(&|r| r.0 as i64));
            assert_eq!(b.columns[&ColumnId::Idx], ints(&|r| i64::from(r.1)));
            assert_eq!(b.columns[&ColumnId::EventTime], ints(&|r| r.2.event_time));
            let severities = want.iter().map(|r| r.2.severity.as_u8()).collect();
            assert_eq!(
                b.columns[&ColumnId::Severity],
                ColumnData::U8s(std::sync::Arc::new(severities))
            );
            let bodies = want.iter().map(|r| r.2.body.clone()).collect();
            assert_eq!(
                b.columns[&ColumnId::Body],
                ColumnData::Values(std::sync::Arc::new(bodies))
            );
        }
        assert_eq!(at, n);
    }
}

/// Ends the threads that wait for the flag, also when a check fails: a
/// failure must not hang the test.
struct Done<'a>(&'a AtomicBool);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn batch_rows() -> impl Strategy<Value = usize> {
    prop_oneof![3 => Just(1usize), 3 => 2..=40usize, 1 => 41..=255usize, 2 => 256..=300usize]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    #[test]
    fn mixed_batches_match_a_reference_next_to_readers(
        batches in prop::collection::vec((0..3usize, batch_rows()), 1..60),
        window in prop_oneof![Just(4096usize), 1..200usize],
        flush in any::<bool>(),
    ) {
        let tenants: Vec<Reference> = (0..3).map(|k| Reference::new(k, &batches)).collect();
        let dir = tempfile::tempdir().unwrap();
        let mut o = EngineOptions::new(dir.path());
        o.background = false;
        o.wal.durability = Durability::Async;
        let e = Engine::open(o).unwrap();
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            let running = Done(&done);
            for t in &tenants {
                let (e, done) = (&e, &done);
                s.spawn(move || {
                    while !done.load(Ordering::Acquire) {
                        let acked = t.acked.load(Ordering::Acquire);
                        t.check(&e.snapshot(&t.tenant), acked, window);
                    }
                });
            }
            if flush {
                s.spawn(|| {
                    while !done.load(Ordering::Acquire) {
                        e.flush().unwrap();
                    }
                });
            }
            // Old snapshots keep their rows whatever is written later.
            let mut held = Vec::new();
            for (k, n) in &batches {
                let t = &tenants[*k];
                let from = t.acked.load(Ordering::Relaxed);
                let rows = t.rows[from..from + n].iter().map(|r| r.1.clone()).collect();
                e.write_batch(&t.tenant, rows).unwrap();
                t.acked.store(from + n, Ordering::Release);
                held.push((t, from + n, e.snapshot(&t.tenant)));
            }
            drop(running);
            for (t, n, snap) in held.iter().step_by(7) {
                t.check(snap, *n, window);
                assert_eq!(snap.scan_all().unwrap().len(), *n);
            }
        });
        for t in &tenants {
            t.check(&e.snapshot(&t.tenant), t.rows.len(), window);
        }
    }
}
