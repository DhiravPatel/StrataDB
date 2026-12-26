//! Columnar, tenant-partitioned memtable of committed-but-unflushed rows
//! (spec §9; STRATA-ARCH-02-012/013/014, STRATA-ARCH-04-001/002).
//!
//! Rows enter only *after* their WAL record reached the configured
//! durability boundary.
//!
//! # Layout
//! Each tenant's rows are stored in *column chunks*. A chunk's capacity
//! doubles from [`FIRST_CHUNK_ROWS`] up to [`MAX_CHUNK_ROWS`]; when one is
//! full a new chunk is started. A chunk is an append-only list of *parts*.
//! Batches are cut at chunk ends and at [`MAX_PART_ROWS`]; what a piece
//! becomes depends on its size.
//! - A piece of at least [`COLUMN_PART_ROWS`] rows is a part of its own, one
//!   vector per column. Queries share those vectors instead of copying them.
//! - A smaller piece of at least [`BLOCK_ROWS`] rows is a part of its own
//!   too, but keeps its rows as they came: a dozen vectors of a few rows
//!   each would cost more memory than the rows.
//! - Pieces smaller still share *blocks* of write-once row slots, filled one
//!   after the other. A part each would cost a query several pointers per
//!   row when every batch is a single row.
//!
//! Nothing is allocated per row on the insert path, except the values' own
//! heap data.
//!
//! # Concurrency
//! - **Writers:** appends for one tenant are serialized by that tenant's
//!   writer lock (sharded per tenant, ARCH-04-001 (b)). The writer updates
//!   the chunk zone maps, stores a batch's rows, then publishes the tenant's
//!   row count with `Release`.
//! - **Readers** `load(Acquire)` the count and read only rows below it. They
//!   take no lock per row or per chunk, and a batch is visible entirely or
//!   not at all. A snapshot copies the chunk pointers and the count, at a
//!   cost of O(chunks), not O(rows).
//! - **Freezing** is O(1): the engine swaps in a new empty memtable, and the
//!   frozen one is read by flush and queries concurrently.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::{Mutex, RwLock};
use stratadb_common::{Error, Result, TenantId};
use stratadb_schema::column::{EventColumns, StrColumn};
use stratadb_schema::columnar::dictionary;
use stratadb_schema::{Event, Severity, Value};
use stratadb_segment::{EventRef, RowRef};

use crate::idempotency::BatchMeta;

/// Rows of the first chunk of a tenant; later chunks double up to
/// [`MAX_CHUNK_ROWS`] (spec `memtable.chunk_rows`).
pub const FIRST_CHUNK_ROWS: usize = 64;
/// Largest chunk.
pub const MAX_CHUNK_ROWS: usize = 65_536;

/// Parts of at least this many rows are kept as column vectors and scanned
/// as a source of their own. Not lower: a query pays a fixed cost per source
/// (dense group arrays, evaluation buffers), and smaller batches are scanned
/// together, up to [`MAX_PART_ROWS`].
pub const COLUMN_PART_ROWS: usize = 256;
/// Largest part (the executor scans at most this many memtable rows as one
/// source).
pub const MAX_PART_ROWS: usize = 4096;

/// Row slots of a block of small batches, once enough of them came in a row:
/// the slots a larger piece leaves unused behind it are lost, so blocks
/// double from [`FIRST_BLOCK_ROWS`] on. Pieces of this many rows are a part
/// of their own.
const BLOCK_ROWS: usize = 64;
const FIRST_BLOCK_ROWS: usize = 4;

/// Bytes charged per row besides `Event::approx_size` (sequence number,
/// index and state of a row slot, or dictionary codes).
pub const ROW_OVERHEAD: usize = 24;

/// Memtable bytes charged for one event (the ingest memory reservation
/// uses the same number, so release on flush matches exactly).
pub fn row_bytes(ev: &Event) -> usize {
    ev.approx_size() + ROW_OVERHEAD
}

/// Memtable bytes charged for a batch.
pub fn batch_bytes(events: &[Event]) -> usize {
    events.iter().map(row_bytes).sum()
}

/// [`batch_bytes`] of `rows` events whose `Event::approx_size` add up to
/// `approx` (the WAL encoder reports it).
pub fn sized_batch_bytes(rows: usize, approx: usize) -> usize {
    approx + rows * ROW_OVERHEAD
}

fn columns_bytes(c: &EventColumns) -> usize {
    (0..c.len())
        .map(|i| c.row_approx_size(i) + ROW_OVERHEAD)
        .sum()
}

/// Min/max statistics of a chunk or a part, updated on append. They cover
/// every row written to it (a superset of the rows a reader sees), so pruning
/// on them is sound.
#[derive(Debug)]
struct Zone {
    min_time: AtomicI64,
    max_time: AtomicI64,
    min_seq: AtomicU64,
    max_seq: AtomicU64,
    /// Bit `code` set for each severity code present (codes are <= 24).
    severities: AtomicU32,
}

impl Zone {
    fn new() -> Self {
        Self {
            min_time: AtomicI64::new(i64::MAX),
            max_time: AtomicI64::new(i64::MIN),
            min_seq: AtomicU64::new(u64::MAX),
            max_seq: AtomicU64::new(0),
            severities: AtomicU32::new(0),
        }
    }

    fn widen(&self, time: (i64, i64), seq: u64, severities: u32) {
        self.min_time.fetch_min(time.0, Ordering::AcqRel);
        self.max_time.fetch_max(time.1, Ordering::AcqRel);
        self.min_seq.fetch_min(seq, Ordering::AcqRel);
        self.max_seq.fetch_max(seq, Ordering::AcqRel);
        self.severities.fetch_or(severities, Ordering::AcqRel);
    }

    /// (min, max) event time, (min, max) sequence number, severity-code bits.
    fn get(&self) -> ((i64, i64), (u64, u64), u32) {
        (
            (
                self.min_time.load(Ordering::Acquire),
                self.max_time.load(Ordering::Acquire),
            ),
            (
                self.min_seq.load(Ordering::Acquire),
                self.max_seq.load(Ordering::Acquire),
            ),
            self.severities.load(Ordering::Acquire),
        )
    }
}

fn severity_bit(s: Severity) -> u32 {
    1 << u32::from(s.as_u8().min(31))
}

/// Rows of one batch, on their way into chunks.
#[derive(Debug)]
enum Rows {
    Events(Vec<Event>),
    Columns(Box<EventColumns>),
}

