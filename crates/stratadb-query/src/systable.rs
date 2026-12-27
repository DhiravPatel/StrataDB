//! The tables a query can name, their columns, and the read-only `system.*`
//! tables that are not stored but built for one query (spec §17, ADR-0067).
//!
//! `logs` and `system.query_log` hold events and have the event columns. A
//! built table has columns of its own ([`Table::columns`]): the parser
//! resolves a name to [`ColumnRef::Field`], and the executor reads it like an
//! attribute key, from [`Rows`], a [`ScanSource`] over typed columns in
//! memory. Whoever holds the data (a server, a [`Snapshot`]) makes the rows;
//! everything after that is the ordinary planner and executor.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use stratadb_common::{Error, Result, TenantId};
use stratadb_schema::column::{ColumnData, ColumnId, Scope};
use stratadb_schema::Value;
use stratadb_storage::scan::{ColumnBatch, ColumnRequest, Pruned, Pruning, ScanSource};
use stratadb_storage::Snapshot;

use crate::ast::{ColumnRef, Table};

/// The type of a column's values. Any column can also be `NULL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ColumnType {
    Bool,
    Int,
    Float,
    String,
    Timestamp,
    /// Any value (`body`).
    Value,
    /// Keys to values, read as `column['key']`.
    Map,
}

impl ColumnType {
    pub fn name(self) -> &'static str {
        match self {
            ColumnType::Bool => "bool",
            ColumnType::Int => "int",
            ColumnType::Float => "float",
            ColumnType::String => "string",
            ColumnType::Timestamp => "timestamp",
            ColumnType::Value => "value",
            ColumnType::Map => "map",
        }
    }

    fn holds(self, v: &Value) -> bool {
        matches!(
            (self, v),
            (_, Value::Null)
                | (ColumnType::Value, _)
                | (ColumnType::Bool, Value::Bool(_))
                | (ColumnType::Int, Value::Int(_) | Value::UInt(_))
                | (ColumnType::Float, Value::Float(_))
                | (ColumnType::String, Value::String(_))
                | (ColumnType::Timestamp, Value::Timestamp(_))
                | (ColumnType::Map, Value::Map(_))
        )
    }
}

/// A documented column of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Column {
    pub name: &'static str,
    pub ty: ColumnType,
    pub doc: &'static str,
}

const fn c(name: &'static str, ty: ColumnType, doc: &'static str) -> Column {
    Column { name, ty, doc }
}

use ColumnType::{Bool, Float, Int, Map, String as Text, Timestamp};

const EVENT: &[Column] = &[
    c("event_time", Timestamp, "Event time (ns, UTC)"),
    c(
        "ingest_time",
        Timestamp,
        "When the server accepted the event",
    ),
    c("service", Text, "Emitting service (or missing)"),
    c(
        "severity",
        Text,
        "UNSPECIFIED, TRACE, DEBUG, INFO, WARN, ERROR or FATAL",
    ),
    c("severity_number", Int, "0, 1, 5, 9, 13, 17 or 21"),
    c("severity_text", Text, "Original severity text"),
    c(
        "body",
        ColumnType::Value,
        "Message body: any value or missing",
    ),
    c("trace_id", Text, "Trace id (hex)"),
    c("span_id", Text, "Span id (hex)"),
    c("event_id", Text, "Event id"),
    c("schema_version", Int, "Event schema version"),
    c("tenant_id", Text, "Constant: the caller's tenant"),
    c("attributes", Map, "attributes['key'] selects one value"),
    c(
        "resource_attributes",
        Map,
        "resource_attributes['key'] selects one value",
    ),
];

const BUILD_INFO: &[Column] = &[
    c("version", Text, "Version of the program"),
    c(
        "git_commit",
        Text,
        "Commit it was built from; NULL when the build was not told",
    ),
    c("wal_formats_read", Text, "WAL format versions it reads"),
    c(
        "wal_formats_written",
        Text,
        "WAL format versions it can write ([storage] wal_format_version)",
    ),
    c(
        "segment_formats_read",
        Text,
        "Segment format versions it reads",
    ),
    c(
        "segment_formats_written",
        Text,
        "Segment format version it writes",
    ),
    c(
        "manifest_formats_read",
        Text,
        "Manifest format versions it reads",
    ),
    c(
        "manifest_formats_written",
        Text,
        "Manifest format version it writes",
    ),
    c(
        "event_encoding",
        Int,
        "Version of the event encoding in WAL records",
    ),
    c(
        "features",
        Text,
        "Storage features of this build, separated by commas",
    ),
];

