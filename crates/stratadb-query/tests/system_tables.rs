//! System tables built for one query (ADR-0067): they run through the
//! ordinary planner and executor, with every switch, budget and page; a
//! tenant sees its own rows; nothing computed from them is cached; and their
//! columns are resolved by table, with errors that name the columns.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use stratadb_common::memory::MemoryTracker;
use stratadb_common::{ErrorKind, Result, TenantId};
use stratadb_query::systable::{int, Rows};
use stratadb_query::{
    execute, execute_page, Catalog, Datum, PageRequest, PartialCache, QueryOptions, QueryOutput,
    ResultCache, StreamSink, Table,
};
use stratadb_schema::{Event, Value};
use stratadb_storage::{Durability, Engine, EngineOptions, RetentionPolicy, Snapshot};

fn t(s: &str) -> TenantId {
    TenantId::new(s).unwrap()
}

const BASE: i64 = 1_795_170_600_000_000_000;

fn batch(tenant: &TenantId, from: i64, n: i64) -> Vec<Event> {
    (from..from + n)
        .map(|i| {
            let mut ev = Event::new(tenant.clone(), BASE + i * 1_000_000, 1);
            ev.service = Some(format!("svc-{}", i % 4));
            ev.body = Some(Value::String(format!("line {i}")));
            ev
        })
        .collect()
}

/// Tenant `a` has segments of 10, 20 and 30 rows and 5 rows in memory,
/// tenant `b` one segment of 7 rows.
fn engine(dir: &std::path::Path) -> Engine {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.wal.durability = Durability::Async;
    o.compaction.min_inputs = 2;
    let e = Engine::open(o).unwrap();
    for k in 1..=3 {
        e.write_batch(&t("a"), batch(&t("a"), k * 100, k * 10))
            .unwrap();
        if k == 2 {
            e.write_batch(&t("b"), batch(&t("b"), 0, 7)).unwrap();
        }
        e.flush().unwrap();
    }
    e.write_batch(&t("a"), batch(&t("a"), 900, 5)).unwrap();
    e
}

fn run<C: Catalog>(c: &C, sql: &str) -> QueryOutput {
    execute(c, sql, &QueryOptions::default()).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn fails<C: Catalog>(c: &C, sql: &str) -> (ErrorKind, String) {
    let e = execute(c, sql, &QueryOptions::default()).expect_err(sql);
    (e.kind(), e.to_string())
}

fn ints(out: &QueryOutput) -> Vec<Vec<i64>> {
    let int = |d: &Datum| match d {
        Some(Value::Int(i)) => *i,
        other => panic!("{other:?}"),
    };
    out.rows
        .iter()
        .map(|r| r.iter().map(int).collect())
        .collect()
}

/// `system.metrics` with `n` samples, whose values change with every
/// snapshot; the other tables are missing.
struct Samples {
    tenant: TenantId,
    n: u64,
    taken: AtomicU64,
}

impl Samples {
    fn new(n: u64) -> Self {
        Samples {
            tenant: t("a"),
            n,
            taken: AtomicU64::new(0),
        }
    }

    fn taken(&self) -> u64 {
        self.taken.load(Ordering::Relaxed)
    }
}

impl Catalog for Samples {
    fn tenant(&self) -> &TenantId {
        &self.tenant
    }

    fn snapshot(&self, table: Table) -> Result<Cow<'_, Snapshot>> {
        assert_eq!(table, Table::Metrics);
        let k = self.taken.fetch_add(1, Ordering::Relaxed);
        let rows = (0..self.n)
            .map(|i| {
                vec![
                    format!("m{}", i % 7).into(),
                    if i % 3 == 0 {
                        Value::Null
                    } else {
                        format!("k=\"{i}\"").into()
                    },
                    Value::Float((i * 1_000 + k) as f64),
                ]
            })
            .collect();
        Rows::snapshot(&self.tenant, table, rows).map(Cow::Owned)
    }
}