impl Rows {
    fn len(&self) -> usize {
        match self {
            Rows::Events(e) => e.len(),
            Rows::Columns(c) => c.len(),
        }
    }

    fn into_events(self) -> Vec<Event> {
        match self {
            Rows::Events(e) => e,
            Rows::Columns(c) => c.into_events(),
        }
    }

    fn into_columns(self) -> Result<EventColumns> {
        match self {
            Rows::Events(e) => EventColumns::from_events(e),
            Rows::Columns(c) => Ok(*c),
        }
    }
}

/// Consecutive rows of one batch as columns, immutable. The vectors a query
/// can use as they are, are shared with it (`Arc`).
#[derive(Debug)]
pub(crate) struct PartColumns {
    pub(crate) seq: u64,
    /// Position of the first row within its batch.
    pub(crate) idx: u32,
    pub(crate) event_time: Arc<Vec<i64>>,
    pub(crate) ingest_time: Arc<Vec<i64>>,
    /// Severity codes.
    pub(crate) severity: Arc<Vec<u8>>,
    pub(crate) schema_version: Vec<u32>,
    pub(crate) service: Vec<Option<String>>,
    pub(crate) severity_text: Vec<Option<String>>,
    /// `service` and `severity_text` dictionary-encoded, when they repeat
    /// few values.
    pub(crate) service_dict: Option<StrColumn>,
    pub(crate) severity_text_dict: Option<StrColumn>,
    pub(crate) trace_id: Vec<Option<String>>,
    pub(crate) span_id: Vec<Option<String>>,
    pub(crate) event_id: Vec<Option<String>>,
    pub(crate) body: Arc<Vec<Option<Value>>>,
    pub(crate) attributes: Arc<Vec<BTreeMap<String, Value>>>,
    pub(crate) resource_attributes: Arc<Vec<BTreeMap<String, Value>>>,
}

/// One row of a small batch.
#[derive(Debug)]
pub(crate) struct Row {
    pub(crate) seq: u64,
    /// Position within its batch.
    pub(crate) idx: u32,
    pub(crate) event: Event,
}

#[derive(Debug)]
pub(crate) enum PartRows {
    /// Rows of small batches, written once each, in order.
    Slots(Box<[OnceLock<Row>]>),
    /// Consecutive rows of one batch, the first at position `idx` in it.
    Events {
        seq: u64,
        idx: u32,
        events: Vec<Event>,
    },
    Columns(Box<PartColumns>),
}

/// Consecutive rows of one chunk.
#[derive(Debug)]
pub(crate) struct Part {
    /// First row within the chunk.
    start: usize,
    /// Rows there is room for. The next part can start earlier: a larger
    /// batch ends a block.
    pub(crate) len: usize,
    zone: Zone,
    pub(crate) rows: PartRows,
}

/// Rows of one batch for one chunk, checked: storing them cannot fail.
struct Piece {
    len: usize,
    seq: u64,
    /// Position of the first row within its batch.
    idx: u32,
    time: (i64, i64),
    severities: u32,
    rows: PieceRows,
}

enum PieceRows {
    Events(Vec<Event>),
    Columns(Box<PartColumns>),
}

impl Piece {
    /// Fails when a row belongs to another tenant than `tenant`.
    fn new(tenant: &TenantId, seq: u64, idx: usize, rows: Rows) -> Result<Self> {
        let len = rows.len();
        let idx = u32::try_from(idx).unwrap_or(u32::MAX);
        let mixed = || Error::invalid_input("a batch holds events of one tenant");
        let mut time = (i64::MAX, i64::MIN);
        let mut severities = 0;
        let mut see = |t: i64, s: Severity| {
            time = (time.0.min(t), time.1.max(t));
            severities |= severity_bit(s);
        };
        let rows = if len < COLUMN_PART_ROWS {
            let e = rows.into_events();
            if e.iter().any(|e| e.tenant_id != *tenant) {
                return Err(mixed());
            }
            e.iter().for_each(|e| see(e.event_time, e.severity));
            PieceRows::Events(e)
        } else {
            let c = rows.into_columns()?;
            if c.tenant != *tenant {
                return Err(mixed());
            }
            let times = c.event_time.iter().zip(&c.severity);
            times.for_each(|(t, s)| see(*t, *s));
            let dict = |v: &[Option<String>]| dictionary(v.iter().map(Option::as_deref));
            PieceRows::Columns(Box::new(PartColumns {
                seq,
                idx,
                event_time: Arc::new(c.event_time),
                ingest_time: Arc::new(c.ingest_time),
                severity: Arc::new(c.severity.iter().map(|s| s.as_u8()).collect()),
                schema_version: c.schema_version,
                service_dict: dict(&c.service),
                severity_text_dict: dict(&c.severity_text),
                service: c.service,
                severity_text: c.severity_text,
                trace_id: c.trace_id,
                span_id: c.span_id,
                event_id: c.event_id,
                body: Arc::new(c.body),
                attributes: Arc::new(c.attributes),
                resource_attributes: Arc::new(c.resource_attributes),
            }))
        };
        Ok(Self {
            len,
            seq,
            idx,
            time,
            severities,
            rows,
        })
    }
}

fn unpublished() -> Error {
    Error::internal("memtable row below the published count is missing")
}

fn taken() -> Error {
    Error::internal("memtable row written twice")
}

impl Part {
    /// The part's row `r` as `(seq, idx, event)` of `tenant` (clones the
    /// values).
    fn row(&self, tenant: &TenantId, r: usize) -> Result<(u64, u32, Event)> {
        let c = match &self.rows {
            PartRows::Slots(s) => {
                let row = s[r].get().ok_or_else(unpublished)?;
                return Ok((row.seq, row.idx, row.event.clone()));
            }
            PartRows::Events { seq, idx, events } => {
                return Ok((*seq, idx.saturating_add(r as u32), events[r].clone()));
            }
            PartRows::Columns(c) => c,
        };
        let sev = c.severity[r];
        let event = Event {
            event_time: c.event_time[r],
            ingest_time: c.ingest_time[r],
            tenant_id: tenant.clone(),
            service: c.service[r].clone(),
            severity: Severity::from_u8(sev)
                .ok_or_else(|| Error::internal(format!("invalid severity {sev} in memtable")))?,
            severity_text: c.severity_text[r].clone(),
            body: c.body[r].clone(),
            trace_id: c.trace_id[r].clone(),
            span_id: c.span_id[r].clone(),
            event_id: c.event_id[r].clone(),
            attributes: c.attributes[r].clone(),
            resource_attributes: c.resource_attributes[r].clone(),
            schema_version: c.schema_version[r],
        };
        Ok((c.seq, c.idx.saturating_add(r as u32), event))
    }

