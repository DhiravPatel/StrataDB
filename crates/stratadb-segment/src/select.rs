//! Chunk decoding for scans that know which rows they keep (late
//! materialization) and which forms they can read. Values of the selected
//! rows are decoded or, for strings, read in place; the others are stepped
//! over without allocating. A stepped-over value is validated exactly as
//! decoding would validate it ([`ChunkSteps`]), so a corrupt chunk fails the
//! read whichever rows were asked for.

use std::collections::BTreeMap;
use std::sync::Arc;

use stratadb_common::{Error, Result};
use stratadb_schema::codec::{decode_map, decode_value};
use stratadb_schema::column::{ColumnData, ColumnId, RawValues, Scope, StrBuilder};
use stratadb_schema::text::{ChunkSteps, RowPicker, TextColumn};
use stratadb_schema::Value;

use crate::columns::{decode_column, index_opt_values, Encoding};
use crate::{ColumnMeta, SegmentReader, ShreddedColumn};

/// What a caller will use of the columns it reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct Select<'a> {
    /// The rows used, strictly ascending (`None`: every row). The others
    /// read as missing.
    pub rows: Option<&'a [u32]>,
    /// Strings may be returned as text.
    pub text: bool,
}

/// A column read with [`Select`].
#[derive(Debug, Clone)]
pub enum Column {
    Data(ColumnData),
    /// Every value used is a string (only with [`Select::text`]).
    Text(TextColumn),
}

/// A shredded key for consumers of encoded values (group keys).
#[derive(Debug, Clone)]
pub enum Encoded {
    Values(RawValues),
    /// Every value used is a string (only with [`Select::text`]).
    Text(TextColumn),
}

fn check_rows(rows: usize, bytes: &[u8]) -> Result<()> {
    // Every encoding uses >= 1 byte per row.
    if rows > bytes.len() {
        return Err(Error::corruption("column", "row count exceeds chunk size"));
    }
    Ok(())
}

/// An `OptValue` chunk with only the selected rows decoded.
pub(crate) fn opt_values(bytes: &[u8], rows: usize, sel: &[u32]) -> Result<Vec<Option<Value>>> {
    check_rows(rows, bytes)?;
    let mut steps = ChunkSteps::new(bytes);
    let mut pick = RowPicker::new(Some(sel), rows)?;
    let mut out = Vec::with_capacity(rows);
    for row in 0..rows {
        let wanted = pick.take(row);
        out.push(match (steps.present()?, wanted) {
            (false, _) => None,
            (true, true) => Some(steps.decode(decode_value)?),
            (true, false) => {
                steps.skip_value()?;
                None
            }
        });
    }
    steps.finish()?;
    Ok(out)
}

/// An `OptStr` chunk with only the selected rows copied.
pub(crate) fn opt_strs(bytes: &[u8], rows: usize, sel: &[u32]) -> Result<ColumnData> {
    check_rows(rows, bytes)?;
    let mut steps = ChunkSteps::new(bytes);
    let mut pick = RowPicker::new(Some(sel), rows)?;
    let mut out = StrBuilder::with_capacity(rows, 0);
    for row in 0..rows {
        let wanted = pick.take(row);
        out.push(steps.opt_str()?.filter(|_| wanted).map(|(_, s)| s))?;
    }
    steps.finish()?;
    Ok(ColumnData::Strs(out.finish()))
}

/// Steps through a map's entries as `decode_map` does (count, key order,
/// key and value validity), handing each key to `value`, which must step
/// over or decode exactly the key's value.
#[inline]
fn walk_map<'b>(
    steps: &mut ChunkSteps<'b>,
    mut value: impl FnMut(&'b str, &mut ChunkSteps<'b>) -> Result<()>,
) -> Result<()> {
    let mut prev: Option<&str> = None;
    for _ in 0..steps.map_len()? {
        let k = steps.key()?;
        if prev.is_some_and(|p| k <= p) {
            return Err(Error::corruption(
                "map",
                "keys not strictly increasing (duplicate or unsorted key)",
            ));
        }
        prev = Some(k);
        value(k, steps)?;
    }
    Ok(())
}