#[test]
fn parts_are_the_segments_of_the_tenant() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let a = e.snapshot(&t("a"));
    let out = run(
        &a,
        "SELECT id, rows, bytes, min_seq, max_seq, format_version FROM system.parts",
    );
    let expected: Vec<Vec<i64>> = a
        .segments()
        .iter()
        .map(|s| {
            let s = &s.entry;
            vec![
                s.id as i64,
                s.row_count as i64,
                s.file_bytes as i64,
                s.min_seq as i64,
                s.max_seq as i64,
                i64::from(s.segment_format_version),
            ]
        })
        .collect();
    assert_eq!(ints(&out), expected);
    assert_eq!(expected.len(), 3);

    let one = run(
        &a,
        "SELECT min_event_time, max_event_time, encrypted, indexes, table_name FROM system.parts \
         WHERE rows = 20",
    );
    let indexes = "bloom,ngram,stats,sketch";
    assert_eq!(
        one.rows,
        vec![vec![
            Some(Value::Timestamp(BASE + 200 * 1_000_000)),
            Some(Value::Timestamp(BASE + 219 * 1_000_000)),
            Some(Value::Bool(false)),
            Some(indexes.into()),
            Some("logs".into()),
        ]]
    );

    // Aggregates, filters on typed columns, expressions, ORDER BY and LIMIT.
    assert_eq!(
        ints(&run(
            &a,
            "SELECT count(*), sum(rows), max(rows) FROM system.parts"
        )),
        [[3, 60, 30]]
    );
    assert_eq!(
        ints(&run(
            &a,
            "SELECT rows FROM system.parts ORDER BY rows DESC LIMIT 2"
        )),
        [[30], [20]]
    );
    assert_eq!(
        ints(&run(
            &a,
            "SELECT rows AS n FROM system.parts WHERE NOT encrypted = TRUE \
             AND max_event_time < TIMESTAMP '2030-01-01T00:00:00Z' AND rows IN (10, 30) \
             AND table_name LIKE 'lo%' ORDER BY n"
        )),
        [[10], [30]]
    );
    assert_eq!(
        ints(&run(
            &a,
            "SELECT count(*) FROM system.parts \
             GROUP BY time_bucket(INTERVAL '1 day', min_event_time)"
        )),
        [[3]]
    );

    // Another tenant has other segments, and one without data none.
    let b = e.snapshot(&t("b"));
    assert_eq!(ints(&run(&b, "SELECT rows FROM system.parts")), [[7]]);
    let c = e.snapshot(&t("c"));
    assert!(run(&c, "SELECT * FROM system.parts").rows.is_empty());
    assert_eq!(ints(&run(&c, "SELECT count(*) FROM system.parts")), [[0]]);
}

#[test]
fn build_info_and_columns_need_no_data() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let c = e.snapshot(&t("c"));
    let out = run(
        &c,
        "SELECT version, segment_formats_read, segment_formats_written, wal_formats_read, \
         wal_formats_written, features FROM system.build_info",
    );
    let text: Vec<&str> = out.rows[0]
        .iter()
        .map(|v| v.as_ref().unwrap().as_str().unwrap())
        .collect();
    assert_eq!(
        text[..5],
        [env!("CARGO_PKG_VERSION"), "1,2,3", "3", "1,2,3", "2,3"]
    );
    assert!(text[5].contains("encryption_at_rest"));
    assert_eq!(out.rows.len(), 1);

    // Every table describes itself, and its columns can be selected.
    let all = run(
        &c,
        "SELECT table_name, position, name, type FROM system.columns",
    );
    let documented: usize = Table::ALL.iter().map(|t| t.columns().len()).sum();
    assert_eq!(all.rows.len(), documented);
    for table in [Table::Logs, Table::BuildInfo, Table::Parts, Table::Columns] {
        let names = run(
            &c,
            &format!(
                "SELECT name FROM system.columns WHERE table_name = '{}' ORDER BY position",
                table.name()
            ),
        );
        let names: Vec<String> = names
            .rows
            .iter()
            .map(|r| r[0].as_ref().unwrap().as_str().unwrap().to_owned())
            .collect();
        let sql = format!("SELECT {} FROM {}", names.join(", "), table.name());
        assert_eq!(run(&c, &sql).columns, names);
        if table != Table::Logs {
            let star = run(&c, &format!("SELECT * FROM {}", table.name()));
            assert_eq!(star.columns, names);
        }
    }
    for table in Table::ALL {
        for col in table.columns() {
            assert!(!col.doc.is_empty(), "{}.{}", table.name(), col.name);
        }
        assert!(!table.doc().is_empty());
    }
}

