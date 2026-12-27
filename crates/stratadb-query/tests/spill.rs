//! Queries that continue on disk (ADR-0066): whatever the memory limit, the
//! rows, their order, every bit of a float sum and every error are those of
//! the same query in memory; and nothing is left on disk however it ends.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures
#![allow(clippy::disallowed_methods)] // reads and damages temporary files on purpose

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use stratadb_common::io::{Fault, FaultyIo, PreadEngine};
use stratadb_common::spill::{BlockAddr, SpillFile, SpillStore};
use stratadb_common::{Error, ErrorKind, Result, TenantId};
use stratadb_query::{
    execute, execute_page, PageRequest, PartialCache, QueryOptions, QueryOutput, QueryStats,
    StreamSink,
};
use stratadb_schema::{Event, Severity, Value};
use stratadb_storage::{Durability, Engine, EngineOptions, SpillArea};

const BASE: i64 = 1_795_170_600_000_000_000;
const KIB: usize = 1024;

fn tenant() -> TenantId {
    TenantId::new("spill").unwrap()
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// `n` events with `keys` different users: numbers whose sums depend on the
/// order of addition, one attribute of every type, and missing values.
fn events(r: &mut Rng, n: usize, keys: u64) -> Vec<Event> {
    (0..n)
        .map(|i| {
            let mut ev = Event::new(tenant(), BASE + r.below(4000) as i64 * 1_000_000, 1);
            ev.event_id = Some(format!("e{i}-{}", r.next()));
            ev.service = Some(format!("svc-{}", r.below(5)));
            ev.severity = [Severity::Info, Severity::Error, Severity::Warn][r.below(3) as usize];
            ev.body = Some(Value::String(format!("needle request {}", r.below(500))));
            let a = &mut ev.attributes;
            if r.below(11) > 0 {
                a.insert(
                    "user".into(),
                    Value::String(format!("user-{}", r.below(keys))),
                );
            }
            let f = (r.below(2000) as f64 - 1000.0) / 7.0 * 10f64.powi(r.below(13) as i32 - 6);
            a.insert("f".into(), Value::Float(f));
            if r.below(3) > 0 {
                a.insert("n".into(), Value::Int(r.below(1000) as i64 - 500));
            }
            let any = match r.below(6) {
                0 => Value::Int(r.below(9) as i64),
                1 => Value::Float(r.below(9) as f64 / 2.0),
                2 => Value::String(format!("s{}", r.below(9))),
                3 => Value::Bool(r.below(2) == 0),
                4 => Value::UInt(r.below(9)),
                _ => Value::Null,
            };
            a.insert("any".into(), any);
            ev
        })
        .collect()
}

fn options(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o
}

/// `segments` flushed segments of `rows` events and a memtable of as many.
fn fill(e: &Engine, seed: u64, segments: usize, rows: usize, keys: u64) {
    let mut r = Rng(seed);
    for s in 0..=segments {
        e.write_batch(&tenant(), events(&mut r, rows, keys))
            .unwrap();
        if s < segments {
            e.flush().unwrap();
        }
    }
}

/// 8 segments and a memtable of 700 events each, 3000 users.
fn data() -> (tempfile::TempDir, Engine) {
    let d = tempfile::tempdir().unwrap();
    let e = Engine::open(options(d.path())).unwrap();
    fill(&e, 1, 8, 700, 3000);
    (d, e)
}

fn in_memory(parallelism: usize) -> QueryOptions {
    QueryOptions {
        parallelism,
        // As many workers as asked for.
        target_ms_per_worker: 0.0,
        ..QueryOptions::default()
    }
}

fn spilling(store: Arc<dyn SpillStore>, limit: usize, parallelism: usize) -> QueryOptions {
    QueryOptions {
        max_memory_bytes: limit,
        spill: Some(store),
        ..in_memory(parallelism)
    }
}

fn store(area: &Arc<SpillArea>) -> Arc<dyn SpillStore> {
    area.query(1 << 40, 1 << 41)
}

/// The result of `sql`, whole. A query that may spill streams it, because the
/// limits here are lower than what most results need.
fn run(e: &Engine, sql: &str, o: &QueryOptions) -> Result<QueryOutput> {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let mut o = o.clone();
    if o.stream.is_some() {
        return execute(&e.snapshot(&tenant()), sql, &o);
    }
    if o.spill.is_some() {
        let sent = Arc::clone(&sent);
        o.stream = Some(StreamSink::new(move |block| {
            sent.lock().unwrap().extend(block);
            Ok(())
        }));
    }
    let mut out = execute(&e.snapshot(&tenant()), sql, &o)?;
    let mut rows = std::mem::take(&mut *sent.lock().unwrap());
    assert_eq!(rows.len() as u64, out.stats.rows_streamed);
    rows.append(&mut out.rows);
    out.rows = rows;
    Ok(out)
}

/// A limit of the query itself: it would fail again.
fn over_limit(e: &Error) -> bool {
    e.kind() == ErrorKind::ResourceExhausted && !e.is_retryable()
}

type Rows = [Vec<Option<Value>>];

/// How two results differ, to the last bit (`==` holds for 0.0 and -0.0).
fn difference(got: &Rows, want: &Rows) -> Option<String> {
    if got.len() != want.len() {
        return Some(format!("{} rows instead of {}", got.len(), want.len()));
    }
    let i = (0..got.len()).find(|&i| format!("{:?}", got[i]) != format!("{:?}", want[i]))?;
    Some(format!("row {i} is {:?} instead of {:?}", got[i], want[i]))
}

fn same(got: &Rows, want: &Rows, what: &str) {
    assert_eq!(difference(got, want), None, "{what}");
}

fn no_files_left(area: &SpillArea, dir: &Path, what: &str) {
    let s = area.stats();
    assert_eq!((s.bytes_in_use, s.files_open), (0, 0), "{what}");
    if let Ok(left) = std::fs::read_dir(dir.join("spill")) {
        let left: Vec<_> = left.map(|f| f.unwrap().file_name()).collect();
        assert!(left.is_empty(), "{what}: {left:?}");
    }
}

const ALL_AGGS: &str = "count(*) AS c, count(attributes['n']) AS cn, sum(attributes['f']) AS sf, \
     avg(attributes['f']) AS af, sum(attributes['n']) AS sn, min(attributes['f']) AS mf, \
     max(body) AS mb, min(event_time) AS mt, approx_count_distinct(body) AS d, \
     approx_quantile(attributes['f'], 0.9) AS q";

/// Aggregations and sorts, each over far more state than the limits below.
fn queries() -> Vec<String> {
    let u = "attributes['user']";
    vec![
        format!("SELECT {u} AS u, {ALL_AGGS} FROM logs GROUP BY {u}"),
        format!("SELECT {u} AS u, sum(attributes['f']) AS s, count(*) AS c FROM logs GROUP BY {u} ORDER BY c DESC"),
        format!("SELECT {u} AS u, sum(attributes['f']) AS s FROM logs GROUP BY {u} ORDER BY s, u"),
        format!("SELECT {u} AS u, count(*) AS c FROM logs GROUP BY {u} ORDER BY c DESC LIMIT 10"),
        format!("SELECT {u} AS u, count(*) AS c FROM logs GROUP BY {u} LIMIT 1500"),
        format!("SELECT service, {u} AS u, severity, avg(attributes['f']) AS a FROM logs WHERE severity != 'WARN' GROUP BY service, {u}, severity"),
        format!("SELECT event_time, {u} AS u, sum(attributes['f']) AS s FROM logs GROUP BY event_time, {u}"),
        "SELECT event_id, count(*) AS c FROM logs GROUP BY event_id".into(),
        // Groups that are not shown, chosen by an aggregate that is and one that is not.
        format!("SELECT {u} AS u, count(*) AS c FROM logs GROUP BY u HAVING c > 2 AND max(attributes['f']) > 0"),
        format!("SELECT {u} AS u, sum(attributes['f']) AS s FROM logs GROUP BY 1 HAVING count(*) BETWEEN 2 AND 3 ORDER BY s DESC LIMIT 1200"),
        format!("SELECT {u} AS u FROM logs GROUP BY u HAVING count(*) > 1 LIMIT 700"),
        format!("SELECT DISTINCT {u} AS u, body FROM logs ORDER BY body, u"),
        "SELECT DISTINCT event_id FROM logs LIMIT 3000".into(),
        "SELECT * FROM logs ORDER BY attributes['n'], event_time DESC".into(),
        "SELECT event_id, attributes['any'] AS a FROM logs ORDER BY attributes['any'] DESC".into(),
        "SELECT body, event_id FROM logs ORDER BY severity".into(),
        "SELECT event_id, event_time FROM logs ORDER BY event_time DESC LIMIT 5000".into(),
        "SELECT event_id, body FROM logs WHERE service = 'svc-3' ORDER BY body, attributes['f'] LIMIT 4000".into(),
    ]
}

#[test]
fn results_are_those_of_the_query_in_memory() {
    let (dir, e) = &data();
    let area = e.spill_area();
    let mut splits = 0;
    let mut wrong = Vec::new();
    for sql in queries() {
        for parallelism in [1, 4] {
            let want = run(e, &sql, &in_memory(parallelism)).unwrap();
            assert_eq!(want.stats.spill_bytes, 0);
            for limit in [2048 * KIB, 640 * KIB, 400 * KIB] {
                let mut check = |ok: bool, text: String| {
                    if !ok {
                        wrong.push(format!("{sql} [{parallelism} workers, {limit} B]: {text}"));
                    }
                };
                let got = match run(e, &sql, &spilling(store(area), limit, parallelism)) {
                    Ok(got) => got,
                    Err(err) => {
                        check(false, err.to_string());
                        continue;
                    }
                };
                let diff = difference(&got.rows, &want.rows);
                check(diff.is_none(), diff.unwrap_or_default());
                let (g, w) = (&got.stats, &want.stats);
                let counts = |s: &QueryStats| {
                    let estimated = (s.distinct_estimated, s.quantile_estimated);
                    (s.rows_scanned, s.rows_matched, estimated)
                };
                check(counts(g) == counts(w), "other counts".into());
                let peak = g.memory_reserved_peak;
                check(peak <= limit as u64, format!("{peak} B reserved"));
                splits += g.spill_splits;
                if limit == 400 * KIB {
                    check(g.spill_bytes > 0, "stayed in memory".into());
                    // Without a place to spill it fails, as before.
                    let mut o = spilling(store(area), limit, parallelism);
                    o.spill = None;
                    let err = run(e, &sql, &o).err();
                    check(err.is_some_and(|e| over_limit(&e)), "no limit error".into());
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(splits > 0, "no partition was split again");
    no_files_left(area, dir.path(), "after all queries");
}

/// The next batch of one worker may not fit beside what the others hold: it
/// waits for them instead of failing the query. (Whether that happens is up to
/// timing; `exec::spill::tests` has the wait by itself.)
#[test]
fn workers_make_room_for_each_other() {
    let (dir, e) = &data();
    let area = e.spill_area();
    let sql = "SELECT attributes['user'] AS u, count(*) AS c FROM logs \
               GROUP BY attributes['user'] ORDER BY c DESC LIMIT 10";
    let want = run(e, sql, &in_memory(4)).unwrap();
    for n in 0..40 {
        let got = run(e, sql, &spilling(store(area), 400 * KIB, 4))
            .unwrap_or_else(|err| panic!("run {n}: {err}"));
        same(&got.rows, &want.rows, sql);
    }
    no_files_left(area, dir.path(), "waiting workers");
}

/// Rows so long that only a few runs can be read at once.
#[test]
fn long_rows_are_merged_in_passes() {
    let d = tempfile::tempdir().unwrap();
    let e = Engine::open(options(d.path())).unwrap();
    let mut r = Rng(11);
    for _ in 0..60 {
        let mut part = events(&mut r, 10, 50);
        for ev in &mut part {
            let tail = "x".repeat(15_000 + r.below(10_000) as usize);
            ev.body = Some(Value::String(format!("{:03}{tail}", r.below(200))));
        }
        e.write_batch(&tenant(), part).unwrap();
        e.flush().unwrap();
    }
    let area = e.spill_area();
    for sql in [
        "SELECT body, event_id FROM logs ORDER BY body DESC",
        "SELECT body, severity FROM logs ORDER BY severity",
        "SELECT body, event_id FROM logs ORDER BY event_id LIMIT 400",
    ] {
        for parallelism in [1, 4] {
            let what = format!("{sql} [{parallelism}]");
            let want = run(&e, sql, &in_memory(parallelism)).unwrap();
            let got = run(&e, sql, &spilling(store(area), 1024 * KIB, parallelism)).unwrap();
            same(&got.rows, &want.rows, &what);
            assert!(got.stats.spill_merge_passes > 0, "{what}: one pass");
        }
    }
    no_files_left(area, d.path(), "long rows");
}

/// Few groups with a lot of state each, and one group of everything.
#[test]
fn few_large_groups() {
    let (dir, e) = &data();
    let area = e.spill_area();
    for (sql, limit) in [
        (format!("SELECT service, {ALL_AGGS}, approx_count_distinct(event_id) AS de FROM logs GROUP BY service"), 320 * KIB),
        (format!("SELECT service, severity, {ALL_AGGS}, approx_count_distinct(event_id) AS de FROM logs GROUP BY service, severity ORDER BY de"), 320 * KIB),
        ("SELECT schema_version, approx_count_distinct(event_id) AS de, approx_quantile(attributes['f'], 0.5) AS q, sum(attributes['f']) AS s FROM logs GROUP BY schema_version".into(), 256 * KIB),
    ] {
        for parallelism in [1, 4] {
            let want = run(e, &sql, &in_memory(parallelism)).unwrap();
            let what = format!("{sql} [{parallelism}]");
            let got = run(e, &sql, &spilling(store(area), limit, parallelism))
                .unwrap_or_else(|err| panic!("{what}: {err}"));
            same(&got.rows, &want.rows, &what);
        }
    }
    no_files_left(area, dir.path(), "large groups");
}

/// Segments of many chunks: the table goes to disk in the middle of one, with
/// counts not yet in it, and rows of its groups follow, in several segments.
#[test]
fn segments_of_many_chunks() {
    let d = tempfile::tempdir().unwrap();
    let e = Engine::open(options(d.path())).unwrap();
    let mut r = Rng(21);
    let tail = "k".repeat(200);
    for _ in 0..4 {
        let mut part = events(&mut r, 4000, 50);
        for ev in &mut part {
            ev.service = Some(format!("{}{tail}", r.below(900)));
        }
        e.write_batch(&tenant(), part).unwrap();
        e.flush().unwrap();
    }
    let area = e.spill_area();
    let mut wrong = Vec::new();
    for (aggs, dense) in [
        ("count(*) AS c", true),
        ("sum(attributes['f']) AS s, avg(attributes['f']) AS a", true),
        ("count(*) AS c, sum(attributes['f']) AS s", false),
    ] {
        let sql = format!("SELECT service, {aggs} FROM logs GROUP BY service");
        for parallelism in [1, 2, 4] {
            let mut o = in_memory(parallelism);
            o.enable_dense_groups = dense;
            let want = run(&e, &sql, &o).unwrap();
            assert_eq!(want.stats.dense_group_batches > 0, dense);
            let mut spilled = 0;
            let least = if parallelism == 1 { 600 } else { 900 };
            for limit in (least..3600).step_by(450) {
                o.max_memory_bytes = limit * KIB;
                o.spill = Some(store(area));
                let what = format!("{aggs} [{parallelism} workers, {limit} KiB]");
                match run(&e, &sql, &o) {
                    Ok(got) => {
                        spilled += usize::from(got.stats.spill_bytes > 0);
                        wrong.extend(difference(&got.rows, &want.rows).map(|t| (what, t)));
                    }
                    Err(err) => wrong.push((what, err.to_string())),
                }
            }
            assert!(spilled > 0, "{aggs} [{parallelism} workers] never spilled");
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    no_files_left(area, d.path(), "many chunks");
}

/// Partial results from the cache, some segments' in it and some not, and a
/// spilled query leaves nothing partial there.
#[test]
fn the_partial_cache_mixes_with_spilling() {
    let (dir, e) = &data();
    let area = e.spill_area();
    let u = "attributes['user']";
    let sql = format!("SELECT {u} AS u, sum(attributes['f']) AS s FROM logs GROUP BY {u}");
    let early = format!(
        "SELECT {u} AS u, sum(attributes['f']) AS s FROM logs WHERE severity = 'INFO' GROUP BY {u}"
    );
    for sql in [&sql, &early] {
        for parallelism in [1, 4] {
            let want = run(e, sql, &in_memory(4)).unwrap();
            let cache = Arc::new(PartialCache::new(64 << 20, None));
            let with = |limit| QueryOptions {
                partial_cache: Some(Arc::clone(&cache)),
                ..spilling(store(area), limit, parallelism)
            };
            for (n, limit) in [300 * KIB, 900 * KIB, 300 * KIB, 256 << 20, 300 * KIB]
                .into_iter()
                .enumerate()
            {
                let got = run(e, sql, &with(limit)).unwrap();
                same(&got.rows, &want.rows, &format!("{sql} round {n}"));
                if n == 4 {
                    assert!(got.stats.partials_from_cache > 0);
                    // A third of the rows fits in memory once it is cached.
                    assert!(got.stats.spill_bytes > 0 || *sql == early);
                }
            }
        }
    }
    no_files_left(area, dir.path(), "partial cache");
}

/// A sorted result larger than the memory limit can be streamed.
#[test]
fn a_streamed_result_may_exceed_the_limit() {
    let (dir, e) = &data();
    let area = e.spill_area();
    let sql = "SELECT * FROM logs ORDER BY attributes['f']";
    let want = run(e, sql, &in_memory(4)).unwrap();
    let limit = 512 * KIB;
    for parallelism in [1, 4] {
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&blocks);
        let o = QueryOptions {
            stream: Some(StreamSink::new(move |b| {
                sink.lock().unwrap().extend(b);
                Ok(())
            })),
            ..spilling(store(area), limit, parallelism)
        };
        let out = run(e, sql, &o).unwrap();
        let mut got = std::mem::take(&mut *blocks.lock().unwrap());
        assert_eq!(out.stats.rows_streamed as usize, got.len());
        assert!(!got.is_empty(), "nothing was streamed");
        got.extend(out.rows);
        same(&got, &want.rows, "streamed");
        // Whole, it does not fit, and the error says what to do.
        let o = spilling(store(area), limit, parallelism);
        let err = execute(&e.snapshot(&tenant()), sql, &o).unwrap_err();
        assert!(over_limit(&err), "{err}");
        assert!(err.to_string().contains("request it as a stream"), "{err}");
    }
    no_files_left(area, dir.path(), "streams");
}

#[test]
fn pages_are_the_same() {
    let (dir, e) = &data();
    let area = e.spill_area();
    let snap = e.snapshot(&tenant());
    let sql = "SELECT event_id, attributes['n'] AS n FROM logs ORDER BY attributes['n'] DESC";
    let pages = |o: &QueryOptions| {
        let (mut rows, mut cursor, mut spilled) = (Vec::new(), None, 0);
        loop {
            let req = PageRequest {
                page_size: 2500,
                cursor: cursor.take(),
            };
            let p = execute_page(&snap, sql, o, &req).unwrap();
            spilled += p.output.stats.spill_bytes;
            rows.push(p.output.rows);
            cursor = p.next_cursor;
            if cursor.is_none() {
                return (rows, spilled);
            }
        }
    };
    let (want, _) = pages(&in_memory(4));
    for parallelism in [1, 4] {
        let (got, spilled) = pages(&spilling(store(area), 1100 * KIB, parallelism));
        assert!(spilled > 0, "stayed in memory");
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(&want) {
            same(g, w, "page");
        }
    }
    no_files_left(area, dir.path(), "pages");
}

/// The error of a value met only after its row went to disk is the one the
/// query in memory reports, also when a later row fails first.
#[test]
fn errors_are_the_same() {
    let d = tempfile::tempdir().unwrap();
    let e = Engine::open(options(d.path())).unwrap();
    let area = e.spill_area();
    let mut r = Rng(5);
    let mut all = events(&mut r, 6000, 100_000);
    // Two values that cannot be compared, far apart, of a group first seen
    // when the table is full; then one no sum accepts.
    for (i, v) in [
        (4000, Value::Int(1)),
        (4900, Value::Bool(true)),
        (5600, Value::String("x".into())),
    ] {
        let a = &mut all[i].attributes;
        a.insert("user".into(), Value::String("late".into()));
        a.insert("m".into(), v.clone());
        a.insert("n".into(), if i == 5600 { v } else { Value::Int(1) });
    }
    for part in all.chunks(1000) {
        e.write_batch(&tenant(), part.to_vec()).unwrap();
        e.flush().unwrap();
    }
    let u = "attributes['user']";
    for (aggs, text) in [
        ("min(attributes['m'])", "min"),
        ("max(attributes['m'])", "max"),
        ("sum(attributes['n']), max(attributes['m'])", "max"),
        ("sum(attributes['n'])", "sum"),
        // One row is wrong for both: the error is that of the first.
        ("min(attributes['m']), sum(attributes['m'])", "min"),
        ("sum(attributes['m']), min(attributes['m'])", "sum"),
    ] {
        let sql = format!("SELECT {u} AS u, {aggs} FROM logs GROUP BY {u}");
        // One worker: with several, the query in memory reports whichever
        // error stops the scan first.
        let want = run(&e, &sql, &in_memory(1)).unwrap_err();
        assert_eq!(want.kind(), ErrorKind::InvalidInput);
        assert!(want.to_string().to_lowercase().contains(text), "{want}");
        for limit in [300 * KIB, 700 * KIB] {
            let got = run(&e, &sql, &spilling(store(area), limit, 1)).unwrap_err();
            assert_eq!(got.to_string(), want.to_string(), "{sql} [{limit}]");
        }
        if !aggs.contains(',') {
            let got = run(&e, &sql, &spilling(store(area), 700 * KIB, 4)).unwrap_err();
            assert_eq!(got.to_string(), want.to_string(), "{sql} [4 workers]");
        }
    }
    // Too many rows, scanned or returned.
    for sql in [
        format!("SELECT {u} AS u, count(*) FROM logs GROUP BY {u}"),
        "SELECT event_id FROM logs ORDER BY body".into(),
    ] {
        for (scanned, rows) in [(5000, 100_000), (100_000, 1000)] {
            let o = QueryOptions {
                max_rows_scanned: scanned,
                max_result_rows: rows,
                ..in_memory(1)
            };
            let want = run(&e, &sql, &o).unwrap_err();
            let o = QueryOptions {
                max_memory_bytes: 400 * KIB,
                spill: Some(store(area)),
                ..o
            };
            let got = run(&e, &sql, &o).unwrap_err();
            assert_eq!(got.kind(), want.kind(), "{sql}");
            assert_eq!(got.to_string(), want.to_string(), "{sql}");
        }
    }
    no_files_left(area, d.path(), "errors");
}

/// A store that calls `on` before every append and read, numbered from 0.
struct Hooked {
    inner: Arc<dyn SpillStore>,
    hook: Arc<Hook>,
}

struct Hook {
    calls: AtomicUsize,
    #[allow(clippy::type_complexity)]
    on: Box<dyn Fn(usize, bool) -> Result<()> + Send + Sync>,
}

struct HookedFile {
    inner: Arc<dyn SpillFile>,
    hook: Arc<Hook>,
}

impl Hooked {
    /// `on(n, reading)`.
    fn new(
        inner: Arc<dyn SpillStore>,
        on: impl Fn(usize, bool) -> Result<()> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hook: Arc::new(Hook {
                calls: AtomicUsize::new(0),
                on: Box::new(on),
            }),
        })
    }
}

impl Hook {
    fn call(&self, read: bool) -> Result<()> {
        (self.on)(self.calls.fetch_add(1, Ordering::Relaxed), read)
    }
}

impl std::fmt::Debug for Hooked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl std::fmt::Debug for HookedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl SpillStore for Hooked {
    fn create(&self) -> Result<Arc<dyn SpillFile>> {
        Ok(Arc::new(HookedFile {
            inner: self.inner.create()?,
            hook: Arc::clone(&self.hook),
        }))
    }
}

impl SpillFile for HookedFile {
    fn append(&self, block: &[u8]) -> Result<BlockAddr> {
        self.hook.call(false)?;
        self.inner.append(block)
    }

    fn read(&self, at: BlockAddr) -> Result<Vec<u8>> {
        self.hook.call(true)?;
        self.inner.read(at)
    }
}

const GROUPS: &str = "SELECT attributes['user'] AS u, sum(attributes['f']) AS s FROM logs \
     GROUP BY attributes['user'] ORDER BY s";
const SORT: &str = "SELECT event_id, body FROM logs ORDER BY body";

/// Calls of a store during `sql`, which must spill.
fn calls(e: &Engine, sql: &str, limit: usize, parallelism: usize) -> usize {
    let s = Hooked::new(store(e.spill_area()), |_, _| Ok(()));
    let hook = Arc::clone(&s.hook);
    run(e, sql, &spilling(s, limit, parallelism)).unwrap();
    let n = hook.calls.load(Ordering::Relaxed);
    assert!(n > 8, "{sql}: {n} calls");
    n
}

/// Stopped anywhere between the first block written and the last one read.
#[test]
fn a_query_that_ends_early_leaves_no_files() {
    let (dir, e) = &data();
    let area = e.spill_area();
    let limit = 400 * KIB;
    for sql in [GROUPS, SORT] {
        for parallelism in [1, 4] {
            let n = calls(e, sql, limit, parallelism);
            for at in [0, n / 4, n / 2, n * 3 / 4] {
                let what = format!("{sql} [{parallelism}] at call {at} of {n}");
                // Cancelled.
                let flag = Arc::new(AtomicBool::new(false));
                let set = Arc::clone(&flag);
                let s = Hooked::new(store(area), move |i, _| {
                    if i >= at {
                        set.store(true, Ordering::Relaxed);
                    }
                    Ok(())
                });
                let hook = Arc::clone(&s.hook);
                let mut o = spilling(s, limit, parallelism);
                o.cancel = Some(flag);
                let err = run(e, sql, &o).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::Cancelled, "{what}: {err}");
                assert_eq!(err.to_string(), "cancelled: query cancelled", "{what}");
                // Every worker looks at the flag before every block.
                let after = hook.calls.load(Ordering::Relaxed) - at;
                assert!(after <= 2 * parallelism, "{what}: {after} calls later");
                no_files_left(area, dir.path(), &what);

                // Out of time.
                let s = Hooked::new(store(area), move |i, _| {
                    if i == at {
                        std::thread::sleep(Duration::from_millis(700));
                    }
                    Ok(())
                });
                let mut o = spilling(s, limit, parallelism);
                o.timeout = Duration::from_millis(600);
                let err = run(e, sql, &o).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::Timeout, "{what}: {err}");
                no_files_left(area, dir.path(), &what);

                // The device fails.
                let s = Hooked::new(store(area), move |i, _| {
                    if i == at {
                        return Err(Error::corruption("disk", "gone"));
                    }
                    Ok(())
                });
                let err = run(e, sql, &spilling(s, limit, parallelism)).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::Corruption, "{what}: {err}");
                no_files_left(area, dir.path(), &what);
            }
        }
        // The client is gone at the first block of the result.
        let mut o = spilling(store(area), limit, 4);
        o.stream = Some(StreamSink::new(|_| {
            Err(Error::new(ErrorKind::Cancelled, "the client disconnected"))
        }));
        if sql == SORT {
            let err = run(e, sql, &o).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Cancelled, "{err}");
        }
        no_files_left(area, dir.path(), "client gone");
    }
}