const PARTS: &[Column] = &[
    c(
        "table_name",
        Text,
        "Table the segment belongs to: logs or system.query_log",
    ),
    c("id", Int, "Segment id, unique in its table"),
    c("rows", Int, "Rows in the segment"),
    c("bytes", Int, "Size of the segment file"),
    c("min_event_time", Timestamp, "Oldest event time in it"),
    c("max_event_time", Timestamp, "Newest event time in it"),
    c("min_seq", Int, "Smallest commit sequence number in it"),
    c("max_seq", Int, "Largest commit sequence number in it"),
    c("format_version", Int, "Segment format version of the file"),
    c(
        "indexes",
        Text,
        "Kinds of index in the file, separated by commas: bloom, ngram, stats, sketch",
    ),
    c("encrypted", Bool, "Whether the file is encrypted at rest"),
    c("created_at", Timestamp, "When the file was written"),
];

const SNAPSHOTS: &[Column] = &[
    c(
        "table_name",
        Text,
        "Table the snapshot reads: logs or system.query_log",
    ),
    c("id", Int, "Snapshot id, unique in its table"),
    c(
        "own",
        Bool,
        "Whether it belongs to the caller's tenant; the tenant and the holder are only given then",
    ),
    c("tenant", Text, "The caller's tenant, or NULL"),
    c("holder", Text, "What holds it, such as query:<query_id>"),
    c("created_at", Timestamp, "When it was taken"),
    c("age_ms", Int, "Its age in milliseconds"),
    c("segments", Int, "Segments it can see"),
    c(
        "obsolete_segments_pinned",
        Int,
        "Replaced segments it keeps on disk",
    ),
    c("obsolete_bytes_pinned", Int, "Bytes of these segments"),
];

const WORKLOAD_STATS: &[Column] = &[
    c(
        "class",
        Text,
        "Workload class: interactive, normal or batch",
    ),
    c(
        "slots",
        Int,
        "Queries of the class that may run at once now",
    ),
    c(
        "configured_slots",
        Int,
        "Slots before the controller's adjustment",
    ),
    c("running", Int, "Queries running"),
    c("queued", Int, "Queries waiting for a slot"),
    c("arrivals_total", Int, "Queries that arrived since start"),
    c("admitted_total", Int, "Queries that got a slot"),
    c(
        "rejected_queue_full_total",
        Int,
        "Queries refused because the queue was full",
    ),
    c(
        "rejected_overloaded_total",
        Int,
        "Queries refused because the server was overloaded",
    ),
    c(
        "queue_timeouts_total",
        Int,
        "Queries that waited too long in the queue",
    ),
    c(
        "cancelled_queued_total",
        Int,
        "Queries cancelled while they waited",
    ),
    c(
        "demoted_total",
        Int,
        "Queries moved to a lower class while they ran",
    ),
    c(
        "arrival_rate",
        Float,
        "Arrivals per second in the last interval",
    ),
    c("mean_service_ms", Float, "Mean run time in milliseconds"),
    c("utilization", Float, "arrival_rate x mean run time / slots"),
    c(
        "queue_wait_p99_ms",
        Float,
        "99th percentile of the wait for a slot; NULL without data",
    ),
    c("cpu_seconds_total", Float, "CPU time of its queries"),
    c(
        "server_max_concurrent_queries",
        Int,
        "Slots of the server; the server_ columns are the same in every row",
    ),
    c("server_running", Int, "Queries running, all classes"),
    c("server_queued", Int, "Queries waiting, all classes"),
    c("server_queue_max", Int, "Queries that may wait at once"),
    c(
        "server_cpu_utilization",
        Float,
        "CPU use of the process, 0 to 1",
    ),
    c(
        "server_cpu_throttled_intervals_total",
        Int,
        "Intervals in which the CPU quota throttled the process",
    ),
    c(
        "server_batch_adjustments_total",
        Int,
        "Times the controller changed the batch slots",
    ),
    c(
        "server_pressure_cpu_some_avg10",
        Float,
        "CPU pressure of the host (PSI); NULL where it is not known",
    ),
    c(
        "server_pressure_memory_full_avg10",
        Float,
        "Memory pressure of the host (PSI); NULL where it is not known",
    ),
];

