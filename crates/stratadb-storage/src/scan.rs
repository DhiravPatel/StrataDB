//! The scan seam between storage (L2) and the executor (L3), spec
//! STRATA-ARCH-01-003: the executor never sees a file format. It asks a
//! [`ScanSource`] whether a pruning predicate excludes it and for the
//! columns a plan needs, and receives decoded [`ColumnBatch`]es of the shared
//! column types (`stratadb_schema::column`, STRATA-ARCH-11-001).
//!
//! Implemented here for committed segments ([`SegmentHandle`]) and for
//! memtable chunks ([`MemChunk`]), so the same operators run over both.
//! Index structures (Bloom and trigram filters), footers, chunk directories
//! and shredded-column layout stay behind this interface.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use stratadb_common::{Error, Result, TenantId};
use stratadb_schema::column::{ColumnData, ColumnId, RawValues, Scope, StrBuilder};
use stratadb_schema::columnar::dictionary;
use stratadb_schema::text::{RowPicker, TextColumn};
use stratadb_schema::{Event, Value};
use stratadb_segment::bloom::BloomField;
use stratadb_segment::ngram::NgramField;
use stratadb_segment::select::{Column, Encoded, Select};
/// Value distribution vocabulary for cardinality estimates (ADR-0049).
pub use stratadb_segment::sketch::{str_hash, value_hash, DistSet, FieldDist, Hist, HistKind, Hll};
/// Column statistics vocabulary, re-exported for the planner (which must not
/// depend on the segment crate; ADR-0028).
pub use stratadb_segment::stats::{Cmp as StatCmp, FieldStats, StatField, StatsSet};

use crate::engine::SegmentHandle;
use crate::memtable::{Chunk, Part, PartColumns, PartRows, Row};

/// A string-valued field a pruning predicate can name. Storage decides which
/// fields it actually indexes, and how.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IndexField {
    TraceId,
    SpanId,
    EventId,
    Body,
    Attr(String),
    Resource(String),
}

impl IndexField {
    fn bloom(&self) -> Option<BloomField> {
        Some(match self {
            IndexField::TraceId => BloomField::TraceId,
            IndexField::SpanId => BloomField::SpanId,
            IndexField::EventId => BloomField::EventId,
            IndexField::Attr(k) => BloomField::Attr(k.clone()),
            IndexField::Resource(k) => BloomField::Resource(k.clone()),
            IndexField::Body => return None,
        })
    }

    fn ngram(&self) -> Option<NgramField> {
        Some(match self {
            IndexField::Body => NgramField::Body,
            IndexField::Attr(k) => NgramField::Attr(k.clone()),
            IndexField::Resource(k) => NgramField::Resource(k.clone()),
            _ => return None,
        })
    }
}

/// Sound per-source pruning predicates: each is implied by the query filter,
/// so a source that fails one has no matching row. Built by the planner;
/// evaluated by storage against whatever statistics and indexes a source has.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pruning {
    /// Inclusive `event_time` bounds.
    pub time_lo: Option<i64>,
    pub time_hi: Option<i64>,
    /// Attribute keys that must be present for any row to match.
    pub required_attrs: BTreeSet<String>,
    pub required_resource: BTreeSet<String>,
    /// Severity numbers one of which a matching row must have.
    pub severities: Option<BTreeSet<u8>>,
    /// `field = one of values` (string values only), compiled to Bloom probes.
    equals: Vec<(BloomField, Vec<String>)>,
    /// `field LIKE pattern`, compiled to the folded trigrams every match
    /// contains.
    like: Vec<(NgramField, Vec<String>)>,
    /// `field OP literal` and `field IN (...)`, judged against per-segment
    /// column statistics (ADR-0048).
    compares: Vec<(StatField, StatCmp, Value)>,
    ins: Vec<(StatField, Vec<Value>)>,
}

impl Pruning {
    /// Record that a matching row has one of `values` in `field`. Returns
    /// whether storage can use it (the field is indexable for equality).
    pub fn add_equals(&mut self, field: &IndexField, values: Vec<String>) -> bool {
        match field.bloom() {
            Some(f) => {
                self.equals.push((f, values));
                true
            }
            None => false,
        }
    }

    /// Record that a matching row satisfies `field OP lit` (pruned by column
    /// statistics, spec STRATA-ARCH-08-007).
    pub fn add_compare(&mut self, field: StatField, op: StatCmp, lit: Value) {
        self.compares.push((field, op, lit));
    }

    /// Record that a matching row's `field` equals one of `values`.
    pub fn add_in(&mut self, field: StatField, values: Vec<Value>) {
        self.ins.push((field, values));
    }

    /// Record that a matching row's `field` matches the `LIKE`/`ILIKE`
    /// `pattern`. Returns whether storage can use it (the field is indexable
    /// for substrings and the pattern has a literal run long enough to probe).
    pub fn add_like(&mut self, field: &IndexField, pattern: &str) -> bool {
        let probes = stratadb_segment::ngram::probes(pattern);
        match field.ngram() {
            Some(f) if !probes.is_empty() => {
                self.like.push((f, probes));
                true
            }
            _ => false,
        }
    }

    /// Whether any index-backed predicate was recorded.
    pub fn has_index_candidates(&self) -> bool {
        !self.equals.is_empty() || !self.like.is_empty()
    }

    /// Human-readable index-backed predicates, for `EXPLAIN`.
    pub fn index_candidates(&self) -> Vec<String> {
        self.equals
            .iter()
            .map(|(f, v)| format!("{} ({} value(s))", f.describe(), v.len()))
            .chain(
                self.like
                    .iter()
                    .map(|(f, g)| format!("{} ({} trigram(s))", f.describe(), g.len())),
            )
            .collect()
    }