/// docs/query-language/system-tables.md says what `system.columns` says.
#[test]
fn the_documentation_lists_every_column() {
    let page = include_str!("../../../docs/query-language/system-tables.md");
    for table in Table::ALL.into_iter().filter(|t| t.is_built()) {
        let (_, section) = page
            .split_once(&format!("\n## `{}`\n", table.name()))
            .unwrap_or_else(|| panic!("{} is not documented", table.name()));
        let documented: Vec<&str> = section
            .lines()
            .take_while(|l| !l.starts_with("## "))
            .filter(|l| l.starts_with("| `"))
            .collect();
        let expected: Vec<String> = table
            .columns()
            .iter()
            .map(|c| format!("| `{}` | {} | {} |", c.name, c.ty.name(), c.doc))
            .collect();
        assert_eq!(documented, expected, "{}", table.name());
    }
}

#[test]
fn a_snapshot_alone_says_what_needs_a_server() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let a = e.snapshot(&t("a"));
    for table in ["query_log", "snapshots", "workload_stats", "metrics"] {
        let (kind, text) = fails(&a, &format!("SELECT count(*) FROM system.{table}"));
        assert_eq!(kind, ErrorKind::Unsupported);
        assert!(
            text.contains(&format!("system.{table} needs a running server")),
            "{text}"
        );
    }
}

#[test]
fn names_are_resolved_in_the_table_of_the_query() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let a = e.snapshot(&t("a"));
    // Any case, quoted, qualified by nothing.
    let out = run(
        &a,
        "select ROWS, \"id\" from SYSTEM.Parts order by Id limit 1",
    );
    assert_eq!(out.columns, ["rows", "id"]);
    assert_eq!(ints(&out)[0][0], 10);

    for (sql, part) in [
        (
            "SELECT size FROM system.parts",
            "at offset 7 (line 1, column 8): unknown column `size` in system.parts; its columns \
             are table_name, id, rows",
        ),
        (
            "SELECT rwos FROM system.parts",
            "unknown column `rwos` in system.parts; did you mean `rows`?",
        ),
        (
            "SELECT id FROM system.parts WHERE event_time > TIMESTAMP '2026-01-01T00:00:00Z'",
            "unknown column `event_time` in system.parts",
        ),
        (
            "SELECT attributes['x'] FROM system.columns",
            "unknown column `attributes` in system.columns",
        ),
        (
            "SELECT id FROM system.parts ORDER BY nothing",
            "unknown column or alias `nothing` in system.parts; its columns are table_name, id",
        ),
        (
            "SELECT rows FROM logs",
            "unknown column `rows`; attribute fields",
        ),
        (
            "SELECT id FROM system.part",
            "at offset 15 (line 1, column 16): unknown table `system.part`; the tables are \
             `logs`, `system.query_log`, `system.build_info`, `system.parts`, \
             `system.snapshots`, `system.workload_stats`, `system.metrics` and \
             `system.columns`; did you mean `system.parts`?",
        ),
        (
            "SELECT id FROM parts",
            "`system.columns`; did you mean `system.parts`?",
        ),
        (
            "SELECT id FROM system.parts WHERE rows = 'many'",
            "type mismatch: `rows` cannot be compared with string",
        ),
        (
            "SELECT id FROM system.parts WHERE encrypted = 1",
            "type mismatch: `encrypted` cannot be compared with int",
        ),
        (
            "SELECT id FROM system.parts WHERE min_event_time > '2026-01-01'",
            "type mismatch: `min_event_time` cannot be compared with string (use TIMESTAMP",
        ),
        (
            "SELECT id FROM system.parts WHERE rows LIKE '1%'",
            "LIKE requires a text column, `rows` is not",
        ),
        (
            "SELECT id, count(*) FROM system.parts",
            "`id` must appear in GROUP BY",
        ),
    ] {
        let (kind, text) = fails(&a, sql);
        assert_eq!(kind, ErrorKind::InvalidInput, "{sql}: {text}");
        assert!(text.contains(part), "{sql}: {text}");
    }
    // They cannot be written: the language has no such statement.
    for sql in [
        "INSERT INTO system.parts VALUES (1)",
        "DELETE FROM system.parts",
        "UPDATE system.parts SET rows = 1",
    ] {
        assert_eq!(fails(&a, sql).0, ErrorKind::InvalidInput);
    }
}