const METRICS: &[Column] = &[
    c(
        "name",
        Text,
        "Name of the metric, as in GET /api/v1/metrics",
    ),
    c(
        "labels",
        Text,
        "Its labels as they are written there, such as class=\"normal\"; empty without labels",
    ),
    c("value", Float, "Value now"),
];

const COLUMNS: &[Column] = &[
    c("table_name", Text, "Table the column belongs to"),
    c("position", Int, "Place of the column in the table, from 1"),
    c("name", Text, "Name of the column"),
    c(
        "type",
        Text,
        "bool, int, float, string, timestamp, value (any) or map",
    ),
    c("description", Text, "What it holds"),
];

impl Table {
    pub const ALL: [Table; 8] = [
        Table::Logs,
        Table::QueryLog,
        Table::BuildInfo,
        Table::Parts,
        Table::Snapshots,
        Table::WorkloadStats,
        Table::Metrics,
        Table::Columns,
    ];

    /// The table called `system.<name>` (lower case).
    pub fn system(name: &str) -> Option<Table> {
        Table::ALL
            .into_iter()
            .find(|t| t.name().strip_prefix("system.") == Some(name))
    }

    /// Whether its rows are built for each query instead of being read from
    /// storage. They change without a write, so nothing computed from them
    /// may be cached.
    pub fn is_built(self) -> bool {
        !matches!(self, Table::Logs | Table::QueryLog)
    }

    pub fn columns(self) -> &'static [Column] {
        match self {
            Table::Logs | Table::QueryLog => EVENT,
            Table::BuildInfo => BUILD_INFO,
            Table::Parts => PARTS,
            Table::Snapshots => SNAPSHOTS,
            Table::WorkloadStats => WORKLOAD_STATS,
            Table::Metrics => METRICS,
            Table::Columns => COLUMNS,
        }
    }

    /// One sentence on what the table holds.
    pub fn doc(self) -> &'static str {
        match self {
            Table::Logs => "The tenant's events",
            Table::QueryLog => "One row for each query the tenant ran",
            Table::BuildInfo => "One row on the running program and the formats it knows",
            Table::Parts => "One row for each segment file of the tenant",
            Table::Snapshots => "One row for each open snapshot of the server",
            Table::WorkloadStats => "One row for each workload class of the server",
            Table::Metrics => "One row for each sample of the server's metrics",
            Table::Columns => "One row for each column of every table",
        }
    }

    /// The column `name` of this table.
    pub(crate) fn column(self, name: &str) -> Option<ColumnRef> {
        if !self.is_built() {
            return ColumnRef::from_name(name);
        }
        let c = self
            .columns()
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))?;
        Some(ColumnRef::Field(c.name.to_owned(), c.ty))
    }

    /// The columns of `SELECT *`.
    pub(crate) fn star(self) -> Vec<ColumnRef> {
        if !self.is_built() {
            return ColumnRef::star();
        }
        let field = |c: &Column| ColumnRef::Field(c.name.to_owned(), c.ty);
        self.columns().iter().map(field).collect()
    }

    /// The names of all tables, for error messages.
    pub(crate) fn names() -> String {
        let names = Table::ALL.map(|t| format!("`{}`", t.name()));
        let [first @ .., last] = &names;
        format!("{} and {last}", first.join(", "))
    }
}

/// An integer cell.
pub fn int(v: u64) -> Value {
    i64::try_from(v).map_or(Value::UInt(v), Value::Int)
}

/// A cell that may be `NULL`.
pub fn opt<T: Into<Value>>(v: Option<T>) -> Value {
    v.map_or(Value::Null, Into::into)
}