    /// The index that pruned a source, for statistics (`None` for pruning
    /// by zone statistics).
    pub fn index_name(&self, why: Pruned) -> Option<String> {
        match why {
            Pruned::Equals(i) => self.equals.get(i).map(|(f, _)| f.describe()),
            Pruned::Like(i) => self.like.get(i).map(|(f, _)| f.describe()),
            Pruned::Stats(i) => match self.compares.get(i) {
                Some((f, _, _)) => Some(f.describe()),
                None => self
                    .ins
                    .get(i - self.compares.len())
                    .map(|(f, _)| f.describe()),
            },
            Pruned::Time | Pruned::Keys | Pruned::Severity => None,
        }
    }
}

/// Why a source was pruned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pruned {
    /// Its `event_time` range is outside the predicate's.
    Time,
    /// A required attribute key is absent from every row.
    Keys,
    /// No row has a required severity.
    Severity,
    /// The equality predicate at this index matches no row (Bloom filter).
    Equals(usize),
    /// The `LIKE` predicate at this index matches no row (trigram filter).
    Like(usize),
    /// The comparison (then `IN` list) at this index is impossible by the
    /// column statistics.
    Stats(usize),
}

/// A sort key [`ScanSource::best_key`] can bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SortField {
    EventTime,
    Field(StatField),
}

/// What a scan needs from a source. Attribute scopes referenced only through
/// specific keys can be served per key instead of as whole maps.
#[derive(Debug, Clone, Copy)]
pub struct ColumnRequest<'a> {
    pub columns: &'a [ColumnId],
    /// Keys referenced individually (`attributes['k']`), and whether the
    /// whole map is referenced. Same for resource attributes.
    pub attr_keys: &'a BTreeSet<String>,
    pub whole_attributes: bool,
    pub resource_keys: &'a BTreeSet<String>,
    pub whole_resource: bool,
    /// Keys needed only as encoded group keys: may be returned undecoded.
    pub raw_attr_keys: &'a BTreeSet<String>,
    pub raw_resource_keys: &'a BTreeSet<String>,
    /// Serve key-only scopes per key even when some keys are not stored as
    /// separate columns (projection of the residual map).
    pub projection: bool,
}

/// How a scan will use the columns it asks for ([`ScanSource::read_with`]).
/// Both parts only allow a source to do less work.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadHint<'a> {
    /// The rows whose values will be used, strictly ascending (`None`: every
    /// row). The batch still has one entry per row; the others may read as
    /// missing.
    pub rows: Option<&'a [u32]>,
    /// Columns and attribute keys whose values used are all strings may be
    /// returned as text ([`ColumnBatch::texts`], [`ColumnBatch::key_texts`]).
    pub text: bool,
}

/// Decoded columns of one source, one entry per row.
#[derive(Debug, Default)]
pub struct ColumnBatch {
    pub rows: usize,
    pub columns: HashMap<ColumnId, ColumnData>,
    /// Per-key attribute columns served instead of whole maps.
    pub keys: HashMap<(Scope, String), Vec<Option<Value>>>,
    /// Per-key attribute columns kept encoded (`ColumnRequest::raw_*_keys`).
    pub raw: HashMap<(Scope, String), RawValues>,
    /// String columns as text instead of in `columns` ([`ReadHint::text`]).
    pub texts: HashMap<ColumnId, TextColumn>,
    /// Per-key attribute columns as text instead of in `keys`
    /// ([`ReadHint::text`]).
    pub key_texts: HashMap<(Scope, String), TextColumn>,
    /// Stored bytes read to produce the batch.
    pub bytes_read: u64,
    /// Attribute scopes whose keys were all served from dedicated columns.
    pub dedicated_key_reads: u64,
    /// Columns served from the decoded column cache (no read, no decode).
    pub cached_columns: u64,
}