/// Aliases, positions, `BETWEEN`, `DISTINCT` and `HAVING` (ADR-0074) and the
/// aggregates of ADR-0064 and ADR-0065: a name is a column of the table in
/// `FROM` or else an alias, also when it is a column of another table.
#[test]
fn names_in_group_by_and_having_are_those_of_the_table() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let a = e.snapshot(&t("a"));
    let logs = || Some(Value::from("logs"));
    let n = |i: i64| Some(Value::Int(i));
    let no = || Some(Value::Bool(false));
    let top = |value: &str, count: i64| {
        let fields = [
            ("value", value.into()),
            ("count", Value::Int(count)),
            ("error", Value::Int(0)),
        ];
        let map = fields.map(|(k, v)| (k.to_owned(), v)).into_iter().collect();
        Some(Value::List(vec![Value::Map(map)]))
    };
    for (sql, rows) in [
        (
            "SELECT table_name AS t, count(DISTINCT rows) AS n FROM system.parts GROUP BY t \
             HAVING n BETWEEN 2 AND 3",
            vec![vec![logs(), n(3)]],
        ),
        (
            "SELECT encrypted AS e, sum(rows) FROM system.parts WHERE rows BETWEEN 15 AND 30 \
             GROUP BY 1 HAVING max(rows) = 30 AND e = FALSE",
            vec![vec![no(), n(50)]],
        ),
        (
            "SELECT DISTINCT table_name, encrypted FROM system.parts ORDER BY encrypted",
            vec![vec![logs(), no()]],
        ),
        (
            "SELECT approx_top_k(type, 1) FROM system.columns WHERE table_name = 'system.metrics'",
            vec![vec![top("string", 2)]],
        ),
        // `service`, `body` and `resource` mean nothing special here.
        (
            "SELECT table_name AS service, count(*) AS body FROM system.parts GROUP BY service \
             HAVING body > 1 ORDER BY service",
            vec![vec![logs(), n(3)]],
        ),
        (
            "SELECT table_name AS resource, max(rows) AS attributes FROM system.parts \
             GROUP BY resource HAVING attributes > 1 ORDER BY resource, attributes",
            vec![vec![logs(), n(30)]],
        ),
        // Nor do `rows` and `id` in `logs`.
        (
            "SELECT service AS rows, count(*) AS id FROM logs GROUP BY rows HAVING id > 16 \
             ORDER BY rows",
            vec![
                vec![Some("svc-0".into()), n(18)],
                vec![Some("svc-1".into()), n(17)],
            ],
        ),
        (
            "SELECT rows AS from FROM system.parts ORDER BY rows LIMIT 1",
            vec![vec![n(10)]],
        ),
    ] {
        assert_eq!(run(&a, sql).rows, rows, "{sql}");
    }
    for (sql, part) in [
        // A column wins over an alias.
        (
            "SELECT id AS rows, count(*) FROM system.parts GROUP BY rows",
            "`id` must appear in GROUP BY",
        ),
        (
            "SELECT count(*) AS n FROM system.parts HAVING sise > 1",
            "unknown column or alias `sise` in system.parts; its columns are table_name",
        ),
        (
            "SELECT count(*) AS total FROM system.parts HAVING totl > 1",
            "unknown column or alias `totl` in system.parts; did you mean `total`?",
        ),
        (
            "SELECT encrypted, count(*) FROM system.parts GROUP BY 1 HAVING encrypted > 1",
            "type mismatch: `encrypted` cannot be compared with int",
        ),
        (
            "SELECT count(*) FROM system.parts HAVING max(min_event_time) > 1",
            "type mismatch: `max(min_event_time)` cannot be compared with int (use TIMESTAMP",
        ),
        (
            "SELECT count(*) FROM system.parts HAVING rows > 1",
            "`rows` must appear in GROUP BY",
        ),
        (
            "SELECT rows FROM system.parts GROUP BY 2",
            "GROUP BY position 2 is out of range",
        ),
    ] {
        let (kind, text) = fails(&a, sql);
        assert_eq!(kind, ErrorKind::InvalidInput, "{sql}: {text}");
        assert!(text.contains(part), "{sql}: {text}");
    }
}