#[test]
fn disk_limits_are_clear_errors() {
    let d = tempfile::tempdir().unwrap();
    let faulty = Arc::new(FaultyIo::new(Arc::new(PreadEngine::new(64))));
    let mut o = options(d.path());
    o.io = Some(faulty.clone());
    let e = Engine::open(o).unwrap();
    fill(&e, 3, 4, 700, 3000);
    let area = e.spill_area();
    let limit = 300 * KIB;
    for sql in [GROUPS, SORT] {
        let used = run(&e, sql, &spilling(store(area), limit, 1))
            .unwrap()
            .stats
            .spill_bytes;
        // Checksums come on top of what the query counts.
        assert!(run(&e, sql, &spilling(area.query(used * 2, used * 2), limit, 1)).is_ok());
        for bytes in [0, 4096, used / 2] {
            let err = run(&e, sql, &spilling(area.query(bytes, 1 << 40), limit, 1)).unwrap_err();
            assert!(over_limit(&err), "{err}");
            assert!(
                err.to_string().contains("limits.spill_max_bytes_per_query"),
                "{err}"
            );
            let err = run(&e, sql, &spilling(area.query(1 << 40, bytes), limit, 4)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ResourceExhausted, "{err}");
            assert!(err.to_string().contains("limits.spill_max_bytes_total"));
            assert!(err.is_retryable());
            no_files_left(area, d.path(), "limits");
        }
        // No space left on the device.
        faulty.inject(Some(".tmp"), Fault::Enospc, 1);
        let err = run(&e, sql, &spilling(store(area), limit, 1)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ResourceExhausted, "{err}");
        no_files_left(area, d.path(), "disk full");
    }
    // The engine is unharmed.
    fill(&e, 4, 1, 50, 10);
    assert!(run(&e, SORT, &in_memory(1)).is_ok());
}

