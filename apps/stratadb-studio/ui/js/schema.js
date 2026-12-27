// StrataQL tables and columns (docs/query-language/grammar.md,
// semantics.md; crates/stratadb-query/src/ast.rs), for as long as a server
// has not answered GET /schema, which lists all its tables.
//
//   hasEvents(table)   its rows are events: they have event_time and keys
//   whyClosed(table)   why a table with enabled: false cannot be read

const EVENT_COLUMNS = [
  { name: 'event_time', type: 'timestamp', doc: 'Event time (ns, UTC)' },
  { name: 'ingest_time', type: 'timestamp', doc: 'When the server accepted the event' },
  { name: 'service', type: 'string', doc: 'Emitting service (or missing)' },
  { name: 'severity', type: 'enum', doc: 'UNSPECIFIED TRACE DEBUG INFO WARN ERROR FATAL' },
  { name: 'severity_number', type: 'int', doc: '0, 1, 5, 9, 13, 17, 21' },
  { name: 'severity_text', type: 'string', doc: 'Original severity text' },
  { name: 'body', type: 'any', doc: 'Message body: any value or missing' },
  { name: 'trace_id', type: 'string', doc: 'Trace id (hex)' },
  { name: 'span_id', type: 'string', doc: 'Span id (hex)' },
  { name: 'event_id', type: 'string', doc: 'Event id' },
  { name: 'tenant_id', type: 'string', doc: "Constant: the caller's tenant" },
  { name: 'schema_version', type: 'int', doc: 'Event schema version' },
  { name: 'attributes', type: 'map', doc: "attributes['key'] selects one value" },
  { name: 'resource_attributes', type: 'map', doc: "resource_attributes['key'] selects one value" },
];

/** Attributes of a system.query_log row (docs/api/http.md). */
const QUERY_LOG_ATTRIBUTES = [
  ['query_id', 'string'], ['fingerprint', 'string'], ['status', 'string'],
  ['queue_us', 'int'], ['elapsed_us', 'int'], ['serialize_us', 'int'], ['result_rows', 'int'],
  ['table', 'string'], ['parse_us', 'int'], ['plan_us', 'int'], ['exec_us', 'int'], ['cpu_us', 'int'],
  ['rows_scanned', 'int'], ['rows_matched', 'int'], ['rows_materialized', 'int'], ['bytes_read', 'int'],
  ['segments_total', 'int'], ['segments_scanned', 'int'], ['memory_rows_scanned', 'int'],
  ['memory_peak', 'int'], ['scan_workers', 'int'], ['distinct_values_held', 'int'], ['top_k_estimated', 'int'],
  ['spill_bytes', 'int'], ['spill_partitions', 'int'], ['spill_runs', 'int'], ['spill_us', 'int'],
];

export const TABLES = [
  {
    name: 'logs',
    doc: "The tenant's events",
    columns: EVENT_COLUMNS,
    sample: 'SELECT *\nFROM logs\nORDER BY event_time DESC\nLIMIT 100',
  },
  {
    name: 'system.query_log',
    doc: 'One row per query the tenant ran',
    columns: EVENT_COLUMNS,
    attributes: QUERY_LOG_ATTRIBUTES,
    sample: "SELECT event_time, attributes['fingerprint'] AS fingerprint, attributes['status'] AS status,\n       attributes['elapsed_us'] AS elapsed_us, body\nFROM system.query_log\nORDER BY event_time DESC\nLIMIT 100",
  },
];

/** The system tables that the server builds for a query have columns of their own (docs/query-language/system-tables.md). */
export const hasEvents = table => (table.columns || []).some(c => c.name === 'event_time');

export const whyClosed = table => (table.requires ? `This table needs the permission ${table.requires}, which the token lacks.` : 'This table is disabled on the server.');

export const KEYWORDS = [
  'SELECT', 'DISTINCT', 'FROM', 'WHERE', 'GROUP', 'BY', 'HAVING', 'ORDER', 'LIMIT', 'AS', 'ASC', 'DESC', 'AND', 'OR', 'NOT',
  'BETWEEN', 'IN', 'IS', 'NULL', 'MISSING', 'LIKE', 'ILIKE', 'TRUE', 'FALSE', 'TIMESTAMP', 'INTERVAL',
  'EXPLAIN', 'ANALYZE',
];

export const FUNCTIONS = ['COUNT', 'MIN', 'MAX', 'SUM', 'AVG', 'TIME_BUCKET', 'APPROX_COUNT_DISTINCT', 'APPROX_QUANTILE', 'APPROX_TOP_K'];
