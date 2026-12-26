//! Streamed results (spec STRATA-SYS-06-002, ADR-0047): unsorted row
//! queries hand rows to the sink in blocks as the scan produces them.
//! - streamed blocks plus the remaining output equal the unstreamed result,
//!   in order;
//! - the LIMIT and the result row bound hold across blocks;
//! - an error from the sink (a client that went away) stops the scan;
//! - sorted and aggregate queries are not streamed by the executor.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::sync::{Arc, Mutex};

use stratadb_common::{Error, ErrorKind, TenantId};
use stratadb_query::{execute, Datum, QueryOptions, StreamSink, STREAM_BLOCK_ROWS};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions};

fn t() -> TenantId {
    TenantId::new("s").unwrap()
}

fn engine(dir: &std::path::Path) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    let e = Engine::open(o).unwrap();
    for s in 0..4i64 {
        let evs: Vec<Event> = (0..6000i64)
            .map(|i| {
                let mut ev = Event::new(t(), 1_795_170_600_000_000_000 + (s * 6000 + i) * 1_000, 1);
                ev.service = Some(format!("svc-{}", i % 3));
                ev.body = Some(Value::String(format!("row {s}/{i}")));
                ev
            })
            .collect();
        e.write_batch(&t(), evs).unwrap();
        if s < 3 {
            e.flush().unwrap();
        }
    }
    e
}

type Blocks = Arc<Mutex<Vec<Vec<Vec<Datum>>>>>;

fn sink(blocks: &Blocks) -> StreamSink {
    let b = Arc::clone(blocks);
    StreamSink::new(move |rows| {
        b.lock().unwrap().push(rows);
        Ok(())
    })
}

#[test]
fn streamed_blocks_plus_the_rest_equal_the_whole_result() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let snap = e.snapshot(&t());
    for sql in [
        "SELECT body, service FROM logs",
        "SELECT body FROM logs WHERE service = 'svc-1'",
        "SELECT body FROM logs LIMIT 10000",
        "SELECT body FROM logs LIMIT 5000",
        "SELECT body FROM logs LIMIT 3",
    ] {
        let whole = execute(&snap, sql, &QueryOptions::default()).unwrap();
        let blocks: Blocks = Arc::default();
        let o = QueryOptions {
            stream: Some(sink(&blocks)),
            ..QueryOptions::default()
        };
        let out = execute(&snap, sql, &o).unwrap();
        let got: Vec<Vec<Datum>> = blocks
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .cloned()
            .chain(out.rows.iter().cloned())
            .collect();
        assert_eq!(got, whole.rows, "{sql}");
        let streamed: usize = blocks.lock().unwrap().iter().map(Vec::len).sum();
        assert_eq!(out.stats.rows_streamed as usize, streamed, "{sql}");
        assert!(blocks
            .lock()
            .unwrap()
            .iter()
            .all(|b| !b.is_empty() && b.len() <= STREAM_BLOCK_ROWS));
        if whole.rows.len() > STREAM_BLOCK_ROWS {
            assert!(streamed > 0, "{sql}: large results stream");
        }
    }
}

#[test]
fn sorted_and_aggregate_queries_are_not_streamed_by_the_executor() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let snap = e.snapshot(&t());
    for sql in [
        "SELECT body FROM logs ORDER BY body",
        "SELECT service, count(*) FROM logs GROUP BY service",
    ] {
        let blocks: Blocks = Arc::default();
        let o = QueryOptions {
            stream: Some(sink(&blocks)),
            ..QueryOptions::default()
        };
        let out = execute(&snap, sql, &o).unwrap();
        assert!(blocks.lock().unwrap().is_empty(), "{sql}");
        assert_eq!(out.stats.rows_streamed, 0);
        assert_eq!(
            out.rows,
            execute(&snap, sql, &QueryOptions::default()).unwrap().rows
        );
    }
}

#[test]
fn the_row_bound_holds_and_a_failing_sink_stops_the_scan() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let snap = e.snapshot(&t());
    // More rows than allowed: an error, and never more than the bound sent.
    let blocks: Blocks = Arc::default();
    let o = QueryOptions {
        stream: Some(sink(&blocks)),
        max_result_rows: 10_000,
        ..QueryOptions::default()
    };
    let err = execute(&snap, "SELECT body FROM logs", &o).unwrap_err();
    assert!(err.to_string().contains("more than 10000 rows"), "{err}");
    assert!(!err.is_retryable());
    let sent: usize = blocks.lock().unwrap().iter().map(Vec::len).sum();
    assert!(sent <= 10_000, "{sent}");
    // The sink fails on the first block (the client went away): the query
    // stops with that error long before reading everything.
    let calls = Arc::new(Mutex::new(0));
    let c = Arc::clone(&calls);
    let o = QueryOptions {
        stream: Some(StreamSink::new(move |_| {
            *c.lock().unwrap() += 1;
            Err(Error::new(ErrorKind::Cancelled, "client disconnected"))
        })),
        ..QueryOptions::default()
    };
    let err = execute(&snap, "SELECT body FROM logs", &o).unwrap_err();
    assert!(err.to_string().contains("client disconnected"), "{err}");
    assert_eq!(*calls.lock().unwrap(), 1);
}