/// Another query takes all free memory of the pool while groups are read back:
/// the query waits for it, and if that does not help it fails with an error
/// that says "try again", without splitting its partitions over and over.
#[test]
fn memory_held_by_other_queries_is_waited_for() {
    use stratadb_common::memory::MemoryTracker;
    let (dir, e) = &data();
    let area = e.spill_area();
    // States that hold their values ask for memory one by one.
    let values = "SELECT attributes['user'] AS u, count(DISTINCT body) AS c, \
                  approx_top_k(body, 2) AS t FROM logs GROUP BY attributes['user'] ORDER BY c";
    let mut cases = Vec::new();
    for sql in [GROUPS, values] {
        let want = run(e, sql, &in_memory(1)).unwrap();
        cases.extend([(sql, want.rows.clone(), true), (sql, want.rows, false)]);
    }
    for (sql, want, released) in cases {
        let pool = MemoryTracker::root("pool", 4 << 20);
        let (other, taken) = (Arc::clone(&pool), Arc::new(AtomicBool::new(false)));
        let s = Hooked::new(store(area), move |_, reading| {
            if !reading || taken.swap(true, Ordering::Relaxed) {
                return Ok(());
            }
            let (mut held, mut step) = (0, 1 << 20);
            while step >= 1024 {
                match other.try_reserve(step) {
                    Ok(()) => held += step,
                    Err(_) => step /= 2,
                }
            }
            if released {
                let other = Arc::clone(&other);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(100));
                    other.release(held);
                });
            }
            Ok(())
        });
        let mut o = spilling(s, 400 * KIB, 1);
        o.memory = Some(pool);
        o.memory_wait = Duration::from_millis(if released { 30_000 } else { 50 });
        o.timeout = Duration::from_secs(60);
        match run(e, sql, &o) {
            Ok(got) => {
                assert!(released, "it found memory");
                same(&got.rows, &want, sql);
            }
            Err(err) => {
                assert!(!released, "{err}");
                assert_eq!(err.kind(), ErrorKind::ResourceExhausted);
                assert!(err.is_retryable(), "{err}");
                assert!(err.to_string().contains("other queries hold"), "{err}");
            }
        }
        no_files_left(area, dir.path(), "memory held by others");
    }
}