/// The rows of a built table are in memory for as long as the query runs: what
/// it may hold besides, before it continues on disk (ADR-0066), is less.
#[test]
fn a_query_over_a_large_table_can_continue_on_disk() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let c = Samples::new(20_000);
    let mut spilled = 0;
    for sql in [
        "SELECT labels, count(*) AS n, count(DISTINCT name) AS d FROM system.metrics \
         GROUP BY labels HAVING n >= 1 ORDER BY labels DESC LIMIT 40",
        "SELECT DISTINCT labels, name FROM system.metrics ORDER BY 1 LIMIT 40",
        "SELECT labels, name FROM system.metrics ORDER BY labels, name",
    ] {
        let want = run(&c, sql).rows;
        for mib in [8, 9, 12, 64] {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&sent);
            let o = QueryOptions {
                max_memory_bytes: mib << 20,
                spill: Some(e.spill_area().query(1 << 40, 1 << 41)),
                stream: Some(StreamSink::new(move |rows| {
                    sink.lock().unwrap().extend(rows);
                    Ok(())
                })),
                ..QueryOptions::default()
            };
            let out = execute(&c, sql, &o).unwrap_or_else(|e| panic!("{sql} [{mib} MiB]: {e}"));
            let mut rows = std::mem::take(&mut *sent.lock().unwrap());
            rows.extend(out.rows);
            assert_eq!(rows, want, "{sql} [{mib} MiB]");
            assert!(mib < 64 || out.stats.spill_bytes == 0, "{sql}");
            spilled += usize::from(out.stats.spill_bytes > 0);
        }
    }
    assert!(spilled >= 3, "{spilled}");
    assert_eq!(e.spill_area().stats().files_open, 0);
}

#[test]
fn explain_names_the_table_and_its_columns() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let a = e.snapshot(&t("a"));
    let sql = "SELECT id FROM system.parts WHERE rows > 10 ORDER BY bytes DESC LIMIT 5";
    let plan = run(&a, &format!("EXPLAIN {sql}")).explain.unwrap();
    for part in [
        "Sort: bytes DESC (top-k)",
        "Project: id",
        "Filter: rows > 10",
        "Scan: system.parts",
        "columns read: [bytes, id, rows]",
        "read in stages: [rows] (filter), then for the rows left [bytes] (top-k), \
         then for the rows left [id]\n",
    ] {
        assert!(plan.contains(part), "{part}: {plan}");
    }
    let done = run(&a, &format!("EXPLAIN ANALYZE {sql}")).explain.unwrap();
    assert!(done.contains("system.parts"), "{done}");
    let logs = run(&a, "EXPLAIN SELECT service FROM logs").explain.unwrap();
    assert!(logs.contains("Scan: logs") && logs.contains("[service]"));
}