/// The rows of a built table for one tenant and one query: typed columns in
/// memory, all taken at one moment. The rows stay as they are while the query
/// runs, and nothing outlives it.
#[derive(Debug)]
pub struct Rows {
    tenant: TenantId,
    len: usize,
    /// Row identities, ascending: the order without `ORDER BY`, and what a
    /// pagination cursor remembers.
    ids: Vec<(u64, u32)>,
    columns: HashMap<&'static str, Vec<Option<Value>>>,
    /// Memory of each column.
    bytes: HashMap<&'static str, u64>,
}

impl Rows {
    /// A snapshot of `table` holding `rows`, which every row belongs to
    /// `tenant` or to the server as a whole. The cells of a row are in the
    /// order of [`Table::columns`].
    pub fn snapshot(tenant: &TenantId, table: Table, rows: Vec<Vec<Value>>) -> Result<Snapshot> {
        let ids = (0..rows.len() as u64).map(|i| (i, 0)).collect();
        Rows::with_ids(tenant, table, rows, ids)
    }

    /// [`Rows::snapshot`] for rows with a lasting identity, by which they are
    /// sorted: a paginated query then skips and repeats no row that exists
    /// all the while.
    fn with_ids(
        tenant: &TenantId,
        table: Table,
        rows: Vec<Vec<Value>>,
        ids: Vec<(u64, u32)>,
    ) -> Result<Snapshot> {
        let len = rows.len();
        let defs = table.columns();
        let mut cells: Vec<Vec<Option<Value>>> = Vec::new();
        cells.resize_with(defs.len(), || Vec::with_capacity(len));
        for row in rows {
            if row.len() != defs.len() {
                return Err(Error::internal(format!(
                    "{} has {} columns, a row has {}",
                    table.name(),
                    defs.len(),
                    row.len()
                )));
            }
            for ((v, def), col) in row.into_iter().zip(defs).zip(&mut cells) {
                if !def.ty.holds(&v) {
                    return Err(Error::internal(format!(
                        "{}.{} is not {}",
                        table.name(),
                        def.name,
                        v.type_name()
                    )));
                }
                col.push(Some(v));
            }
        }
        let slot = std::mem::size_of::<Option<Value>>() as u64;
        let size = |col: &Vec<Option<Value>>| -> u64 {
            let heap = |v: &Option<Value>| v.as_ref().map_or(0, Value::approx_size) as u64;
            col.iter().map(|v| slot + heap(v)).sum()
        };
        let bytes: HashMap<_, _> = defs
            .iter()
            .zip(&cells)
            .map(|(d, c)| (d.name, size(c)))
            .collect();
        let total = bytes.values().sum::<u64>() + (ids.len() * 16) as u64;
        let source = Rows {
            tenant: tenant.clone(),
            len,
            ids,
            columns: defs.iter().map(|d| d.name).zip(cells).collect(),
            bytes,
        };
        Ok(Snapshot::built(tenant.clone(), Arc::new(source), total))
    }
}

impl ScanSource for Rows {
    fn owned_by(&self, tenant: &TenantId) -> bool {
        &self.tenant == tenant
    }

    fn rows(&self) -> u64 {
        self.len as u64
    }

    /// The rows have no event time, and no query over them can name one.
    fn event_time_range(&self) -> (i64, i64) {
        (i64::MIN, i64::MAX)
    }

    fn seq_range(&self) -> (u64, u64) {
        let id = |r: Option<&(u64, u32)>| r.map_or(0, |(seq, _)| *seq);
        (id(self.ids.first()), id(self.ids.last()))
    }

    fn prune(&self, _: &Pruning) -> Option<Pruned> {
        None
    }

    fn read(&self, tenant: &TenantId, req: &ColumnRequest<'_>) -> Result<ColumnBatch> {
        if !self.owned_by(tenant) {
            return Err(Error::internal("system table of another tenant"));
        }
        let mut out = ColumnBatch {
            rows: self.len,
            ..ColumnBatch::default()
        };
        for id in req.columns {
            let ints: Vec<i64> = match id {
                // Read by name, below.
                ColumnId::Attributes => continue,
                ColumnId::Seq => self.ids.iter().map(|(seq, _)| *seq as i64).collect(),
                ColumnId::Idx => self.ids.iter().map(|(_, idx)| i64::from(*idx)).collect(),
                _ => return Err(Error::internal("system tables have no event columns")),
            };
            out.columns.insert(*id, ColumnData::Ints(Arc::new(ints)));
        }
        for k in req.attr_keys {
            let col = self
                .columns
                .get(k.as_str())
                .ok_or_else(|| Error::internal(format!("system table without column {k}")))?;
            out.keys.insert((Scope::Attributes, k.clone()), col.clone());
        }
        Ok(out)
    }