    /// Append the part's rows `rows`, which belong to `tenant`, to `out`
    /// (nothing is cloned).
    fn row_refs<'a>(
        &'a self,
        tenant: &'a TenantId,
        rows: Range<usize>,
        out: &mut Vec<RowRef<'a>>,
    ) -> Result<()> {
        let mut push = |seq, idx, event: &'a Event| {
            let event = EventRef {
                tenant_id: tenant,
                ..EventRef::from(event)
            };
            out.push(RowRef { seq, idx, event });
        };
        let c = match &self.rows {
            PartRows::Slots(s) => {
                for row in &s[rows] {
                    let row = row.get().ok_or_else(unpublished)?;
                    push(row.seq, row.idx, &row.event);
                }
                return Ok(());
            }
            PartRows::Events { seq, idx, events } => {
                for r in rows {
                    push(*seq, idx.saturating_add(r as u32), &events[r]);
                }
                return Ok(());
            }
            PartRows::Columns(c) => c,
        };
        for r in rows {
            let sev = c.severity[r];
            let event = EventRef {
                event_time: c.event_time[r],
                ingest_time: c.ingest_time[r],
                tenant_id: tenant,
                service: c.service[r].as_deref(),
                severity: Severity::from_u8(sev).ok_or_else(|| {
                    Error::internal(format!("invalid severity {sev} in memtable"))
                })?,
                severity_text: c.severity_text[r].as_deref(),
                body: c.body[r].as_ref(),
                trace_id: c.trace_id[r].as_deref(),
                span_id: c.span_id[r].as_deref(),
                event_id: c.event_id[r].as_deref(),
                attributes: &c.attributes[r],
                resource_attributes: &c.resource_attributes[r],
                schema_version: c.schema_version[r],
            };
            out.push(RowRef {
                seq: c.seq,
                idx: c.idx.saturating_add(r as u32),
                event,
            });
        }
        Ok(())
    }

    /// Zone statistics, as [`Chunk::zone`]; those of a part whose rows are
    /// all visible are exact.
    pub(crate) fn zone(&self) -> ((i64, i64), (u64, u64), u32) {
        self.zone.get()
    }

    /// Smallest and largest sequence number of the part's rows `rows`.
    pub(crate) fn seqs(&self, rows: Range<usize>) -> (u64, u64) {
        match &self.rows {
            _ if rows.len() == self.len => self.zone().1,
            PartRows::Slots(s) => {
                let seqs = || {
                    s[rows.clone()]
                        .iter()
                        .filter_map(OnceLock::get)
                        .map(|r| r.seq)
                };
                (seqs().min().unwrap_or(u64::MAX), seqs().max().unwrap_or(0))
            }
            PartRows::Events { seq, .. } => (*seq, *seq),
            PartRows::Columns(c) => (c.seq, c.seq),
        }
    }

    /// Whether the part is scanned on its own (its columns can be shared).
    fn is_window(&self) -> bool {
        matches!(self.rows, PartRows::Columns(_))
    }
}

/// One column chunk: `cap` rows, written once each.
#[derive(Debug)]
pub struct Chunk {
    /// Index of this chunk's first row within the tenant.
    start: usize,
    cap: usize,
    /// The parts, in row order.
    parts: Box<[OnceLock<Box<Part>>]>,
    /// Whether any part is kept as columns.
    has_columns: AtomicBool,
    zone: Zone,
}

/// Column `$f` of row `$i` of chunk `$c`, by reference.
macro_rules! cell {
    ($c:expr, $i:expr, $f:ident) => {
        $c.at($i).and_then(|(p, r)| match &p.rows {
            PartRows::Slots(s) => s[r].get().map(|r| &r.event.$f).ok_or_else(unpublished),
            PartRows::Events { events, .. } => Ok(&events[r].$f),
            PartRows::Columns(c) => Ok(&c.$f[r]),
        })
    };
}

