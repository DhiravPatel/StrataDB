//! What the system tables of the query layer need from storage (ADR-0067):
//! the segments of a snapshot as plain facts ([`Snapshot::parts`]), and a
//! snapshot of a table that is not stored but built for one query
//! ([`Snapshot::built`]).

use super::*;
use crate::scan::ScanSource;

/// One committed segment, from metadata already in memory. It has no path:
/// queries return it to clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartInfo {
    pub id: u64,
    pub rows: u64,
    pub bytes: u64,
    /// Inclusive ranges of the rows.
    pub event_time: (i64, i64),
    pub seq: (u64, u64),
    pub format_version: u16,
    /// Kinds of index the file holds: `bloom`, `ngram`, `stats`, `sketch`.
    pub indexes: Vec<&'static str>,
    pub encrypted: bool,
    pub created_unix_ms: i64,
}

/// The rows of a table built for one query, and their memory.
#[derive(Debug, Clone)]
pub(super) struct Built {
    source: Arc<dyn ScanSource>,
    bytes: u64,
}

impl Snapshot {
    /// A snapshot of a table that is not stored: `source` holds all of its
    /// rows, in `bytes` of memory. It pins no segment and is not listed by
    /// [`Engine::snapshots`].
    pub fn built(tenant: TenantId, source: Arc<dyn ScanSource>, bytes: u64) -> Snapshot {
        let segments = Arc::default();
        let pin = Arc::<Pins>::default().register(&tenant, Arc::clone(&segments));
        Snapshot {
            tenant,
            segments,
            pin,
            memory: Vec::new(),
            built: Some(Built { source, bytes }),
        }
    }

    /// Memory of the rows of a [`Snapshot::built`] table (0 for stored
    /// tables), which its reader accounts for.
    pub fn built_bytes(&self) -> u64 {
        self.built.as_ref().map_or(0, |b| b.bytes)
    }

    pub(super) fn built_source(&self) -> Option<Arc<dyn ScanSource>> {
        self.built.as_ref().map(|b| Arc::clone(&b.source))
    }

    /// This snapshot's committed segments, by id.
    pub fn parts(&self) -> Vec<PartInfo> {
        self.segments.iter().map(|s| part(s)).collect()
    }
}

fn part(s: &SegmentHandle) -> PartInfo {
    let (e, f) = (&s.entry, s.reader.footer());
    let indexes = [
        (stratadb_segment::bloom::EXT_BLOOM, "bloom"),
        (stratadb_segment::ngram::EXT_NGRAM, "ngram"),
        (stratadb_segment::stats::EXT_STATS, "stats"),
        (stratadb_segment::sketch::EXT_SKETCH, "sketch"),
    ];
    PartInfo {
        id: e.id,
        rows: e.row_count,
        bytes: e.file_bytes,
        event_time: (e.min_event_time, e.max_event_time),
        seq: (e.min_seq, e.max_seq),
        format_version: e.segment_format_version,
        indexes: indexes
            .into_iter()
            .filter(|(tag, _)| f.extension(*tag).is_some())
            .map(|(_, name)| name)
            .collect(),
        encrypted: s.reader.is_sealed(),
        created_unix_ms: e.created_ms,
    }
}