/// The bytes of all temporary files.
fn on_disk(dir: &Path) -> Vec<u8> {
    let mut all = Vec::new();
    for f in std::fs::read_dir(dir.join("spill")).unwrap() {
        all.extend(std::fs::read(f.unwrap().path()).unwrap());
    }
    all
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Damage to a temporary file is an error, never other rows; and the files of
/// an encrypted database hold nothing readable.
#[test]
fn damaged_files_and_encrypted_files() {
    for encrypted in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let mut o = options(d.path());
        if encrypted {
            o.encryption = Some(Arc::new(stratadb_crypto::StaticKeyProvider(
                stratadb_crypto::SecretKey::from_bytes([9; 32]),
            )));
        }
        let e = Engine::open(o).unwrap();
        fill(&e, 7, 4, 700, 3000);
        let area = e.spill_area();
        let limit = 300 * KIB;
        for (sql, readable) in [(GROUPS, &b"user-1"[..]), (SORT, &b"needle request"[..])] {
            let want = run(&e, sql, &in_memory(1)).unwrap();
            // At the first read everything the scan spilled is there.
            let seen = Arc::new(Mutex::new(None));
            let (path, found) = (d.path().to_path_buf(), Arc::clone(&seen));
            let s = Hooked::new(store(area), move |_, reading| {
                let mut f = found.lock().unwrap();
                if reading && f.is_none() {
                    let bytes = on_disk(&path);
                    assert!(bytes.len() > 10_000);
                    *f = Some(contains(&bytes, readable));
                }
                Ok(())
            });
            let got = run(&e, sql, &spilling(s, limit, 1)).unwrap();
            same(&got.rows, &want.rows, sql);
            assert_eq!(*seen.lock().unwrap(), Some(!encrypted), "{sql}");

            // One byte changes under the query, anywhere.
            for part in 0..5usize {
                let path = d.path().to_path_buf();
                let done = AtomicBool::new(false);
                let s = Hooked::new(store(area), move |_, reading| {
                    if reading && !done.swap(true, Ordering::Relaxed) {
                        for f in std::fs::read_dir(path.join("spill")).unwrap() {
                            let f = f.unwrap().path();
                            let mut b = std::fs::read(&f).unwrap();
                            let at = (b.len() - 1) * part / 4;
                            b[at] ^= 0x10;
                            std::fs::write(&f, b).unwrap();
                        }
                    }
                    Ok(())
                });
                let err = run(&e, sql, &spilling(s, limit, 1)).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::Corruption, "{sql}: {err}");
                assert!(err.to_string().contains("temporary spill file"), "{err}");
            }
        }
        no_files_left(area, d.path(), "damage");
    }
}