/// Every switch of the executor gives the same rows.
#[test]
fn switches_do_not_change_results() {
    let c = Samples::new(5_000);
    let off = |f: fn(&mut QueryOptions)| {
        let mut o = QueryOptions::default();
        f(&mut o);
        o
    };
    let variants = [
        off(|_| {}),
        off(|o| o.enable_pruning = false),
        off(|o| o.enable_vectorized = false),
        off(|o| o.enable_map_projection = false),
        off(|o| o.enable_metadata_aggregates = false),
        off(|o| o.enable_dense_groups = false),
        off(|o| o.enable_normalized_sort = false),
        off(|o| o.enable_topk_bound = false),
        off(|o| o.enable_ordered_scan = false),
        off(|o| o.enable_estimates = false),
        off(|o| o.enable_arg_refs = false),
        off(|o| o.enable_group_presize = false),
        off(|o| o.enable_late_materialization = false),
        off(|o| o.enable_text_columns = false),
        off(|o| o.parallelism = 1),
    ];
    // (query, rows expected); values are compared without the part that
    // changes from snapshot to snapshot, by never selecting them.
    for (sql, n) in [
        ("SELECT name, labels FROM system.metrics", 5_000),
        ("SELECT * FROM system.metrics WHERE name = 'nothing'", 0),
        (
            "SELECT name, labels FROM system.metrics WHERE value >= 4990000 ORDER BY value DESC",
            10,
        ),
        (
            "SELECT name, count(*), count(labels), approx_count_distinct(labels) \
             FROM system.metrics GROUP BY name ORDER BY name",
            7,
        ),
        (
            "SELECT labels, name FROM system.metrics WHERE labels LIKE '%99\"' \
             AND name IN ('m1', 'm2') ORDER BY labels DESC, name LIMIT 5",
            5,
        ),
        ("SELECT count(*) FROM system.metrics", 1),
        (
            "SELECT count(*) FROM system.metrics WHERE labels IS NULL",
            1,
        ),
        (
            "SELECT name FROM system.metrics WHERE labels IS NULL LIMIT 3",
            3,
        ),
        ("SELECT labels FROM system.metrics ORDER BY 1 LIMIT 4", 4),
    ] {
        let expected = run(&c, sql).rows;
        assert_eq!(expected.len(), n, "{sql}");
        for (i, o) in variants.iter().enumerate() {
            let got = execute(&c, sql, o).unwrap();
            assert_eq!(got.rows, expected, "variant {i}: {sql}");
            assert_eq!(got.stats.table, "system.metrics");
        }
    }
    // A missing label is a present null.
    let nulls = run(
        &c,
        "SELECT count(*) FROM system.metrics WHERE labels IS NULL",
    );
    assert_eq!(ints(&nulls), [[1_667]]);
    let missing = run(
        &c,
        "SELECT count(*) FROM system.metrics WHERE labels IS MISSING",
    );
    assert_eq!(ints(&missing), [[0]]);
}