    fn estimated_read_bytes(&self, req: &ColumnRequest<'_>) -> u64 {
        let named = |keys: &BTreeSet<String>| -> u64 {
            keys.iter().filter_map(|k| self.bytes.get(k.as_str())).sum()
        };
        named(req.attr_keys) + (req.columns.len() * self.len * 8) as u64
    }
}

/// `system.columns`.
pub fn columns(tenant: &TenantId) -> Result<Snapshot> {
    let rows = Table::ALL
        .into_iter()
        .flat_map(|t| t.columns().iter().enumerate().map(move |(i, c)| (t, i, c)))
        .map(|(t, i, c)| {
            vec![
                t.name().into(),
                int(i as u64 + 1),
                c.name.into(),
                c.ty.name().into(),
                c.doc.into(),
            ]
        })
        .collect();
    Rows::snapshot(tenant, Table::Columns, rows)
}

/// What every segment this build writes can hold, and what it can encrypt.
const FEATURES: &str = "attribute_shredding,bloom,encryption_at_rest,lz4,ngram,sketch,stats";

/// `system.build_info`.
pub fn build_info(tenant: &TenantId) -> Result<Snapshot> {
    use stratadb_storage as s;
    let list = |from: u32, to: u32| -> Value {
        let v: Vec<String> = (from..=to).map(|v| v.to_string()).collect();
        v.join(",").into()
    };
    let manifest = s::manifest::MANIFEST_FORMAT_VERSION;
    let (segment, wal) = (
        u32::from(s::SEGMENT_FORMAT_VERSION),
        u32::from(s::WAL_FORMAT_VERSION),
    );
    let row = vec![
        env!("CARGO_PKG_VERSION").into(),
        opt(option_env!("STRATADB_GIT_COMMIT").filter(|c| !c.is_empty())),
        list(u32::from(s::WAL_MIN_READ_VERSION), wal),
        list(u32::from(s::WAL_MIN_WRITE_VERSION), wal),
        list(u32::from(s::SEGMENT_MIN_READ_VERSION), segment),
        list(segment, segment),
        list(manifest, manifest),
        list(manifest, manifest),
        int(u64::from(stratadb_schema::codec::EVENT_ENCODING_V1)),
        FEATURES.into(),
    ];
    Rows::snapshot(tenant, Table::BuildInfo, vec![row])
}

/// `system.parts`: the segments `tables` can see, which must all be
/// snapshots of `tenant`.
pub fn parts(tenant: &TenantId, tables: &[(Table, &Snapshot)]) -> Result<Snapshot> {
    let mut rows = Vec::new();
    for (n, (table, snap)) in tables.iter().enumerate() {
        if snap.tenant() != tenant {
            return Err(Error::internal("parts of another tenant"));
        }
        for p in snap.parts() {
            let row = vec![
                table.name().into(),
                int(p.id),
                int(p.rows),
                int(p.bytes),
                Value::Timestamp(p.event_time.0),
                Value::Timestamp(p.event_time.1),
                int(p.seq.0),
                int(p.seq.1),
                int(u64::from(p.format_version)),
                p.indexes.join(",").into(),
                p.encrypted.into(),
                millis(p.created_unix_ms),
            ];
            rows.push(((p.id, n as u32), row));
        }
    }
    rows.sort_by_key(|(id, _)| *id);
    let (ids, rows) = rows.into_iter().unzip();
    Rows::with_ids(tenant, Table::Parts, rows, ids)
}

/// A timestamp cell from Unix milliseconds.
pub fn millis(ms: i64) -> Value {
    Value::Timestamp(ms.saturating_mul(1_000_000))
}
