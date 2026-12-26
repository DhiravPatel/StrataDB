//! Rows of a whole segment held column by column, for compaction: every row
//! is needed, but only as an [`EventRef`], so no event is built per row.

use std::collections::BTreeMap;

use stratadb_common::{Error, Result, TenantId};
use stratadb_schema::column::StrColumn;
use stratadb_schema::{Severity, Value};

use crate::{ColumnData, ColumnId, EventRef, RowRef, SegmentReader};

/// Every column of one segment, decoded and validated like
/// [`SegmentReader::read_rows`].
#[derive(Debug)]
pub struct SegmentRows {
    tenant: TenantId,
    event_time: Vec<i64>,
    ingest_time: Vec<i64>,
    seq: Vec<u64>,
    idx: Vec<u32>,
    schema_version: Vec<u32>,
    severity: Vec<Severity>,
    service: StrColumn,
    severity_text: StrColumn,
    trace_id: StrColumn,
    span_id: StrColumn,
    event_id: StrColumn,
    body: Vec<Option<Value>>,
    attributes: Vec<BTreeMap<String, Value>>,
    resource_attributes: Vec<BTreeMap<String, Value>>,
}

impl SegmentRows {
    pub fn read(r: &SegmentReader) -> Result<Self> {
        let bad = |what: &str| Error::corruption(r.path().display().to_string(), what.to_owned());
        let ints = |id| r.read_column(id)?.into_ints();
        let strs = |id| match r.read_column(id)? {
            ColumnData::Strs(c) => Ok(c),
            _ => Err(Error::internal("column data is not strings")),
        };
        let u32s = |id, what| -> Result<Vec<u32>> {
            ints(id)?
                .into_iter()
                .map(|v| u32::try_from(v).map_err(|_| bad(what)))
                .collect()
        };
        let rows = Self {
            tenant: r.footer().tenant_id.clone(),
            event_time: ints(ColumnId::EventTime)?,
            ingest_time: ints(ColumnId::IngestTime)?,
            seq: ints(ColumnId::Seq)?
                .into_iter()
                .map(|v| u64::try_from(v).map_err(|_| bad("negative seq")))
                .collect::<Result<_>>()?,
            idx: u32s(ColumnId::Idx, "bad idx")?,
            schema_version: u32s(ColumnId::SchemaVersion, "bad schema version")?,
            severity: r
                .read_column(ColumnId::Severity)?
                .into_u8s()?
                .into_iter()
                .map(|v| Severity::from_u8(v).ok_or_else(|| bad("invalid severity")))
                .collect::<Result<_>>()?,
            service: strs(ColumnId::Service)?,
            severity_text: strs(ColumnId::SeverityText)?,
            trace_id: strs(ColumnId::TraceId)?,
            span_id: strs(ColumnId::SpanId)?,
            event_id: strs(ColumnId::EventId)?,
            body: r.read_column(ColumnId::Body)?.into_values()?,
            attributes: r.read_column(ColumnId::Attributes)?.into_maps()?,
            resource_attributes: r.read_column(ColumnId::ResourceAttributes)?.into_maps()?,
        };
        let lengths = [
            rows.event_time.len(),
            rows.ingest_time.len(),
            rows.seq.len(),
            rows.idx.len(),
            rows.schema_version.len(),
            rows.severity.len(),
            rows.service.len(),
            rows.severity_text.len(),
            rows.trace_id.len(),
            rows.span_id.len(),
            rows.event_id.len(),
            rows.body.len(),
            rows.attributes.len(),
            rows.resource_attributes.len(),
        ];
        if lengths
            .iter()
            .any(|n| Ok(*n) != usize::try_from(r.footer().row_count))
        {
            return Err(bad("column length differs from row_count"));
        }
        Ok(rows)
    }

    pub fn len(&self) -> usize {
        self.event_time.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The rows in stored order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = RowRef<'_>> {
        (0..self.len()).map(|i| RowRef {
            seq: self.seq[i],
            idx: self.idx[i],
            event: EventRef {
                event_time: self.event_time[i],
                ingest_time: self.ingest_time[i],
                tenant_id: &self.tenant,
                service: self.service.get(i),
                severity: self.severity[i],
                severity_text: self.severity_text.get(i),
                body: self.body[i].as_ref(),
                trace_id: self.trace_id.get(i),
                span_id: self.span_id.get(i),
                event_id: self.event_id.get(i),
                attributes: &self.attributes[i],
                resource_attributes: &self.resource_attributes[i],
                schema_version: self.schema_version[i],
            },
        })
    }
}