/// Shredded keys by name, with a cheap test that rules most others out.
struct KeyIndex<'a> {
    /// `(key, position in the caller's list)`, sorted by key.
    keys: Vec<(&'a str, usize)>,
    /// Bit `min(len, 63)` is set when some key has that length.
    lengths: u64,
}

impl<'a> KeyIndex<'a> {
    fn new(keys: impl Iterator<Item = &'a str>) -> Self {
        let mut keys: Vec<(&str, usize)> = keys.enumerate().map(|(i, k)| (k, i)).collect();
        keys.sort_unstable();
        let lengths = keys.iter().fold(0, |m, (k, _)| m | 1u64 << k.len().min(63));
        Self { keys, lengths }
    }

    fn find(&self, key: &str) -> Option<usize> {
        if self.lengths & (1u64 << key.len().min(63)) == 0 {
            return None;
        }
        let i = self.keys.binary_search_by(|(k, _)| (*k).cmp(key)).ok()?;
        Some(self.keys[i].1)
    }
}

type Maps = Vec<BTreeMap<String, Value>>;

/// A `Map` chunk with only the selected rows decoded (the others are empty
/// maps), and every `(key, row)` of an unselected row whose key is also in
/// `index`: decoding would find such a key in both places.
fn map_rows(
    bytes: &[u8],
    rows: usize,
    sel: &[u32],
    index: &KeyIndex<'_>,
) -> Result<(Maps, Vec<(usize, u32)>)> {
    check_rows(rows, bytes)?;
    let mut steps = ChunkSteps::new(bytes);
    let mut pick = RowPicker::new(Some(sel), rows)?;
    let mut maps = Vec::with_capacity(rows);
    let mut both = Vec::new();
    for row in 0..rows {
        if pick.take(row) {
            maps.push(steps.decode(decode_map)?);
            continue;
        }
        walk_map(&mut steps, |k, steps| {
            if let Some(key) = index.find(k) {
                both.push((key, row as u32));
            }
            steps.skip_value()
        })?;
        maps.push(BTreeMap::new());
    }
    steps.finish()?;
    both.sort_unstable();
    Ok((maps, both))
}

/// `project_map_keys` for the selected rows (`keys` sorted, deduplicated).
#[allow(clippy::needless_range_loop)] // `out` is indexed by key, not row
fn project_rows(
    bytes: &[u8],
    rows: usize,
    keys: &[String],
    sel: &[u32],
) -> Result<Vec<Vec<Option<Value>>>> {
    check_rows(rows, bytes)?;
    let index = KeyIndex::new(keys.iter().map(String::as_str));
    let mut steps = ChunkSteps::new(bytes);
    let mut pick = RowPicker::new(Some(sel), rows)?;
    let mut out: Vec<Vec<Option<Value>>> = keys.iter().map(|_| vec![None; rows]).collect();
    for row in 0..rows {
        let wanted = pick.take(row);
        walk_map(&mut steps, |k, steps| {
            match index.find(k).filter(|_| wanted) {
                Some(i) => out[i][row] = Some(steps.decode(decode_value)?),
                None => steps.skip_value()?,
            }
            Ok(())
        })?;
    }
    steps.finish()?;
    Ok(out)
}

/// An `OptValue` chunk as text when `sel` allows and its selected values are
/// all strings, else as values.
fn values(buf: Vec<u8>, rows: usize, sel: &Select<'_>) -> Result<Column> {
    let buf = if sel.text {
        match TextColumn::from_opt_values(buf, rows, sel.rows)? {
            Ok(t) => return Ok(Column::Text(t)),
            Err(buf) => buf,
        }
    } else {
        buf
    };
    Ok(Column::Data(match sel.rows {
        Some(sel) => ColumnData::Values(Arc::new(opt_values(&buf, rows, sel)?)),
        None => decode_column(ColumnId::Body, Encoding::OptValue, &buf, rows)?,
    }))
}