/// A source of rows for the executor. Trait objects are used at this
/// boundary only (one call per source, not per row; STRATA-ARCH-11-003).
pub trait ScanSource: Send + Sync + std::fmt::Debug {
    /// Whether every row belongs to `tenant` (checked before any read, and
    /// again by [`ScanSource::read`]).
    fn owned_by(&self, tenant: &TenantId) -> bool;
    /// Number of rows.
    fn rows(&self) -> u64;
    /// Inclusive `event_time` range of the rows.
    fn event_time_range(&self) -> (i64, i64);
    /// Bounds of every row's `event_time` that cost nothing to find; wider
    /// than [`Self::event_time_range`] when finding that means visiting rows.
    fn event_time_bounds(&self) -> (i64, i64) {
        self.event_time_range()
    }
    /// Inclusive commit sequence range of the rows.
    fn seq_range(&self) -> (u64, u64);
    /// `Some` when `p` proves that no row of this source can match.
    fn prune(&self, p: &Pruning) -> Option<Pruned>;
    /// Read the requested columns for `tenant`. Fails (and never returns a
    /// partial batch) if the source belongs to another tenant or cannot be
    /// read.
    fn read(&self, tenant: &TenantId, req: &ColumnRequest<'_>) -> Result<ColumnBatch>;
    /// [`ScanSource::read`], told which rows will be used and which forms
    /// are welcome. Corruption anywhere in a chunk that is read still fails
    /// the read. The default ignores the hint and returns whole columns.
    fn read_with(
        &self,
        tenant: &TenantId,
        req: &ColumnRequest<'_>,
        hint: &ReadHint<'_>,
    ) -> Result<ColumnBatch> {
        let _ = hint;
        self.read(tenant, req)
    }
    /// Estimated memory of the batch `read` would return, so callers can
    /// reserve it before reading (STRATA-SYS-05-005). Computed from
    /// metadata only; no data is read.
    fn estimated_read_bytes(&self, req: &ColumnRequest<'_>) -> u64;
    /// A process-unique identity of this source's rows when they can never
    /// change (a flushed segment): two sources with the same identity hold
    /// identical rows, and a rewrite (compaction, retention) yields a new
    /// one. `None` for sources that can still change (memtable windows).
    /// Caches of per-source results key on it (spec STRATA-ARCH-09-003).
    fn identity(&self) -> Option<u64> {
        None
    }

    /// Exact row count per severity code, from metadata, when the source
    /// records it (aggregates answered without reading, STRATA-SYS-09-006).
    /// `None` when unknown.
    fn severity_counts(&self) -> Option<Vec<(u8, u64)>> {
        None
    }

    /// A key no row of this source sorts before under `ORDER BY field`
    /// (`descending`: reversed), from metadata: `None` when unknown,
    /// `Some(None)` for missing. A scan skips a source whose best key sorts
    /// strictly after the query's top-k bound (spec STRATA-SYS-14-003).
    fn best_key(&self, field: &SortField, descending: bool) -> Option<Option<Value>> {
        let _ = (field, descending);
        None
    }

    /// Per-field statistics (presence, nulls, bounds) when the source
    /// records them (ADR-0048). Used by estimates as well as pruning.
    fn column_stats(&self) -> Option<&StatsSet> {
        None
    }

    /// Value distributions (NDV, most common values, histograms) when the
    /// source records them (ADR-0049). Estimates only, never pruning.
    fn distributions(&self) -> Option<&DistSet> {
        None
    }
}

/// Per-row size of a decoded column slot (the vector element itself).
fn slot_bytes(id: ColumnId) -> u64 {
    use std::mem::size_of;
    (match id {
        ColumnId::EventTime
        | ColumnId::IngestTime
        | ColumnId::Seq
        | ColumnId::Idx
        | ColumnId::SchemaVersion => size_of::<i64>(),
        ColumnId::Severity => 1,
        ColumnId::Service
        | ColumnId::SeverityText
        | ColumnId::TraceId
        | ColumnId::SpanId
        | ColumnId::EventId => size_of::<Option<String>>(),
        ColumnId::Body => size_of::<Option<Value>>(),
        ColumnId::Attributes | ColumnId::ResourceAttributes => size_of::<BTreeMap<String, Value>>(),
    }) as u64
}

/// Decoded heap bytes per encoded byte: map entries carry B-tree node and
/// `String`/`Value` headers; other variable-size values about one header.
fn payload_factor(id: ColumnId) -> u64 {
    match id {
        ColumnId::Attributes | ColumnId::ResourceAttributes => 4,
        ColumnId::Body => 2,
        _ => 1,
    }
}

fn foreign() -> Error {
    Error::internal("scan source belongs to another tenant")
}

impl ScanSource for SegmentHandle {
    fn identity(&self) -> Option<u64> {
        Some(self.uid())
    }

    fn column_stats(&self) -> Option<&StatsSet> {
        SegmentHandle::column_stats(self)
    }

    fn distributions(&self) -> Option<&DistSet> {
        SegmentHandle::distributions(self)
    }

    fn best_key(&self, field: &SortField, descending: bool) -> Option<Option<Value>> {
        match field {
            // Exact, from the footer; every row has an event time.
            SortField::EventTime => Some(Some(Value::Timestamp(if descending {
                self.entry.max_event_time
            } else {
                self.entry.min_event_time
            }))),
            SortField::Field(f) => self.column_stats()?.best_key(f, descending),
        }
    }

    fn owned_by(&self, tenant: &TenantId) -> bool {
        &self.entry.tenant == tenant && &self.reader.footer().tenant_id == tenant
    }

    fn rows(&self) -> u64 {
        self.reader.footer().row_count
    }

    fn severity_counts(&self) -> Option<Vec<(u8, u64)>> {
        let f = self.reader.footer();
        let counts: Vec<(u8, u64)> = f.severity_counts.iter().map(|(k, v)| (*k, *v)).collect();
        // Trust the map only when it accounts for every row (a writer that
        // did not record it leaves it empty).
        (counts.iter().map(|(_, n)| n).sum::<u64>() == f.row_count).then_some(counts)
    }

    fn event_time_range(&self) -> (i64, i64) {
        (self.entry.min_event_time, self.entry.max_event_time)
    }

    fn seq_range(&self) -> (u64, u64) {
        (self.entry.min_seq, self.entry.max_seq)
    }

    fn prune(&self, p: &Pruning) -> Option<Pruned> {
        let e = &self.entry;
        if p.time_lo.is_some_and(|lo| e.max_event_time < lo)
            || p.time_hi.is_some_and(|hi| e.min_event_time > hi)
        {
            return Some(Pruned::Time);
        }
        let f = self.reader.footer();
        if p.required_attrs
            .iter()
            .any(|k| !f.attribute_keys.may_contain(k))
            || p.required_resource
                .iter()
                .any(|k| !f.resource_keys.may_contain(k))
        {
            return Some(Pruned::Keys);
        }
        if let Some(sevs) = &p.severities {
            if !sevs
                .iter()
                .any(|s| f.severity_counts.get(s).is_some_and(|n| *n > 0))
            {
                return Some(Pruned::Severity);
            }
        }
        if !p.equals.is_empty() {
            if let Some(bs) = self.bloom() {
                for (i, (field, vals)) in p.equals.iter().enumerate() {
                    if let Some(b) = bs.get(field) {
                        if !vals.iter().any(|v| b.may_contain(v)) {
                            return Some(Pruned::Equals(i));
                        }
                    }
                }
            }
        }
        if !p.like.is_empty() {
            if let Some(ns) = self.ngram() {
                for (i, (field, probes)) in p.like.iter().enumerate() {
                    if !ns.may_match(field, probes) {
                        return Some(Pruned::Like(i));
                    }
                }
            }
        }
        if !p.compares.is_empty() || !p.ins.is_empty() {
            if let Some(st) = self.column_stats() {
                for (i, (field, op, lit)) in p.compares.iter().enumerate() {
                    if !st.may_match(field, *op, lit) {
                        return Some(Pruned::Stats(i));
                    }
                }
                for (j, (field, vals)) in p.ins.iter().enumerate() {
                    if !vals.iter().any(|v| st.may_match(field, StatCmp::Eq, v)) {
                        return Some(Pruned::Stats(p.compares.len() + j));
                    }
                }
            }
        }
        None
    }

    fn read(&self, tenant: &TenantId, req: &ColumnRequest<'_>) -> Result<ColumnBatch> {
        self.read_with(tenant, req, &ReadHint::default())
    }

    fn read_with(
        &self,
        tenant: &TenantId,
        req: &ColumnRequest<'_>,
        hint: &ReadHint<'_>,
    ) -> Result<ColumnBatch> {
        if !self.owned_by(tenant) {
            return Err(foreign());
        }
        let footer = self.reader.footer();
        let mut out = ColumnBatch {
            rows: usize::try_from(footer.row_count)
                .map_err(|_| Error::internal("segment row count exceeds usize"))?,
            ..ColumnBatch::default()
        };
        // Selecting every row is reading whole columns.
        let sel = Select {
            rows: hint.rows.filter(|r| r.len() < out.rows),
            text: hint.text,
        };
        // A scope referenced only through specific keys is read per key
        // (shredded chunks, or a projection of the residual map chunk that
        // skips every other value) instead of materializing whole maps.
        // Without projection, only scopes whose keys are all shredded here.
        let per_key = |scope: Scope, keys: &BTreeSet<String>, whole: bool| {
            !whole
                && !keys.is_empty()
                && (req.projection || keys.iter().all(|k| footer.shredded(scope, k).is_some()))
        };
        let attr = per_key(Scope::Attributes, req.attr_keys, req.whole_attributes);
        let res = per_key(Scope::Resource, req.resource_keys, req.whole_resource);
        for id in req.columns {
            if (*id == ColumnId::Attributes && attr) || (*id == ColumnId::ResourceAttributes && res)
            {
                continue;
            }
            if let Some(c) = self
                .column_cache()
                .and_then(|cc| cc.get(self.entry.id, *id))
            {
                out.columns.insert(*id, c);
                out.cached_columns += 1;
                continue;
            }
            match self.column_cache() {
                // With a cache every miss decodes the whole column: a
                // partial or differently shaped one could not be reused.
                Some(cc) => {
                    let col = self.reader.read_column(*id)?;
                    cc.put(self.entry.id, *id, &col);
                    out.columns.insert(*id, col);
                }
                None => match self.reader.read_column_select(*id, &sel)? {
                    Column::Data(col) => {
                        out.columns.insert(*id, col);
                    }
                    Column::Text(t) => {
                        out.texts.insert(*id, t);
                    }
                },
            }
            out.bytes_read += footer.column(*id).map_or(0, |c| c.len);
            // Full maps also read their shredded chunks.
            let scope = match id {
                ColumnId::Attributes => Some(Scope::Attributes),
                ColumnId::ResourceAttributes => Some(Scope::Resource),
                _ => None,
            };
            if let Some(scope) = scope {
                out.bytes_read += footer
                    .shredded
                    .iter()
                    .filter(|c| c.scope == scope)
                    .map(|c| c.len)
                    .sum::<u64>();
            }
        }
        for (scope, keys, raw_keys, on) in [
            (Scope::Attributes, req.attr_keys, req.raw_attr_keys, attr),
            (
                Scope::Resource,
                req.resource_keys,
                req.raw_resource_keys,
                res,
            ),
        ] {
            if !on {
                continue;
            }
            if keys.iter().all(|k| footer.shredded(scope, k).is_some()) {
                out.dedicated_key_reads += 1;
            }
            let mut decode: Vec<String> = Vec::with_capacity(keys.len());
            for k in keys {
                match footer.shredded(scope, k) {
                    // Keys needed only as group keys stay encoded.
                    Some(c) if raw_keys.contains(k) => {
                        out.bytes_read += c.len;
                        match self.reader.read_shredded_encoded(c, &sel)? {
                            Encoded::Values(r) => {
                                out.raw.insert((scope, k.clone()), r);
                            }
                            Encoded::Text(t) => {
                                out.key_texts.insert((scope, k.clone()), t);
                            }
                        }
                    }
                    _ => decode.push(k.clone()),
                }
            }
            if decode.is_empty() {
                continue;
            }
            let (vals, bytes) = self.reader.read_map_keys_select(scope, &decode, &sel)?;
            out.bytes_read += bytes;
            for (k, col) in decode.into_iter().zip(vals) {
                match col {
                    Column::Data(col) => {
                        out.keys.insert((scope, k), col.into_values()?);
                    }
                    Column::Text(t) => {
                        out.key_texts.insert((scope, k), t);
                    }
                }
            }
        }
        Ok(out)
    }

    fn estimated_read_bytes(&self, req: &ColumnRequest<'_>) -> u64 {
        let f = self.reader.footer();
        let rows = f.row_count;
        let per_key = |scope: Scope, keys: &BTreeSet<String>, whole: bool| {
            !whole
                && !keys.is_empty()
                && (req.projection || keys.iter().all(|k| f.shredded(scope, k).is_some()))
        };
        let attr = per_key(Scope::Attributes, req.attr_keys, req.whole_attributes);
        let res = per_key(Scope::Resource, req.resource_keys, req.whole_resource);
        let mut total = 0u64;
        for id in req.columns {
            let scope = match id {
                ColumnId::Attributes if attr => continue,
                ColumnId::ResourceAttributes if res => continue,
                ColumnId::Attributes => Some(Scope::Attributes),
                ColumnId::ResourceAttributes => Some(Scope::Resource),
                _ => None,
            };
            let mut raw = f.column(*id).map_or(0, |c| c.raw_len);
            if let Some(scope) = scope {
                raw += f
                    .shredded
                    .iter()
                    .filter(|c| c.scope == scope)
                    .map(|c| c.raw_len)
                    .sum::<u64>();
            }
            total = total
                .saturating_add(rows.saturating_mul(slot_bytes(*id)))
                .saturating_add(raw.saturating_mul(payload_factor(*id)));
        }
        let value_slot = std::mem::size_of::<Option<Value>>() as u64;
        for (scope, keys, on, map) in [
            (Scope::Attributes, req.attr_keys, attr, ColumnId::Attributes),
            (
                Scope::Resource,
                req.resource_keys,
                res,
                ColumnId::ResourceAttributes,
            ),
        ] {
            if !on {
                continue;
            }
            for k in keys {
                let raw = match f.shredded(scope, k) {
                    Some(c) => c.raw_len,
                    // A key projected from the residual map: bounded by it.
                    None => f.column(map).map_or(0, |c| c.raw_len),
                };
                total = total
                    .saturating_add(rows.saturating_mul(value_slot))
                    .saturating_add(raw.saturating_mul(2));
            }
        }
        total
    }
}

/// A window of one memtable column chunk, scanned like a tiny unsorted
/// segment (spec STRATA-ARCH-02-013): pruned by zone maps (time, severity).
/// A window that is exactly one part with column vectors shares them; any
/// other window copies what is requested out of the parts it covers.
#[derive(Debug, Clone, Copy)]
pub struct MemChunk<'a> {
    tenant: &'a TenantId,
    chunk: &'a Chunk,
    from: usize,
    to: usize,
    /// Number of the part that holds row `from`: a query goes over the
    /// window's parts several times.
    first: usize,
}

/// Where the rows of a [`MemChunk`] are.
enum MemRows<'a> {
    /// Rows of one part kept as columns.
    Columns(&'a PartColumns, Range<usize>),
    /// Rows of parts without columns.
    Small(SmallRows<'a>),
}

/// The rows of a window, part by part. A query passes over them once per
/// column, so nothing is collected per row up front.
struct SmallRows<'a> {
    parts: Vec<Small<'a>>,
    len: usize,
}

enum Small<'a> {
    Slots(&'a [OnceLock<Row>]),
    /// Rows of the batch `seq`, the first at position `idx` in it.
    Events(u64, u32, &'a [Event]),
}

fn missing() -> Error {
    Error::internal("memtable window misses rows")
}

impl<'a> SmallRows<'a> {
    /// `f(seq, idx, event)` of every row; an error, never fewer, if some are
    /// not there.
    fn collect<T: Default>(&self, f: impl Fn(u64, u32, &'a Event) -> T) -> Result<Vec<T>> {
        let mut out = Vec::with_capacity(self.len);
        let mut absent = false;
        for p in &self.parts {
            match *p {
                // Defaults for absent rows: a known length saves a capacity
                // check per row.
                Small::Slots(s) => out.extend(s.iter().map(|slot| match slot.get() {
                    Some(r) => f(r.seq, r.idx, &r.event),
                    None => {
                        absent = true;
                        T::default()
                    }
                })),
                Small::Events(seq, idx, events) => {
                    let rows = events.iter().enumerate();
                    out.extend(rows.map(|(i, e)| f(seq, idx.saturating_add(i as u32), e)));
                }
            }
        }
        if absent {
            return Err(missing());
        }
        Ok(out)
    }

    /// `f` of the rows in `sel` (ascending), the others missing.
    fn pick<T: Default>(&self, sel: &[u32], f: impl Fn(&'a Event) -> T) -> Result<Vec<T>> {
        let mut out = Vec::new();
        out.resize_with(self.len, T::default);
        let mut sel = sel.iter().map(|i| *i as usize).peekable();
        let mut start = 0;
        for p in &self.parts {
            let len = match p {
                Small::Slots(s) => s.len(),
                Small::Events(_, _, e) => e.len(),
            };
            while let Some(i) = sel.next_if(|i| *i < start + len) {
                out[i] = f(match p {
                    Small::Slots(s) => &s[i - start].get().ok_or_else(missing)?.event,
                    Small::Events(_, _, e) => &e[i - start],
                });
            }
            start += len;
        }
        Ok(out)
    }

    fn sum(&self, f: impl Fn(&Event) -> usize) -> usize {
        let part = |p: &Small<'_>| match p {
            Small::Slots(s) => {
                let rows = s.iter().filter_map(OnceLock::get);
                rows.map(|r| f(&r.event)).sum::<usize>()
            }
            Small::Events(_, _, e) => e.iter().map(&f).sum(),
        };
        self.parts.iter().map(part).sum()
    }
}

/// `f` of the rows in `sel`, the others of `0..n` missing.
fn picked<T: Default>(n: usize, sel: &[u32], f: impl Fn(usize) -> T) -> Vec<T> {
    let mut out = Vec::new();
    out.resize_with(n, T::default);
    for i in sel.iter().map(|i| *i as usize) {
        out[i] = f(i);
    }
    out
}

/// Column `$f` of the rows `$rows` as a vector of `$x` (an expression over
/// `$v`, a row's value by reference); of the rows in `$sel` only, if given.
macro_rules! collect {
    ($rows:expr, $sel:expr, $f:ident, $v:ident => $x:expr) => {
        match ($rows, $sel) {
            (MemRows::Columns(c, r), None) => {
                c.$f[r.clone()].iter().map(|$v| $x).collect::<Vec<_>>()
            }
            (MemRows::Small(s), None) => s.collect(|_, _, e| {
                let $v = &e.$f;
                $x
            })?,
            (MemRows::Columns(c, r), Some(sel)) => {
                let col = &c.$f[r.clone()];
                picked(col.len(), sel, |i| {
                    let $v = &col[i];
                    $x
                })
            }
            (MemRows::Small(s), Some(sel)) => s.pick(sel, |e| {
                let $v = &e.$f;
                $x
            })?,
        }
    };
}

/// The sum of `$x` over the rows, as [`collect`].
macro_rules! total {
    ($rows:expr, $f:ident, $v:ident => $x:expr) => {
        match $rows {
            MemRows::Columns(c, r) => c.$f[r.clone()].iter().map(|$v| $x).sum::<usize>(),
            MemRows::Small(s) => s.sum(|e| {
                let $v = &e.$f;
                $x
            }),
        }
    };
}

impl MemRows<'_> {
    /// Column `id` of these rows, copied. Only the rows in `sel`, if given,
    /// where a value is worth skipping.
    fn column(&self, id: ColumnId, sel: Option<&[u32]>) -> Result<ColumnData> {
        Ok(match id {
            ColumnId::Service => strs(collect!(self, None, service, s => s.as_deref()), true)?,
            ColumnId::SeverityText => {
                strs(collect!(self, None, severity_text, s => s.as_deref()), true)?
            }
            ColumnId::TraceId => strs(collect!(self, sel, trace_id, s => s.as_deref()), false)?,
            ColumnId::SpanId => strs(collect!(self, sel, span_id, s => s.as_deref()), false)?,
            ColumnId::EventId => strs(collect!(self, sel, event_id, s => s.as_deref()), false)?,
            ColumnId::EventTime => ints(collect!(self, None, event_time, t => *t)),
            ColumnId::IngestTime => ints(collect!(self, None, ingest_time, t => *t)),
            ColumnId::SchemaVersion => {
                ints(collect!(self, None, schema_version, v => i64::from(*v)))
            }
            ColumnId::Severity => ColumnData::U8s(Arc::new(match self {
                MemRows::Columns(c, r) => c.severity[r.clone()].to_vec(),
                MemRows::Small(s) => s.collect(|_, _, e| e.severity.as_u8())?,
            })),
            ColumnId::Body => {
                ColumnData::Values(Arc::new(collect!(self, sel, body, v => v.clone())))
            }
            ColumnId::Attributes => {
                ColumnData::Maps(Arc::new(collect!(self, sel, attributes, m => m.clone())))
            }
            ColumnId::ResourceAttributes => ColumnData::Maps(Arc::new(
                collect!(self, sel, resource_attributes, m => m.clone()),
            )),
            ColumnId::Seq => ints(match self {
                MemRows::Columns(c, r) => vec![c.seq as i64; r.len()],
                MemRows::Small(s) => s.collect(|seq, _, _| seq as i64)?,
            }),
            ColumnId::Idx => ints(match self {
                MemRows::Columns(c, r) => r.clone().map(|i| i64::from(c.idx) + i as i64).collect(),
                MemRows::Small(s) => s.collect(|_, idx, _| i64::from(idx))?,
            }),
        })
    }

    /// Heap bytes [`Self::column`] copies for column `id`, besides the
    /// slots.
    fn payload(&self, id: ColumnId) -> usize {
        let text = |s: &Option<String>| s.as_ref().map_or(0, String::len);
        let map = |m: &BTreeMap<String, Value>| {
            m.iter()
                .map(|(k, v)| k.len() + 32 + v.approx_size())
                .sum::<usize>()
        };
        match id {
            ColumnId::Service => total!(self, service, s => text(s)),
            ColumnId::SeverityText => total!(self, severity_text, s => text(s)),
            ColumnId::TraceId => total!(self, trace_id, s => text(s)),
            ColumnId::SpanId => total!(self, span_id, s => text(s)),
            ColumnId::EventId => total!(self, event_id, s => text(s)),
            ColumnId::Body => total!(self, body, v => v.as_ref().map_or(0, Value::approx_size)),
            ColumnId::Attributes => total!(self, attributes, m => map(m)),
            ColumnId::ResourceAttributes => total!(self, resource_attributes, m => map(m)),
            _ => 0,
        }
    }

    /// The values of one attribute key (in the rows in `sel`, if given).
    fn key(&self, scope: Scope, key: &str, sel: Option<&[u32]>) -> Result<Vec<Option<Value>>> {
        Ok(match scope {
            Scope::Attributes => collect!(self, sel, attributes, m => m.get(key).cloned()),
            Scope::Resource => {
                collect!(self, sel, resource_attributes, m => m.get(key).cloned())
            }
        })
    }

    fn key_payload(&self, scope: Scope, key: &str) -> usize {
        let size = |m: &BTreeMap<String, Value>| m.get(key).map_or(0, Value::approx_size);
        match scope {
            Scope::Attributes => total!(self, attributes, m => size(m)),
            Scope::Resource => total!(self, resource_attributes, m => size(m)),
        }
    }
}

fn ints(v: Vec<i64>) -> ColumnData {
    ColumnData::Ints(Arc::new(v))
}

/// A string column. `repeats`: its values are worth dictionary-encoding when
/// they are few.
fn strs(vals: Vec<Option<&str>>, repeats: bool) -> Result<ColumnData> {
    if repeats {
        if let Some(c) = dictionary(vals.iter().copied()) {
            return Ok(ColumnData::Strs(c));
        }
    }
    let bytes = vals.iter().flatten().map(|s| s.len()).sum();
    let mut b = StrBuilder::with_capacity(vals.len(), bytes);
    for v in vals {
        b.push(v)?;
    }
    Ok(ColumnData::Strs(b.finish()))
}

/// Column `id` of `c` when a query can use it as it is.
fn shared_column(c: &PartColumns, id: ColumnId) -> Option<ColumnData> {
    Some(match id {
        ColumnId::EventTime => ColumnData::Ints(Arc::clone(&c.event_time)),
        ColumnId::IngestTime => ColumnData::Ints(Arc::clone(&c.ingest_time)),
        ColumnId::Severity => ColumnData::U8s(Arc::clone(&c.severity)),
        ColumnId::Service => ColumnData::Strs(c.service_dict.clone()?),
        ColumnId::SeverityText => ColumnData::Strs(c.severity_text_dict.clone()?),
        ColumnId::Body => ColumnData::Values(Arc::clone(&c.body)),
        ColumnId::Attributes => ColumnData::Maps(Arc::clone(&c.attributes)),
        ColumnId::ResourceAttributes => ColumnData::Maps(Arc::clone(&c.resource_attributes)),
        _ => return None,
    })
}

impl<'a> MemChunk<'a> {
    pub(crate) fn new(tenant: &'a TenantId, chunk: &'a Chunk, from: usize, to: usize) -> Self {
        Self {
            tenant,
            chunk,
            from,
            to,
            first: chunk.part_number(from),
        }
    }

    fn len(&self) -> usize {
        self.to - self.from
    }

    fn parts(&self) -> impl Iterator<Item = (&'a Part, Range<usize>)> {
        self.chunk.parts_from(self.first, self.from..self.to)
    }

    /// The part this window is exactly, if it is one.
    fn whole_part(&self) -> Option<&'a Part> {
        let (p, r) = self.parts().next()?;
        (r.len() == p.len && p.len == self.len()).then_some(p)
    }

    /// The columns to share: those of a window that is one whole part.
    fn shared(&self) -> Option<&'a PartColumns> {
        match &self.whole_part()?.rows {
            PartRows::Columns(c) => Some(c),
            _ => None,
        }
    }