/// The view is taken once for a query, never reused by the next one, and
/// no cache keeps anything computed from it.
#[test]
fn each_query_reads_a_new_view_and_caches_keep_none() {
    let c = Samples::new(100);
    let results = Arc::new(ResultCache::new(1 << 20, None));
    let partials = Arc::new(PartialCache::new(1 << 20, None));
    let o = QueryOptions {
        result_cache: Some(Arc::clone(&results)),
        result_cache_ttl: Some(Duration::from_secs(3600)),
        partial_cache: Some(Arc::clone(&partials)),
        ..QueryOptions::default()
    };
    for (i, sql) in [
        "SELECT min(value) FROM system.metrics",
        "SELECT min(value) FROM system.metrics",
        "SELECT min(value) FROM system.metrics WHERE name = 'm0' GROUP BY name",
        "SELECT value FROM system.metrics ORDER BY value LIMIT 1",
        "SELECT value FROM system.metrics ORDER BY value LIMIT 1",
        "SELECT min(value) AS v FROM system.metrics HAVING v BETWEEN 0 AND 100",
        "SELECT min(value) AS v FROM system.metrics HAVING v BETWEEN 0 AND 100",
        "SELECT DISTINCT value FROM system.metrics ORDER BY 1 LIMIT 1",
        "SELECT DISTINCT value FROM system.metrics ORDER BY 1 LIMIT 1",
    ]
    .into_iter()
    .enumerate()
    {
        let out = execute(&c, sql, &o).unwrap();
        assert_eq!(out.rows, [[Some(Value::Float(i as f64))]], "{sql}");
        assert!(!out.stats.result_from_cache);
        assert_eq!(out.stats.partials_from_cache, 0);
        assert_eq!(c.taken(), i as u64 + 1);
    }
    assert_eq!(
        (results.stats().insertions, results.stats().entries),
        (0, 0)
    );
    assert_eq!(
        (partials.stats().insertions, partials.stats().entries),
        (0, 0)
    );
    // The estimate before admission does not build the rows a second time.
    let q = stratadb_query::parse("SELECT value FROM system.metrics", &o)
        .unwrap()
        .plan()
        .unwrap();
    assert_eq!(q.estimate(&c).unwrap(), Default::default());
    assert_eq!(c.taken(), 9);
}

#[test]
fn limits_hold() {
    let c = Samples::new(20_000);
    let sql = "SELECT * FROM system.metrics";
    let fail = |o: QueryOptions| execute(&c, sql, &o).unwrap_err();

    let e = fail(QueryOptions {
        max_rows_scanned: 1_000,
        ..QueryOptions::default()
    });
    assert_eq!(e.kind(), ErrorKind::ResourceExhausted, "{e}");
    let e = fail(QueryOptions {
        max_result_rows: 1_000,
        ..QueryOptions::default()
    });
    assert!(e.to_string().contains("more than 1000 rows"), "{e}");
    let e = fail(QueryOptions {
        timeout: Duration::ZERO,
        ..QueryOptions::default()
    });
    assert_eq!(e.kind(), ErrorKind::Timeout, "{e}");

    // The rows themselves count against the query and its parents, even
    // when the query reads none of their columns, and are given back.
    let pool = MemoryTracker::root("query", 1 << 20);
    let small = QueryOptions {
        memory: Some(Arc::clone(&pool)),
        ..QueryOptions::default()
    };
    let e = execute(&c, "SELECT count(*) FROM system.metrics", &small).unwrap_err();
    assert!(e.to_string().contains("MEMORY_LIMIT_EXCEEDED"), "{e}");
    assert_eq!(pool.used(), 0);
    let pool = MemoryTracker::root("query", 64 << 20);
    let enough = QueryOptions {
        memory: Some(Arc::clone(&pool)),
        ..QueryOptions::default()
    };
    execute(&c, "SELECT count(*) FROM system.metrics", &enough).unwrap();
    assert!(pool.peak() >= 20_000 * 3 * 24, "{}", pool.peak());
    assert_eq!(pool.used(), 0);
}

#[test]
fn rows_stream_and_paginate() {
    let c = Samples::new(10_000);
    let sql = "SELECT name, labels FROM system.metrics";
    let expected = run(&c, sql).rows;
    let got = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&got);
    let mut out = execute(
        &c,
        sql,
        &QueryOptions {
            stream: Some(StreamSink::new(move |rows| {
                sink.lock().unwrap().extend(rows);
                Ok(())
            })),
            ..QueryOptions::default()
        },
    )
    .unwrap();
    let mut streamed = std::mem::take(&mut *got.lock().unwrap());
    streamed.append(&mut out.rows);
    assert_eq!(streamed, expected);

    let pages = |c: &dyn Fn(&PageRequest) -> stratadb_query::Page| {
        let (mut rows, mut cursor) = (Vec::new(), None);
        loop {
            let p = c(&PageRequest {
                page_size: 999,
                cursor,
            });
            rows.extend(p.output.rows);
            cursor = p.next_cursor;
            if cursor.is_none() {
                return rows;
            }
        }
    };
    let o = QueryOptions::default();
    assert_eq!(pages(&|r| execute_page(&c, sql, &o, r).unwrap()), expected);
    let sorted = "SELECT name, labels FROM system.metrics ORDER BY name DESC, labels";
    assert_eq!(
        pages(&|r| execute_page(&c, sorted, &o, r).unwrap()),
        run(&c, sorted).rows
    );
}