/// The part of `both` ([`map_rows`]) about key `n`.
fn clashes(both: &[(usize, u32)], n: usize) -> &[(usize, u32)] {
    &both[both.partition_point(|b| b.0 < n)..both.partition_point(|b| b.0 <= n)]
}

/// Adds the selected values of a shredded key to their maps. `clash` holds
/// the unselected rows whose map has the key too. Returns whether some row
/// holds the key in both places.
fn merge_key(
    bytes: &[u8],
    maps: &mut Maps,
    sel: &[u32],
    key: &str,
    mut clash: &[(usize, u32)],
) -> Result<bool> {
    check_rows(maps.len(), bytes)?;
    let mut steps = ChunkSteps::new(bytes);
    let mut pick = RowPicker::new(Some(sel), maps.len())?;
    let mut twice = false;
    for (row, m) in maps.iter_mut().enumerate() {
        let wanted = pick.take(row);
        let in_map = clash.first().is_some_and(|c| c.1 as usize == row);
        clash = &clash[usize::from(in_map)..];
        if !steps.present()? {
            continue;
        }
        if wanted {
            let v = steps.decode(decode_value)?;
            twice |= m.insert(key.to_owned(), v).is_some();
        } else {
            steps.skip_value()?;
            twice |= in_map;
        }
    }
    steps.finish()?;
    Ok(twice)
}

impl SegmentReader {
    fn corrupt(&self, what: &str, detail: impl std::fmt::Display) -> Error {
        Error::corruption(
            self.path().display().to_string(),
            format!("{what}: {detail}"),
        )
    }

    fn column_chunk(&self, id: ColumnId, enc: Encoding) -> Result<(&ColumnMeta, Vec<u8>)> {
        let what = format!("column {id:?}");
        let m = self
            .footer()
            .column(id)
            .ok_or_else(|| self.corrupt(&what, "missing"))?;
        if m.encoding != enc {
            let e = format!("has encoding {:?}, expected {enc:?}", m.encoding);
            return Err(self.corrupt(&what, e));
        }
        let buf = self.read_chunk(&what, m.into())?;
        Ok((m, buf))
    }

    fn shredded_chunk(&self, c: &ShreddedColumn) -> Result<Vec<u8>> {
        let what = format!("shredded {:?}", c.key);
        self.read_chunk(&what, c.into())
    }

    /// [`SegmentReader::read_column`] for what `sel` uses: the same values
    /// in the selected rows, missing (an empty map) elsewhere. Columns that
    /// are cheap to decode are returned whole.
    pub fn read_column_select(&self, id: ColumnId, sel: &Select<'_>) -> Result<Column> {
        let rows = self.footer().row_count as usize;
        let what = |e: Error| self.corrupt(&format!("column {id:?}"), e);
        match (id, sel.rows) {
            (ColumnId::TraceId | ColumnId::SpanId | ColumnId::EventId, _) if sel.text => {
                let (_, buf) = self.column_chunk(id, Encoding::OptStr)?;
                TextColumn::from_opt_strs(buf, rows, sel.rows)
                    .map(Column::Text)
                    .map_err(what)
            }
            (ColumnId::TraceId | ColumnId::SpanId | ColumnId::EventId, Some(sel)) => {
                let (_, buf) = self.column_chunk(id, Encoding::OptStr)?;
                opt_strs(&buf, rows, sel).map(Column::Data).map_err(what)
            }
            (ColumnId::Body, _) => {
                let (_, buf) = self.column_chunk(id, Encoding::OptValue)?;
                values(buf, rows, sel).map_err(what)
            }
            (ColumnId::Attributes, Some(sel)) => {
                self.read_maps(id, Scope::Attributes, sel).map(Column::Data)
            }
            (ColumnId::ResourceAttributes, Some(sel)) => {
                self.read_maps(id, Scope::Resource, sel).map(Column::Data)
            }
            _ => self.read_column(id).map(Column::Data),
        }
    }