impl Chunk {
    fn new(start: usize, cap: usize) -> Self {
        // A run of small batches, which a part of its own ends, takes at most
        // five blocks more than its rows fill.
        let full = cap / BLOCK_ROWS;
        let parts = full + 5 * (full + 1);
        Self {
            start,
            cap,
            parts: (0..parts).map(|_| OnceLock::new()).collect(),
            has_columns: AtomicBool::new(false),
            zone: Zone::new(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Capacity of the chunk after this one.
    fn next_cap(&self) -> usize {
        (self.cap * 2).min(MAX_CHUNK_ROWS)
    }

    /// Store `rows` as part number `n`, from row `start` on.
    fn add(&self, n: usize, start: usize, len: usize, rows: PartRows) -> Result<&Part> {
        let slot = self.parts.get(n).ok_or_else(taken)?;
        let zone = Zone::new();
        let part = Part {
            start,
            len,
            zone,
            rows,
        };
        slot.set(Box::new(part)).map_err(|_| taken())?;
        slot.get().map(|p| &**p).ok_or_else(unpublished)
    }

    /// Store `piece` behind the rows written so far and widen the zone maps.
    /// The writer publishes the rows afterwards.
    fn push(&self, tail: &mut Tail, piece: Piece) -> Result<()> {
        let (seq, start, len) = (piece.seq, tail.rows - self.start, piece.len);
        self.zone.widen(piece.time, seq, piece.severities);
        let rows = match piece.rows {
            PieceRows::Events(events) if len < BLOCK_ROWS => {
                return self.fill(tail, seq, piece.idx, events);
            }
            PieceRows::Events(mut events) => {
                events.shrink_to_fit();
                let idx = piece.idx;
                PartRows::Events { seq, idx, events }
            }
            PieceRows::Columns(c) => {
                self.has_columns.store(true, Ordering::Relaxed);
                PartRows::Columns(c)
            }
        };
        let part = self.add(tail.parts, start, len, rows)?;
        part.zone.widen(piece.time, seq, piece.severities);
        tail.parts += 1;
        tail.rows += len;
        tail.small = 0;
        Ok(())
    }

    /// Store `events`, the first at position `idx` in its batch, in the open
    /// block and new ones.
    fn fill(&self, tail: &mut Tail, seq: u64, idx: u32, events: Vec<Event>) -> Result<()> {
        let last = tail.parts.checked_sub(1).and_then(|n| self.parts[n].get());
        let mut block = last.map(|p| &**p);
        for (k, event) in events.into_iter().enumerate() {
            let row = tail.rows - self.start;
            let open = block.and_then(|p| match &p.rows {
                PartRows::Slots(s) => Some((p, s.get(row - p.start)?)),
                _ => None,
            });
            let (part, slot) = match open {
                Some(o) => o,
                None => {
                    let len = tail.small.clamp(FIRST_BLOCK_ROWS, BLOCK_ROWS);
                    let len = len.min(self.cap - row);
                    let slots = (0..len).map(|_| OnceLock::new()).collect();
                    let p = self.add(tail.parts, row, len, PartRows::Slots(slots))?;
                    tail.parts += 1;
                    let PartRows::Slots(s) = &p.rows else {
                        return Err(unpublished());
                    };
                    (p, &s[0])
                }
            };
            block = Some(part);
            let time = event.event_time;
            let severity = severity_bit(event.severity);
            part.zone.widen((time, time), seq, severity);
            let idx = idx.saturating_add(k as u32);
            slot.set(Row { seq, idx, event }).map_err(|_| taken())?;
            tail.rows += 1;
            tail.small += 1;
        }
        Ok(())
    }

    /// The part of row `i` and the row's position in it.
    fn at(&self, i: usize) -> Result<(&Part, usize)> {
        self.parts(i..i + 1)
            .next()
            .map(|(p, r)| (p, r.start))
            .ok_or_else(unpublished)
    }

    /// The number of the part that holds row `row`, if any does.
    pub(crate) fn part_number(&self, row: usize) -> usize {
        let upto = |p: &OnceLock<Box<Part>>| p.get().is_some_and(|p| p.start <= row);
        self.parts.partition_point(upto).saturating_sub(1)
    }

    /// The parts holding rows `rows`, with the range of each part's rows
    /// inside it; none if the first row is not there.
    fn parts(&self, rows: Range<usize>) -> impl Iterator<Item = (&Part, Range<usize>)> {
        self.parts_from(self.part_number(rows.start), rows)
    }

    /// [`Self::parts`], given the number `next` of the first one.
    pub(crate) fn parts_from(
        &self,
        mut next: usize,
        rows: Range<usize>,
    ) -> impl Iterator<Item = (&Part, Range<usize>)> {
        let mut at = rows.start;
        std::iter::from_fn(move || {
            let p = self.parts.get(next)?.get()?;
            next += 1;
            // Any part after `p` that is there by now ends it.
            let end = match self.parts.get(next).and_then(OnceLock::get) {
                Some(q) => q.start,
                None => p.start + p.len,
            };
            let from = at;
            at = end.min(rows.end);
            (from < at).then(|| (&**p, from - p.start..at - p.start))
        })
    }

    /// Split the first `n` rows into scan windows of at most `max` rows:
    /// each part with shareable columns on its own, the rows between them
    /// together (whatever part they are in).
    pub(crate) fn windows(&self, n: usize, max: usize) -> impl Iterator<Item = Range<usize>> + '_ {
        // Without such a part (small batches only) no part is looked at.
        let columns = self.has_columns.load(Ordering::Relaxed);
        let mut parts = self.parts(0..if columns { n } else { 0 }).peekable();
        let mut rest = 0..if columns { 0 } else { n };
        let mut end = rest.end;
        std::iter::from_fn(move || {
            if rest.is_empty() {
                if end == n {
                    return None;
                }
                // Rows without a part are a window too: reading it fails.
                rest = end..n;
                if let Some((p, r)) = parts.next() {
                    rest.end = p.start + r.end;
                    if !p.is_window() {
                        while let Some((q, r)) = parts.next_if(|(q, _)| !q.is_window()) {
                            rest.end = q.start + r.end;
                        }
                    }
                }
                end = rest.end;
            }
            let from = rest.start;
            rest.start = rest.end.min(from.saturating_add(max));
            Some(from..rest.start)
        })
    }

    fn id(&self, i: usize) -> (u64, u32) {
        self.at(i).map_or((0, 0), |(p, r)| match &p.rows {
            PartRows::Slots(s) => s[r].get().map_or((0, 0), |r| (r.seq, r.idx)),
            PartRows::Events { seq, idx, .. } => (*seq, idx.saturating_add(r as u32)),
            PartRows::Columns(c) => (c.seq, c.idx.saturating_add(r as u32)),
        })
    }

    pub fn seq(&self, i: usize) -> u64 {
        self.id(i).0
    }

    pub fn idx(&self, i: usize) -> u32 {
        self.id(i).1
    }

    pub fn event_time(&self, i: usize) -> i64 {
        cell!(self, i, event_time).map_or(0, |t| *t)
    }

    pub fn ingest_time(&self, i: usize) -> i64 {
        cell!(self, i, ingest_time).map_or(0, |t| *t)
    }

    pub fn severity(&self, i: usize) -> u8 {
        self.at(i).map_or(0, |(p, r)| match &p.rows {
            PartRows::Slots(s) => s[r].get().map_or(0, |r| r.event.severity.as_u8()),
            PartRows::Events { events, .. } => events[r].severity.as_u8(),
            PartRows::Columns(c) => c.severity[r],
        })
    }

    pub fn schema_version(&self, i: usize) -> u32 {
        cell!(self, i, schema_version).map_or(0, |v| *v)
    }

    pub fn service(&self, i: usize) -> Result<&Option<String>> {
        cell!(self, i, service)
    }

    pub fn severity_text(&self, i: usize) -> Result<&Option<String>> {
        cell!(self, i, severity_text)
    }

    pub fn trace_id(&self, i: usize) -> Result<&Option<String>> {
        cell!(self, i, trace_id)
    }

    pub fn span_id(&self, i: usize) -> Result<&Option<String>> {
        cell!(self, i, span_id)
    }

    pub fn event_id(&self, i: usize) -> Result<&Option<String>> {
        cell!(self, i, event_id)
    }

    pub fn body(&self, i: usize) -> Result<&Option<Value>> {
        cell!(self, i, body)
    }

    pub fn attributes(&self, i: usize) -> Result<&BTreeMap<String, Value>> {
        cell!(self, i, attributes)
    }

    pub fn resource_attributes(&self, i: usize) -> Result<&BTreeMap<String, Value>> {
        cell!(self, i, resource_attributes)
    }

    /// Zone statistics: (min, max) event time, (min, max) sequence number,
    /// and the severity-code bit set. Empty chunks report `min > max`.
    pub fn zone(&self) -> ((i64, i64), (u64, u64), u32) {
        self.zone.get()
    }

    /// Row `i` as an event (clones the values).
    pub fn event(&self, tenant: &TenantId, i: usize) -> Result<Event> {
        let (p, r) = self.at(i)?;
        Ok(p.row(tenant, r)?.2)
    }
}

/// Where the next row of a tenant goes.
#[derive(Debug, Default)]
struct Tail {
    /// Rows written.
    rows: usize,
    /// Parts in the last chunk.
    parts: usize,
    /// Rows written to blocks since the last part of its own.
    small: usize,
}

/// One tenant's rows.
#[derive(Debug)]
struct TenantMem {
    /// Serializes appends.
    writer: Mutex<Tail>,
    chunks: RwLock<Vec<Arc<Chunk>>>,
    /// Rows visible to readers (`Release` after a whole batch).
    published: AtomicUsize,
}

impl TenantMem {
    fn new() -> Self {
        Self {
            writer: Mutex::default(),
            chunks: RwLock::new(Vec::new()),
            published: AtomicUsize::new(0),
        }
    }

    /// Append a batch (sequence `seq`) and publish it as one unit.
    fn append(&self, tenant: &TenantId, seq: u64, rows: Rows) -> Result<()> {
        let mut tail = self.writer.lock();
        let mut chunk: Option<Arc<Chunk>> = self.chunks.read().last().cloned();
        // Where the batch is cut: at chunk ends and at the largest part.
        let total = rows.len();
        let mut end = chunk.as_ref().map_or(0, |c| c.start + c.cap);
        let mut next_cap = chunk.as_ref().map_or(FIRST_CHUNK_ROWS, |c| c.next_cap());
        let mut cuts = Vec::new();
        let mut at = 0;
        while at < total {
            if tail.rows + at == end {
                end += next_cap;
                next_cap = (next_cap * 2).min(MAX_CHUNK_ROWS);
            }
            cuts.push(at);
            at += (total - at).min(end - tail.rows - at).min(MAX_PART_ROWS);
        }
        let mut pieces = Vec::with_capacity(cuts.len());
        if cuts.len() > 1 {
            // From the back, so that each row moves once.
            let mut events = rows.into_events();
            for &cut in cuts[1..].iter().rev() {
                pieces.push(Rows::Events(events.split_off(cut)));
            }
            pieces.push(Rows::Events(events));
            pieces.reverse();
        } else {
            pieces.push(rows);
        }
        // Everything that can fail comes before the first row is stored.
        let mut parts = Vec::with_capacity(cuts.len());
        for (idx, piece) in cuts.into_iter().zip(pieces) {
            parts.push(Piece::new(tenant, seq, idx, piece)?);
        }
        for piece in parts {
            let c = match &chunk {
                Some(c) if tail.rows < c.start + c.cap => Arc::clone(c),
                prev => {
                    let cap = prev.as_ref().map_or(FIRST_CHUNK_ROWS, |p| p.next_cap());
                    let c = Arc::new(Chunk::new(tail.rows, cap));
                    self.chunks.write().push(Arc::clone(&c));
                    tail.parts = 0;
                    chunk = Some(Arc::clone(&c));
                    c
                }
            };
            c.push(&mut tail, piece)?;
        }
        // Everything above happens-before a reader that loads this count.
        self.published.store(tail.rows, Ordering::Release);
        Ok(())
    }

    fn view(&self) -> (Vec<Arc<Chunk>>, usize) {
        let rows = self.published.load(Ordering::Acquire);
        // Chunks are pushed before the rows they hold are published.
        (self.chunks.read().clone(), rows)
    }
}

/// Rows of one tenant visible at one instant: chunk pointers and a count.
#[derive(Debug, Clone)]
pub struct MemView {
    tenant: TenantId,
    chunks: Vec<Arc<Chunk>>,
    rows: usize,
}

impl MemView {
    pub fn tenant(&self) -> &TenantId {
        &self.tenant
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    /// (chunk, visible rows in it), in insertion order.
    pub fn chunks(&self) -> impl Iterator<Item = (&Arc<Chunk>, usize)> {
        self.chunks
            .iter()
            .map(move |c| (c, self.rows.saturating_sub(c.start).min(c.cap)))
            .filter(|(_, n)| *n > 0)
    }

    /// Every visible row as `(seq, idx, event)` (clones the values).
    pub fn materialize(&self) -> Result<Vec<(u64, u32, Event)>> {
        let mut out = Vec::with_capacity(self.rows);
        for (p, rows) in self.chunks().flat_map(|(c, n)| c.parts(0..n)) {
            for r in rows {
                out.push(p.row(&self.tenant, r)?);
            }
        }
        if out.len() != self.rows {
            return Err(unpublished());
        }
        Ok(out)
    }

    /// Every visible row in insertion order, borrowed from the chunks
    /// (flush).
    pub fn row_refs(&self) -> Result<Vec<RowRef<'_>>> {
        let mut out = Vec::with_capacity(self.rows);
        for (p, rows) in self.chunks().flat_map(|(c, n)| c.parts(0..n)) {
            p.row_refs(&self.tenant, rows, &mut out)?;
        }
        if out.len() != self.rows {
            return Err(unpublished());
        }
        Ok(out)
    }

    /// Largest sequence number visible (0 when empty).
    pub fn max_seq(&self) -> u64 {
        self.chunks()
            .flat_map(|(c, n)| c.parts(0..n))
            .map(|(p, r)| p.seqs(r).1)
            .max()
            .unwrap_or(0)
    }
}

#[derive(Debug, Default)]
struct Stats {
    rows: usize,
    bytes: usize,
    tenant_bytes: HashMap<TenantId, usize>,
    /// Idempotency metadata of batches in this memtable, per tenant.
    metas: HashMap<TenantId, Vec<BatchMeta>>,
    first_insert: Option<Instant>,
}

/// A memtable: active (being appended to) or frozen (read-only, awaiting
/// flush; the engine stops appending before it freezes one).
#[derive(Debug, Default)]
pub struct Memtable {
    tenants: RwLock<HashMap<TenantId, Arc<TenantMem>>>,
    stats: Mutex<Stats>,
}

/// An immutable memtable awaiting flush.
#[derive(Debug)]
pub struct FrozenMemtable {
    mem: Arc<Memtable>,
    pub metas: HashMap<TenantId, Vec<BatchMeta>>,
    pub tenant_bytes: HashMap<TenantId, usize>,
    pub rows: usize,
    pub bytes: usize,
    /// Every WAL sequence number <= this is contained in this memtable or an
    /// older (frozen or flushed) one.
    pub through_seq: u64,
}

impl Memtable {
    pub fn new() -> Self {
        Self::default()
    }

    fn tenant_mem(&self, t: &TenantId) -> Arc<TenantMem> {
        if let Some(m) = self.tenants.read().get(t) {
            return Arc::clone(m);
        }
        Arc::clone(
            self.tenants
                .write()
                .entry(t.clone())
                .or_insert_with(|| Arc::new(TenantMem::new())),
        )
    }

    /// Insert a committed batch (one tenant) atomically. Its size is
    /// [`batch_bytes`].
    pub fn insert_batch(
        &self,
        seq: u64,
        events: Vec<Event>,
        meta: Option<BatchMeta>,
    ) -> Result<()> {
        let bytes = batch_bytes(&events);
        self.insert_sized(seq, events, bytes, meta)
    }

    /// [`Memtable::insert_batch`] for a caller that knows the batch's
    /// [`batch_bytes`].
    pub fn insert_sized(
        &self,
        seq: u64,
        events: Vec<Event>,
        bytes: usize,
        meta: Option<BatchMeta>,
    ) -> Result<()> {
        let tenant = events
            .first()
            .map(|e| e.tenant_id.clone())
            .ok_or_else(|| Error::invalid_input("a batch needs at least one event"))?;
        self.insert(seq, tenant, Rows::Events(events), bytes, meta)
    }

    /// Insert a committed batch given as columns (WAL replay, no row
    /// intermediate).
    pub fn insert_columns(
        &self,
        seq: u64,
        cols: EventColumns,
        meta: Option<BatchMeta>,
    ) -> Result<()> {
        if cols.is_empty() {
            return Ok(());
        }
        let bytes = columns_bytes(&cols);
        self.insert(
            seq,
            cols.tenant.clone(),
            Rows::Columns(Box::new(cols)),
            bytes,
            meta,
        )
    }

    fn insert(
        &self,
        seq: u64,
        tenant: TenantId,
        rows: Rows,
        bytes: usize,
        meta: Option<BatchMeta>,
    ) -> Result<()> {
        let n = rows.len();
        self.tenant_mem(&tenant).append(&tenant, seq, rows)?;
        let mut s = self.stats.lock();
        s.first_insert.get_or_insert_with(Instant::now);
        s.rows += n;
        s.bytes += bytes;
        *s.tenant_bytes.entry(tenant.clone()).or_insert(0) += bytes;
        if let Some(m) = meta {
            s.metas.entry(tenant).or_default().push(m);
        }
        Ok(())
    }

    pub fn rows(&self) -> usize {
        self.stats.lock().rows
    }

    pub fn bytes(&self) -> usize {
        self.stats.lock().bytes
    }

    pub fn is_empty(&self) -> bool {
        self.stats.lock().rows == 0
    }

    /// Age of the oldest unflushed row.
    pub fn age(&self) -> Option<std::time::Duration> {
        self.stats.lock().first_insert.map(|t| t.elapsed())
    }

    /// Approximate in-memory bytes held for `tenant`.
    pub fn tenant_bytes(&self, tenant: &TenantId) -> usize {
        self.stats
            .lock()
            .tenant_bytes
            .get(tenant)
            .copied()
            .unwrap_or(0)
    }

    /// The tenant's rows visible now (O(chunks)).
    pub fn view(&self, tenant: &TenantId) -> Option<MemView> {
        let m = Arc::clone(self.tenants.read().get(tenant)?);
        let (chunks, rows) = m.view();
        (rows > 0).then(|| MemView {
            tenant: tenant.clone(),
            chunks,
            rows,
        })
    }

    /// Tenants with rows, sorted.
    pub fn tenants(&self) -> Vec<TenantId> {
        let mut v: Vec<TenantId> = self.tenants.read().keys().cloned().collect();
        v.sort();
        v
    }
}

impl FrozenMemtable {
    /// Freeze `mem` (O(tenants): copies its counters). The caller has
    /// stopped appending to it.
    pub fn new(mem: Arc<Memtable>, through_seq: u64) -> Self {
        let (rows, bytes, tenant_bytes, metas) = {
            let s = mem.stats.lock();
            (s.rows, s.bytes, s.tenant_bytes.clone(), s.metas.clone())
        };
        Self {
            mem,
            metas,
            tenant_bytes,
            rows,
            bytes,
            through_seq,
        }
    }

    pub fn tenants(&self) -> Vec<TenantId> {
        self.mem.tenants()
    }

    pub fn view(&self, tenant: &TenantId) -> Option<MemView> {
        self.mem.view(tenant)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::collections::BTreeSet;

    use stratadb_schema::column::ColumnId;

    use super::*;
    use crate::scan::{ColumnRequest, MemChunk, ScanSource};

    fn ev(t: &TenantId, i: i64) -> Event {
        let mut e = Event::new(t.clone(), 1_000 + i, 2_000 + i);
        e.service = (i % 2 == 0).then(|| format!("svc{}", i % 3));
        e.body = Some(Value::String(format!("row {i}")));
        e.severity = if i % 5 == 0 {
            Severity::Error
        } else {
            Severity::Info
        };
        e.severity_text = (i % 3 == 0).then(|| format!("sev{i}"));
        e.trace_id = (i % 4 != 0).then(|| format!("trace{i}"));
        e.span_id = (i % 5 != 0).then(|| format!("span{i}"));
        e.event_id = (i % 7 == 0).then(|| format!("event{i}"));
        e.attributes.insert("k".into(), Value::Int(i));
        e.resource_attributes.insert("r".into(), Value::Int(-i));
        e.schema_version = 1 + i as u32 % 2;
        e
    }

    #[test]
    fn rows_round_trip_across_growing_chunks() {
        let m = Memtable::new();
        let t = TenantId::new("a").unwrap();
        let mut want = Vec::new();
        let mut seq = 1;
        let mut i = 0;
        // Batches of varied size crossing several chunk boundaries.
        for n in [1usize, 63, 2, 200, 1000, 5000] {
            let evs: Vec<Event> = (0..n)
                .map(|_| {
                    i += 1;
                    ev(&t, i)
                })
                .collect();
            for (j, e) in evs.iter().enumerate() {
                want.push((seq, j as u32, e.clone()));
            }
            m.insert_batch(seq, evs, None).unwrap();
            seq += 1;
        }
        let v = m.view(&t).unwrap();
        assert_eq!(v.rows(), want.len());
        assert_eq!(v.materialize().unwrap(), want);
        let refs = v.row_refs().unwrap();
        assert_eq!(refs.len(), want.len());
        for (r, (seq, idx, e)) in refs.iter().zip(&want) {
            assert_eq!((r.seq, r.idx), (*seq, *idx));
            assert_eq!(format!("{:?}", r.event), format!("{:?}", EventRef::from(e)));
        }
        let caps: Vec<usize> = v.chunks().map(|(c, _)| c.capacity()).collect();
        assert_eq!(&caps[..4], &[64, 128, 256, 512]);
        assert!(caps.iter().all(|c| *c <= MAX_CHUNK_ROWS));
        assert_eq!(v.max_seq(), seq - 1);
        assert_eq!(m.rows(), want.len());
        assert_eq!(
            m.bytes(),
            want.iter().map(|w| row_bytes(&w.2)).sum::<usize>()
        );
        // Zone maps.
        let (c, _) = v.chunks().next().unwrap();
        let ((lo, hi), (slo, shi), sev) = c.zone();
        assert_eq!((lo, hi, slo, shi), (1_001, 1_064, 1, 2));
        assert_ne!(sev & (1 << Severity::Error.as_u8()), 0);
        assert_eq!(sev & (1 << Severity::Fatal.as_u8()), 0);
        assert!(m.view(&TenantId::new("other").unwrap()).is_none());
    }

    #[test]
    fn columns_and_rows_insert_identically() {
        let t = TenantId::new("a").unwrap();
        let evs: Vec<Event> = (0..300).map(|i| ev(&t, i)).collect();
        let (a, b) = (Memtable::new(), Memtable::new());
        a.insert_batch(7, evs.clone(), None).unwrap();
        b.insert_columns(7, EventColumns::from_events(evs).unwrap(), None)
            .unwrap();
        assert_eq!(a.bytes(), b.bytes());
        assert_eq!(
            a.view(&t).unwrap().materialize().unwrap(),
            b.view(&t).unwrap().materialize().unwrap()
        );
    }

    /// Parts end at chunk ends and at the largest part; windows cover every
    /// row once, in order, and never mix a part of columns with others.
    #[test]
    fn windows_cover_the_rows_and_follow_the_parts() {
        let m = Memtable::new();
        let t = TenantId::new("a").unwrap();
        let mut rows = 0;
        for (seq, n) in (1..).zip([3usize, 1, 60, 10, 64, 200, 63, 5, 5, 9000, 2, 700]) {
            let evs = (rows..rows + n).map(|i| ev(&t, i as i64)).collect();
            m.insert_batch(seq, evs, None).unwrap();
            rows += n;
        }
        let v = m.view(&t).unwrap();
        for max in [1, 7, 64, 1000, MAX_PART_ROWS, usize::MAX] {
            let mut next = 0;
            for (c, n) in v.chunks() {
                assert_eq!(c.start, next);
                let mut at = 0;
                for w in c.windows(n, max) {
                    assert_eq!(w.start, at);
                    assert!(!w.is_empty() && w.len() <= max);
                    let parts: Vec<_> = c.parts(w.clone()).collect();
                    assert_eq!(parts.iter().map(|(_, r)| r.len()).sum::<usize>(), w.len());
                    assert!(parts.len() == 1 || parts.iter().all(|(p, _)| !p.is_window()));
                    if max >= MAX_PART_ROWS && parts[0].0.is_window() {
                        assert_eq!(parts[0].0.len, w.len(), "a whole part");
                    }
                    at = w.end;
                }
                assert_eq!(at, n);
                for (p, _) in c.parts(0..n) {
                    assert!(p.len <= MAX_PART_ROWS);
                    assert_eq!(p.is_window(), p.len >= COLUMN_PART_ROWS);
                }
                next += n;
            }
            assert_eq!(next, rows);
        }
        // Row access agrees with the materialized rows.
        let all = v.materialize().unwrap();
        for (c, n) in v.chunks() {
            for i in 0..n {
                let (seq, idx, e) = &all[c.start + i];
                assert_eq!((c.seq(i), c.idx(i)), (*seq, *idx));
                assert_eq!(c.event_time(i), e.event_time);
                assert_eq!(c.severity(i), e.severity.as_u8());
                assert_eq!(c.service(i).unwrap(), &e.service);
                assert_eq!(&c.event(&t, i).unwrap(), e);
            }
            // Rows not written yet are refused, never made up.
            if n < c.capacity() {
                assert!(c.service(n).is_err() && c.event(&t, n).is_err());
                // A window has them, and reading it fails.
                let w = c.windows(n + 1, usize::MAX).last().unwrap();
                assert_eq!(w.end, n + 1);
                assert!(!readable(&t, c, w));
            }
        }
    }

    /// What a row slot holds besides the event is what a row is charged for.
    #[test]
    fn a_row_slot_is_charged_in_full() {
        let slot = std::mem::size_of::<OnceLock<Row>>();
        assert!(slot <= std::mem::size_of::<Event>() + ROW_OVERHEAD);
    }

    /// Small batches fill blocks one after the other, and no mix of batch
    /// sizes needs more parts than a chunk has room for.
    #[test]
    fn small_batches_share_blocks() {
        let t = TenantId::new("a").unwrap();
        let (b, c) = (BLOCK_ROWS, COLUMN_PART_ROWS);
        for sizes in [
            &[1][..],
            &[7],
            &[1, b],
            &[5, b],
            &[9, b],
            &[17, b],
            &[33, b],
            &[b - 1, 2, b],
            &[33, c],
            &[c - 1, c, 2],
        ] {
            let m = Memtable::new();
            let mut rows = 0;
            for (seq, n) in (1..).zip(sizes.iter().cycle()) {
                if rows > 20_000 {
                    break;
                }
                m.insert_batch(seq, (0..*n as i64).map(|i| ev(&t, i)).collect(), None)
                    .unwrap();
                rows += n;
            }
            let v = m.view(&t).unwrap();
            assert_eq!(v.materialize().unwrap().len(), rows);
            for (c, n) in v.chunks() {
                let parts = c.parts(0..n).count();
                assert!(parts <= c.parts.len());
                if sizes.len() == 1 && c.start > 0 {
                    assert_eq!(parts, n.div_ceil(b), "{sizes:?}");
                }
            }
        }
    }

    /// A query pays a fixed cost per window, so small batches do not get a
    /// window each.
    #[test]
    fn small_batches_are_scanned_together() {
        let t = TenantId::new("a").unwrap();
        for batch in [1, 10, 64, 100, 250] {
            let m = Memtable::new();
            for seq in 0..(20_000 / batch) as u64 {
                let evs = (0..batch as i64).map(|i| ev(&t, i)).collect();
                m.insert_batch(seq + 1, evs, None).unwrap();
            }
            for (c, n) in m.view(&t).unwrap().chunks() {
                let windows = c.windows(n, MAX_PART_ROWS).count();
                assert_eq!(windows, n.div_ceil(MAX_PART_ROWS), "{batch} rows a batch");
            }
        }
    }

    fn readable(t: &TenantId, c: &Chunk, w: Range<usize>) -> bool {
        let none = BTreeSet::new();
        let req = ColumnRequest {
            columns: &[ColumnId::EventTime],
            attr_keys: &none,
            whole_attributes: false,
            resource_keys: &none,
            whole_resource: false,
            raw_attr_keys: &none,
            raw_resource_keys: &none,
            projection: false,
        };
        MemChunk::new(t, c, w.start, w.end).read(t, &req).is_ok()
    }

    /// A row that was not written is an error, whatever part comes first in
    /// its chunk.
    #[test]
    fn windows_past_the_rows_fail() {
        let m = Memtable::new();
        let t = TenantId::new("a").unwrap();
        // The first batch fills the chunks up to one that holds the others:
        // a part kept as rows, then one kept as columns.
        let columns = COLUMN_PART_ROWS + 6;
        for (seq, n) in (1..).zip([64 * 63, 3, columns]) {
            m.insert_batch(seq, (0..n as i64).map(|i| ev(&t, i)).collect(), None)
                .unwrap();
        }
        let v = m.view(&t).unwrap();
        let (c, n) = v.chunks().last().unwrap();
        assert_eq!(n, 3 + columns);
        assert_eq!(c.windows(n, usize::MAX).collect::<Vec<_>>(), [0..3, 3..n]);
        assert!(readable(&t, c, 0..3) && readable(&t, c, 3..n));
        for w in [n..n + 1, 1..n + 1, 3..n + 1, n + 5..n + 9] {
            assert!(!readable(&t, c, w.clone()), "{w:?}");
        }
        // Neither are the empty slots of a block that small batches opened.
        for seq in 4..9 {
            m.insert_batch(seq, vec![ev(&t, 0)], None).unwrap();
        }
        let v = m.view(&t).unwrap();
        let (c, n) = v.chunks().last().unwrap();
        assert_eq!(n, 3 + columns + 5);
        assert!(readable(&t, c, n - 5..n));
        for w in [n..n + 1, n - 1..n + 3, n - 5..n + 1] {
            assert!(!readable(&t, c, w.clone()), "{w:?}");
        }
    }

    #[test]
    fn a_large_mixed_batch_stores_nothing() {
        let m = Memtable::new();
        let (a, b) = (TenantId::new("a").unwrap(), TenantId::new("b").unwrap());
        let mut evs: Vec<Event> = (0..10_000).map(|i| ev(&a, i)).collect();
        evs[9_999] = ev(&b, 0);
        assert!(m.insert_batch(1, evs, None).is_err());
        assert!(m.is_empty() && m.view(&a).is_none());
        // The next batch is unaffected.
        m.insert_batch(2, vec![ev(&a, 7)], None).unwrap();
        assert_eq!(
            m.view(&a).unwrap().materialize().unwrap(),
            vec![(2, 0, ev(&a, 7))]
        );
    }

    #[test]
    fn concurrent_readers_see_whole_batches() {
        // Batches kept as rows, and as columns cut at chunk ends.
        for (rows, batches) in [(37, 400), (2 * COLUMN_PART_ROWS + 50, 40)] {
            readers_see_whole_batches(rows, batches);
        }
    }

    /// A reader running next to the writer sees whole batches only, in
    /// order, and never an unwritten row.
    fn readers_see_whole_batches(n: usize, batches: usize) {
        let m = Arc::new(Memtable::new());
        let t = TenantId::new("a").unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (m, t, stop) = (Arc::clone(&m), t.clone(), Arc::clone(&stop));
                std::thread::spawn(move || {
                    let mut checks = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        if let Some(v) = m.view(&t) {
                            assert_eq!(v.rows() % n, 0, "partial batch visible");
                            let rows = v.materialize().unwrap();
                            for (k, (seq, idx, e)) in rows.iter().enumerate() {
                                assert_eq!(*seq as usize, k / n + 1);
                                assert_eq!(*idx as usize, k % n);
                                assert_eq!(e.event_time, 1_000 + k as i64);
                            }
                            checks += 1;
                        }
                    }
                    checks
                })
            })
            .collect();
        let mut i = -1;
        for seq in 1..=batches as u64 {
            let evs: Vec<Event> = (0..n)
                .map(|_| {
                    i += 1;
                    ev(&t, i)
                })
                .collect();
            m.insert_batch(seq, evs, None).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let checks: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
        assert!(checks > 0);
        assert_eq!(m.view(&t).unwrap().rows(), batches * n);
    }

    #[test]
    fn mixed_tenant_batches_are_refused() {
        let m = Memtable::new();
        let (a, b) = (TenantId::new("a").unwrap(), TenantId::new("b").unwrap());
        assert!(m.insert_batch(1, vec![ev(&a, 1), ev(&b, 2)], None).is_err());
        assert!(m.insert_batch(1, vec![], None).is_err());
        assert!(m.is_empty());
    }
}