/// A page follows the last one by segment id, so segments removed or added
/// between two pages neither shift nor repeat the others.
#[test]
fn pages_of_parts_do_not_shift() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let sql = "SELECT id, rows FROM system.parts";
    let page = |cursor| {
        execute_page(
            &e.snapshot(&t("a")),
            sql,
            &QueryOptions::default(),
            &PageRequest {
                page_size: 2,
                cursor,
            },
        )
        .unwrap()
    };
    let first = page(None);
    assert_eq!(first.output.rows.len(), 2);
    // The first segment goes, a fourth comes.
    let hour = 3_600_000;
    let policy = RetentionPolicy {
        max_age_ms: hour,
        hold: false,
    };
    e.set_retention(&t("a"), Some(policy)).unwrap();
    e.enforce_retention(BASE / 1_000_000 + 150 + hour).unwrap();
    assert_eq!(e.snapshot(&t("a")).segments().len(), 2);
    e.flush().unwrap();
    let second = page(first.next_cursor);
    assert_eq!(ints(&second.output)[0][1], 30);
    assert_eq!(second.output.rows.len(), 1, "a new segment is not on it");
    assert!(second.next_cursor.is_none());
}

struct Wrong(TenantId, Snapshot);

impl Catalog for Wrong {
    fn tenant(&self) -> &TenantId {
        &self.0
    }

    fn snapshot(&self, _: Table) -> Result<Cow<'_, Snapshot>> {
        Ok(Cow::Borrowed(&self.1))
    }
}

#[test]
fn rows_of_another_tenant_are_refused() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path());
    let a = e.snapshot(&t("a"));
    let parts = Catalog::snapshot(&a, Table::Parts).unwrap().into_owned();
    let (kind, text) = fails(&Wrong(t("b"), parts.clone()), "SELECT id FROM system.parts");
    assert_eq!(kind, ErrorKind::Internal);
    assert!(text.contains("another tenant"), "{text}");
    // Neither can parts be made from another tenant's snapshot.
    let err = stratadb_query::systable::parts(&t("b"), &[(Table::Logs, &a)]).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Internal);
    // The source checks once more by itself.
    let none = std::collections::BTreeSet::new();
    let req = stratadb_storage::ColumnRequest {
        columns: &[],
        attr_keys: &none,
        whole_attributes: false,
        resource_keys: &none,
        whole_resource: false,
        raw_attr_keys: &none,
        raw_resource_keys: &none,
        projection: true,
    };
    let source = &parts.sources()[0];
    assert!(source.read(&t("a"), &req).is_ok());
    assert!(source.read(&t("b"), &req).is_err());
}

#[test]
fn rows_must_fit_the_columns() {
    let bad = |row: Vec<Value>| Rows::snapshot(&t("a"), Table::Metrics, vec![row]).unwrap_err();
    assert_eq!(bad(vec!["m".into()]).kind(), ErrorKind::Internal);
    let e = bad(vec!["m".into(), int(1), Value::Float(1.0)]);
    assert!(e.to_string().contains("labels"), "{e}");
    assert_eq!(int(u64::MAX), Value::UInt(u64::MAX));
    // Two views are never taken for the same data.
    let rows = || Rows::snapshot(&t("a"), Table::Metrics, Vec::new()).unwrap();
    let one = rows();
    assert_ne!(one.identity(), rows().identity());
    assert_ne!(one.identity(), one.identity());
}