    /// Complete attribute maps of the selected rows.
    fn read_maps(&self, id: ColumnId, scope: Scope, sel: &[u32]) -> Result<ColumnData> {
        let rows = self.footer().row_count as usize;
        let shredded: Vec<&ShreddedColumn> = self
            .footer()
            .shredded
            .iter()
            .filter(|c| c.scope == scope)
            .collect();
        let (_, buf) = self.column_chunk(id, Encoding::Map)?;
        let index = KeyIndex::new(shredded.iter().map(|c| c.key.as_str()));
        let (mut maps, both) = map_rows(&buf, rows, sel, &index)
            .map_err(|e| self.corrupt(&format!("column {id:?}"), e))?;
        drop(buf);
        for (n, c) in shredded.iter().enumerate() {
            let buf = self.shredded_chunk(c)?;
            let twice = merge_key(&buf, &mut maps, sel, &c.key, clashes(&both, n))
                .map_err(|e| self.corrupt(&format!("shredded {:?}", c.key), e))?;
            if twice {
                return Err(
                    self.corrupt(&format!("key {:?}", c.key), "both shredded and in the map")
                );
            }
        }
        Ok(ColumnData::Maps(Arc::new(maps)))
    }

    /// The values of a shredded column, validated but not decoded
    /// ([`SegmentReader::read_shredded_raw`]), or as text.
    pub fn read_shredded_encoded(&self, c: &ShreddedColumn, sel: &Select<'_>) -> Result<Encoded> {
        let rows = self.footer().row_count as usize;
        let buf = self.shredded_chunk(c)?;
        let text = match sel.text {
            true => TextColumn::from_opt_values(buf, rows, sel.rows),
            false => Ok(Err(buf)),
        };
        text.and_then(|t| match t {
            Ok(t) => Ok(Encoded::Text(t)),
            Err(buf) => index_opt_values(buf, rows).map(Encoded::Values),
        })
        .map_err(|e| self.corrupt(&format!("shredded {:?}", c.key), e))
    }

    /// [`SegmentReader::read_map_keys`] for what `sel` uses. Returns one
    /// column per key and the stored bytes read.
    pub fn read_map_keys_select(
        &self,
        scope: Scope,
        keys: &[String],
        sel: &Select<'_>,
    ) -> Result<(Vec<Column>, u64)> {
        let rows = self.footer().row_count as usize;
        let mut out: Vec<Option<Column>> = Vec::with_capacity(keys.len());
        let mut residual: Vec<String> = Vec::new();
        let mut bytes = 0u64;
        for k in keys {
            let Some(c) = self.footer().shredded(scope, k) else {
                residual.push(k.clone());
                out.push(None);
                continue;
            };
            let buf = self.shredded_chunk(c)?;
            bytes += c.len;
            let col =
                values(buf, rows, sel).map_err(|e| self.corrupt(&format!("shredded {k:?}"), e))?;
            out.push(Some(col));
        }
        if !residual.is_empty() {
            let id = match scope {
                Scope::Attributes => ColumnId::Attributes,
                Scope::Resource => ColumnId::ResourceAttributes,
            };
            let (m, buf) = self.column_chunk(id, Encoding::Map)?;
            bytes += m.len;
            let cols = match sel.rows {
                Some(sel) => project_rows(&buf, rows, &residual, sel),
                None => crate::columns::project_map_keys(&buf, rows, &residual),
            }
            .map_err(|e| self.corrupt(&format!("column {id:?}"), e))?;
            let mut cols = cols.into_iter();
            for slot in out.iter_mut().filter(|c| c.is_none()) {
                *slot = cols
                    .next()
                    .map(|v| Column::Data(ColumnData::Values(Arc::new(v))));
            }
        }
        Ok((out.into_iter().flatten().collect(), bytes))
    }
}

#[cfg(test)]
mod tests;