    /// The window's rows; an error, never fewer, if some are not there.
    fn mem_rows(&self) -> Result<MemRows<'a>> {
        let mut parts = Vec::new();
        let mut len = 0;
        for (p, r) in self.parts() {
            len += r.len();
            parts.push(match &p.rows {
                PartRows::Columns(c) if r.len() == self.len() => return Ok(MemRows::Columns(c, r)),
                PartRows::Columns(_) => return Err(missing()),
                PartRows::Slots(s) => Small::Slots(&s[r]),
                PartRows::Events { seq, idx, events } => {
                    Small::Events(*seq, idx.saturating_add(r.start as u32), &events[r])
                }
            });
        }
        if len != self.len() {
            return Err(missing());
        }
        Ok(MemRows::Small(SmallRows { parts, len }))
    }

    /// The scopes `req` references only through specific keys, with those
    /// keys.
    fn key_scopes<'r>(
        req: &ColumnRequest<'r>,
    ) -> impl Iterator<Item = (Scope, &'r BTreeSet<String>)> {
        [
            (Scope::Attributes, req.attr_keys, req.whole_attributes),
            (Scope::Resource, req.resource_keys, req.whole_resource),
        ]
        .into_iter()
        .filter(|(_, keys, whole)| !whole && !keys.is_empty())
        .map(|(scope, keys, _)| (scope, keys))
    }

    /// The columns of `req` that a window without shared columns returns
    /// whole: all but the maps served as separate keys.
    fn whole_columns<'r>(req: &ColumnRequest<'r>) -> impl Iterator<Item = ColumnId> + 'r {
        let (mut attr, mut res) = (false, false);
        for (scope, _) in Self::key_scopes(req) {
            match scope {
                Scope::Attributes => attr = true,
                Scope::Resource => res = true,
            }
        }
        req.columns.iter().copied().filter(move |id| match id {
            ColumnId::Attributes => !attr,
            ColumnId::ResourceAttributes => !res,
            _ => true,
        })
    }
}