/// What may not spill, or need not, does not.
#[test]
fn queries_that_stay_in_memory() {
    let d = tempfile::tempdir().unwrap();
    let small = Engine::open(options(d.path())).unwrap();
    fill(&small, 1, 2, 50, 20);
    for sql in queries() {
        let want = run(&small, &sql, &in_memory(4)).unwrap();
        let got = run(
            &small,
            &sql,
            &spilling(store(small.spill_area()), 64 << 20, 4),
        )
        .unwrap();
        same(&got.rows, &want.rows, &sql);
        assert_eq!(got.stats.spill_bytes, 0);
    }
    assert_eq!(small.spill_area().stats().files_created, 0);
    assert!(!d.path().join("spill").exists(), "made without need");
    // Rows in no order: nothing to put aside.
    let (_dir, e) = &data();
    let o = spilling(store(e.spill_area()), 512 * KIB, 1);
    let err = run(e, "SELECT * FROM logs", &o).unwrap_err();
    assert!(over_limit(&err), "{err}");
    assert_eq!(e.spill_area().stats().files_created, 0);
}

#[test]
fn explain_analyze_names_the_spill() {
    let (_dir, e) = &data();
    let o = || spilling(store(e.spill_area()), 300 * KIB, 4);
    let text = |sql: &str, o: &QueryOptions| {
        let out = run(e, &format!("EXPLAIN ANALYZE {sql}"), o).unwrap();
        (out.explain.unwrap(), out.stats)
    };
    let (t, s) = text(GROUPS, &o());
    assert!(s.spill_partitions > 0 && s.spill_bytes > 0);
    assert!(
        t.contains(&format!(", {} spilled partitions\n", s.spill_partitions)),
        "{t}"
    );
    assert!(t.contains("Hash table: partitioned on disk, "), "{t}");
    assert!(
        t.contains(&format!("Spill: {} B written", s.spill_bytes)),
        "{t}"
    );
    let (t, s) = text(SORT, &o());
    assert!(s.spill_runs > 0);
    assert!(
        t.contains(&format!("{} sorted run(s)", s.spill_runs)),
        "{t}"
    );
    let (t, _) = text(GROUPS, &in_memory(4));
    assert!(t.contains(", 0 spilled partitions\n"), "{t}");
    assert!(!t.contains("Spill:"), "{t}");
}

fn any_query() -> impl Strategy<Value = String> {
    let key = prop::sample::select(vec![
        "attributes['user']",
        "attributes['any']",
        "service",
        "severity",
        "event_time",
        "body",
        "time_bucket(INTERVAL '10 ms', event_time)",
    ]);
    let agg = prop::sample::select(vec![
        "count(*)",
        "count(attributes['any'])",
        "sum(attributes['f'])",
        "avg(attributes['f'])",
        "sum(attributes['n'])",
        "avg(attributes['n'])",
        "min(event_time)",
        "max(attributes['f'])",
        "min(attributes['user'])",
        "max(attributes['any'])",
        "approx_count_distinct(attributes['user'])",
        "approx_count_distinct(event_id)",
        "approx_quantile(attributes['f'], 0.25)",
    ]);
    let filter = prop::sample::select(vec![
        "",
        "WHERE severity = 'INFO' ",
        "WHERE attributes['n'] > 100 ",
        "WHERE body LIKE '%1%' ",
    ]);
    let limit = prop::option::of(1usize..1500);
    let order = prop::collection::vec((0usize..5, any::<bool>()), 0..3);
    let aggregation = (
        prop::collection::vec(key.clone(), 1..3),
        prop::collection::vec(agg, 0..4),
        filter.clone(),
        order.clone(),
        limit.clone(),
    )
        .prop_map(|(keys, aggs, filter, order, limit)| {
            let items: Vec<String> = keys
                .iter()
                .chain(&aggs)
                .enumerate()
                .map(|(i, x)| format!("{x} AS x{i}"))
                .collect();
            let order: Vec<String> = order
                .iter()
                .map(|(i, desc)| {
                    format!(
                        "x{} {}",
                        i % items.len(),
                        if *desc { "DESC" } else { "ASC" }
                    )
                })
                .collect();
            let order = if order.is_empty() {
                String::new()
            } else {
                format!(" ORDER BY {}", order.join(", "))
            };
            let limit = limit.map_or(String::new(), |l| format!(" LIMIT {l}"));
            format!(
                "SELECT {} FROM logs {filter}GROUP BY {}{order}{limit}",
                items.join(", "),
                keys.join(", ")
            )
        });
    let sort = (
        prop::collection::vec((key, any::<bool>()), 1..3),
        filter,
        limit,
    )
        .prop_map(|(keys, filter, limit)| {
            let keys: Vec<String> = keys
                .iter()
                .filter(|(k, _)| !k.starts_with("time_bucket"))
                .map(|(k, desc)| format!("{k} {}", if *desc { "DESC" } else { "ASC" }))
                .collect();
            let order = if keys.is_empty() {
                "event_id".to_owned()
            } else {
                keys.join(", ")
            };
            let limit = limit.map_or(String::new(), |l| format!(" LIMIT {l}"));
            format!(
                "SELECT event_id, body, attributes['f'] AS f FROM logs {filter}ORDER BY \
                 {order}{limit}"
            )
        });
    prop_oneof![2 => aggregation, 1 => sort]
}