impl ScanSource for MemChunk<'_> {
    fn owned_by(&self, tenant: &TenantId) -> bool {
        self.tenant == tenant
    }

    fn rows(&self) -> u64 {
        (self.to - self.from) as u64
    }

    fn event_time_range(&self) -> (i64, i64) {
        let mut range = (i64::MAX, i64::MIN);
        for (p, r) in self.parts() {
            let mut see = |t: (i64, i64)| range = (range.0.min(t.0), range.1.max(t.1));
            match &p.rows {
                _ if r.len() == p.len => see(p.zone().0),
                PartRows::Slots(s) => {
                    let times = s[r].iter().filter_map(OnceLock::get);
                    times.for_each(|r| see((r.event.event_time, r.event.event_time)));
                }
                PartRows::Events { events, .. } => {
                    let times = events[r].iter().map(|e| e.event_time);
                    times.for_each(|t| see((t, t)));
                }
                PartRows::Columns(c) => c.event_time[r].iter().for_each(|t| see((*t, *t))),
            }
        }
        if range.0 <= range.1 {
            range
        } else {
            (0, 0)
        }
    }

    fn event_time_bounds(&self) -> (i64, i64) {
        match self.whole_part() {
            Some(p) => p.zone().0,
            None => self.chunk.zone().0,
        }
    }

    fn best_key(&self, field: &SortField, descending: bool) -> Option<Option<Value>> {
        match field {
            SortField::EventTime if self.from < self.to => {
                let (lo, hi) = self.event_time_range();
                Some(Some(Value::Timestamp(if descending { hi } else { lo })))
            }
            _ => None,
        }
    }

    fn seq_range(&self) -> (u64, u64) {
        self.parts()
            .map(|(p, r)| p.seqs(r))
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
            .unwrap_or((0, 0))
    }

    /// Zone-map pruning, by the chunk (its time range and severity set cover
    /// all its rows, also those not yet visible, so a miss is sound), then
    /// by the part when the window is one. Required attribute keys are not
    /// tracked in memtable chunks.
    fn prune(&self, p: &Pruning) -> Option<Pruned> {
        let miss = |(lo, hi): (i64, i64), sevs: u32| {
            if lo > hi {
                return None;
            }
            if p.time_lo.is_some_and(|t| hi < t) || p.time_hi.is_some_and(|t| lo > t) {
                return Some(Pruned::Time);
            }
            if let Some(want) = &p.severities {
                if !want.iter().any(|s| *s < 32 && sevs & (1u32 << s) != 0) {
                    return Some(Pruned::Severity);
                }
            }
            None
        };
        let (time, _, sevs) = self.chunk.zone();
        miss(time, sevs).or_else(|| {
            let (time, _, sevs) = self.whole_part()?.zone();
            miss(time, sevs)
        })
    }

    /// A window that is one whole part shares its columns, whole attribute
    /// maps included (the executor looks the keys up in them). Any other
    /// window copies the requested columns, and of a scope referenced only
    /// through specific keys just those keys' values, as a segment does: the
    /// maps are in memory, so this does not depend on
    /// [`ColumnRequest::projection`].
    fn read(&self, tenant: &TenantId, req: &ColumnRequest<'_>) -> Result<ColumnBatch> {
        self.read_with(tenant, req, &ReadHint::default())
    }

    /// Copies ids, bodies, maps and attribute values of the selected rows
    /// only. Strings are never returned as text: they are not in one buffer.
    fn read_with(
        &self,
        tenant: &TenantId,
        req: &ColumnRequest<'_>,
        hint: &ReadHint<'_>,
    ) -> Result<ColumnBatch> {
        if !self.owned_by(tenant) {
            return Err(foreign());
        }
        let sel = hint.rows;
        // Fails unless the selection is ascending and in range.
        RowPicker::new(sel, self.len())?;
        let mut out = ColumnBatch {
            rows: self.len(),
            ..ColumnBatch::default()
        };
        if let Some(c) = self.shared() {
            let rows = MemRows::Columns(c, 0..self.len());
            for &id in req.columns {
                let col = match shared_column(c, id) {
                    Some(col) => col,
                    None => rows.column(id, sel)?,
                };
                out.columns.insert(id, col);
            }
            return Ok(out);
        }
        let rows = self.mem_rows()?;
        for id in Self::whole_columns(req) {
            out.columns.insert(id, rows.column(id, sel)?);
        }
        for (scope, keys) in Self::key_scopes(req) {
            for k in keys {
                out.keys
                    .insert((scope, k.clone()), rows.key(scope, k, sel)?);
            }
        }
        Ok(out)
    }

    /// The bytes `read` copies: the slots plus the payload of the requested
    /// columns and keys. Columns shared with the memtable cost nothing here;
    /// they are charged to the ingest memory until the memtable is flushed.
    fn estimated_read_bytes(&self, req: &ColumnRequest<'_>) -> u64 {
        let slots = |id| self.rows().saturating_mul(slot_bytes(id));
        let column = |rows: &MemRows<'_>, id| slots(id).saturating_add(rows.payload(id) as u64);
        if let Some(c) = self.shared() {
            let rows = MemRows::Columns(c, 0..self.len());
            return req
                .columns
                .iter()
                .filter(|id| shared_column(c, **id).is_none())
                .map(|id| column(&rows, *id))
                .fold(0, u64::saturating_add);
        }
        // `read` fails without its rows.
        let Ok(rows) = self.mem_rows() else { return 0 };
        let keys = Self::key_scopes(req)
            .flat_map(|(scope, keys)| keys.iter().map(move |k| (scope, k)))
            .map(|(scope, k)| {
                slots(ColumnId::Body).saturating_add(rows.key_payload(scope, k) as u64)
            });
        Self::whole_columns(req)
            .map(|id| column(&rows, id))
            .chain(keys)
            .fold(0, u64::saturating_add)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn only_indexable_predicates_are_recorded() {
        let mut p = Pruning::default();
        assert!(p.add_equals(&IndexField::TraceId, vec!["t".into()]));
        assert!(!p.add_equals(&IndexField::Body, vec!["b".into()]));
        assert!(p.add_like(&IndexField::Body, "%timeout%"));
        assert!(!p.add_like(&IndexField::TraceId, "%timeout%"));
        // Too short to contain a trigram.
        assert!(!p.add_like(&IndexField::Body, "%ab%"));
        assert!(p.has_index_candidates());
        assert_eq!(
            p.index_name(Pruned::Equals(0)).as_deref(),
            Some("bloom(trace_id)")
        );
        assert_eq!(
            p.index_name(Pruned::Like(0)).as_deref(),
            Some("ngram(body)")
        );
        assert_eq!(p.index_name(Pruned::Time), None);
        assert_eq!(p.index_candidates().len(), 2);
    }
}