#[test]
fn random_queries_over_random_data() {
    let (compared, spilled, refused) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let count = |n: &AtomicUsize| {
        n.fetch_add(1, Ordering::Relaxed);
    };
    let cases = (
        any::<u64>(),
        0usize..6,
        1usize..900,
        prop::sample::select(vec![1u64, 7, 300, 5000]),
        prop::collection::vec(any_query(), 4),
        prop::sample::select(vec![160usize, 200, 300, 500, 1000]),
    );
    let mut runner = TestRunner::new(ProptestConfig {
        cases: 40,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let result = runner.run(&cases, |(seed, segments, rows, keys, queries, limit)| {
        let d = tempfile::tempdir().unwrap();
        let e = Engine::open(options(d.path())).unwrap();
        fill(&e, seed, segments, rows, keys);
        let area = e.spill_area();
        for sql in &queries {
            for parallelism in [1, 3] {
                let want = run(&e, sql, &in_memory(parallelism));
                let got = run(&e, sql, &spilling(store(area), limit * KIB, parallelism));
                let what = format!("{sql} [{parallelism} workers, {limit} KiB]");
                match (got, want) {
                    (Ok(g), Ok(w)) => {
                        prop_assert_eq!(difference(&g.rows, &w.rows), None, "{}", what);
                        count(&compared);
                        if g.stats.spill_bytes > 0 {
                            count(&spilled);
                        }
                    }
                    // One batch of rows may be too large for these limits.
                    (Err(g), Ok(_)) => {
                        prop_assert!(over_limit(&g) && limit < 500, "{what}: {g}");
                        count(&refused);
                    }
                    (Err(g), Err(w)) if parallelism == 1 => {
                        if g.kind() == w.kind() {
                            prop_assert_eq!(g.to_string(), w.to_string(), "{}", what);
                        } else {
                            prop_assert!(over_limit(&g), "{what}: {g}");
                        }
                    }
                    (Err(_), Err(_)) => {}
                    (Ok(_), Err(w)) => {
                        return Err(TestCaseError::fail(format!("{what}: missed {w}")));
                    }
                }
            }
        }
        no_files_left(area, d.path(), "random queries");
        Ok(())
    });
    if let Err(e) = result {
        panic!("{e}");
    }
    let (compared, spilled, refused) = (
        compared.into_inner(),
        spilled.into_inner(),
        refused.into_inner(),
    );
    println!("{compared} results compared, {spilled} of them spilled; {refused} refused");
    assert!(spilled >= 40 && refused < compared, "too little was tested");
}
