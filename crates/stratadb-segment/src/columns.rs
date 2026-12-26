//! Column chunk encodings for segment format v1.

use std::collections::{BTreeMap, HashMap};

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{Error, Result};
use stratadb_schema::codec::{
    decode_map, decode_map_key, decode_value, encode_map, encode_value, map_from_sorted, skip_map,
    skip_value, DecodeLimits,
};
use stratadb_schema::Value;

pub(crate) use stratadb_schema::column::index_opt_values;
use stratadb_schema::column::{decode_opt_strs, Scope, StrColumn};
pub use stratadb_schema::column::{ColumnData, ColumnId, RawValues};

use crate::{EventRef, RowRef};

/// Chunk encodings (persisted; never renumber).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Encoding {
    /// Zig-zag varint of successive differences (first value relative to 0).
    DeltaVarint = 1,
    /// One byte per row.
    RawU8 = 2,
    /// Per row: uvarint(len + 1) then bytes, or 0 for missing.
    OptStr = 3,
    /// Dictionary: uvarint n, n strings, then per row uvarint code (0 = missing, k = dict[k-1]).
    DictStr = 4,
    /// Per row: u8 presence then encoded value.
    OptValue = 5,
    /// Per row: encoded map (empty map = no attributes).
    Map = 6,
}

impl Encoding {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Encoding::DeltaVarint,
            2 => Encoding::RawU8,
            3 => Encoding::OptStr,
            4 => Encoding::DictStr,
            5 => Encoding::OptValue,
            6 => Encoding::Map,
            _ => return None,
        })
    }
}

fn delta(rows: &[RowRef<'_>], f: impl Fn(&RowRef<'_>) -> i64) -> Vec<u8> {
    let mut e = Encoder::with_capacity(rows.len() * 2);
    let mut prev = 0i64;
    for r in rows {
        let v = f(r);
        e.put_ivarint(v.wrapping_sub(prev));
        prev = v;
    }
    e.into_inner()
}

fn opt_str<'a>(
    rows: &[RowRef<'a>],
    f: impl Fn(&EventRef<'a>) -> Option<&'a str>,
) -> (Vec<u8>, u64) {
    let mut e = Encoder::new();
    let mut missing = 0;
    for r in rows {
        match f(&r.event) {
            None => {
                e.put_uvarint(0);
                missing += 1;
            }
            Some(s) => {
                e.put_uvarint(s.len() as u64 + 1);
                e.put_raw(s.as_bytes());
            }
        }
    }
    (e.into_inner(), missing)
}

/// Dictionary entries searched one by one before a hash table is built.
const SMALL_DICT: usize = 16;

fn dict_str<'a>(
    rows: &[RowRef<'a>],
    f: impl Fn(&EventRef<'a>) -> Option<&'a str>,
) -> (Vec<u8>, u64) {
    let mut dict: Vec<&'a str> = Vec::new();
    // Filled once `dict` is longer than SMALL_DICT.
    let mut codes: HashMap<&'a str, u64> = HashMap::new();
    let mut per_row = Vec::with_capacity(rows.len());
    let mut missing = 0;
    for r in rows {
        let Some(s) = f(&r.event) else {
            per_row.push(0);
            missing += 1;
            continue;
        };
        let known = if dict.len() <= SMALL_DICT {
            dict.iter().position(|d| *d == s).map(|i| i as u64 + 1)
        } else {
            codes.get(s).copied()
        };
        per_row.push(known.unwrap_or_else(|| {
            dict.push(s);
            let code = dict.len() as u64;
            if dict.len() == SMALL_DICT + 1 {
                codes.extend(dict.iter().zip(1..).map(|(d, c)| (*d, c)));
            } else if dict.len() > SMALL_DICT {
                codes.insert(s, code);
            }
            code
        }));
    }
    let mut e = Encoder::new();
    e.put_uvarint(dict.len() as u64);
    for s in &dict {
        e.put_str(s);
    }
    for c in per_row {
        e.put_uvarint(c);
    }
    (e.into_inner(), missing)
}

/// Encode column `id` for `rows`. Returns (encoding, bytes, missing count).
pub(crate) fn encode_column(id: ColumnId, rows: &[RowRef<'_>]) -> (Encoding, Vec<u8>, u64) {
    match id {
        ColumnId::EventTime => (
            Encoding::DeltaVarint,
            delta(rows, |r| r.event.event_time),
            0,
        ),
        ColumnId::IngestTime => (
            Encoding::DeltaVarint,
            delta(rows, |r| r.event.ingest_time),
            0,
        ),
        // Sequence numbers are < 2^63 by construction (dense u64 from 1).
        ColumnId::Seq => (Encoding::DeltaVarint, delta(rows, |r| r.seq as i64), 0),
        ColumnId::Idx => (Encoding::DeltaVarint, delta(rows, |r| i64::from(r.idx)), 0),
        ColumnId::SchemaVersion => (
            Encoding::DeltaVarint,
            delta(rows, |r| i64::from(r.event.schema_version)),
            0,
        ),
        ColumnId::Severity => (
            Encoding::RawU8,
            rows.iter().map(|r| r.event.severity.as_u8()).collect(),
            0,
        ),
        ColumnId::Service => {
            let (b, m) = dict_str(rows, |e| e.service);
            (Encoding::DictStr, b, m)
        }
        ColumnId::SeverityText => {
            let (b, m) = dict_str(rows, |e| e.severity_text);
            (Encoding::DictStr, b, m)
        }
        ColumnId::TraceId => {
            let (b, m) = opt_str(rows, |e| e.trace_id);
            (Encoding::OptStr, b, m)
        }
        ColumnId::SpanId => {
            let (b, m) = opt_str(rows, |e| e.span_id);
            (Encoding::OptStr, b, m)
        }
        ColumnId::EventId => {
            let (b, m) = opt_str(rows, |e| e.event_id);
            (Encoding::OptStr, b, m)
        }
        ColumnId::Body => {
            let mut e = Encoder::new();
            let mut missing = 0;
            for r in rows {
                match r.event.body {
                    None => {
                        e.put_u8(0);
                        missing += 1;
                    }
                    Some(v) => {
                        e.put_u8(1);
                        encode_value(&mut e, v);
                    }
                }
            }
            (Encoding::OptValue, e.into_inner(), missing)
        }
        ColumnId::Attributes | ColumnId::ResourceAttributes => {
            let mut e = Encoder::new();
            let mut missing = 0;
            for r in rows {
                let m = if id == ColumnId::Attributes {
                    r.event.attributes
                } else {
                    r.event.resource_attributes
                };
                if m.is_empty() {
                    missing += 1;
                }
                encode_map(&mut e, m);
            }
            (Encoding::Map, e.into_inner(), missing)
        }
    }
}

fn scope_map<'a>(r: &RowRef<'a>, scope: Scope) -> &'a BTreeMap<String, Value> {
    match scope {
        Scope::Attributes => r.event.attributes,
        Scope::Resource => r.event.resource_attributes,
    }
}

/// The distinct attribute keys of one scope, numbered by first appearance,
/// and which key each map entry has. The strings of a key are compared once
/// here; everything else about keys works on the numbers.
#[derive(Debug)]
pub(crate) struct ScopeKeys<'a> {
    /// (key, rows that have it) by key number.
    keys: Vec<(&'a str, usize)>,
    /// Key number of every map entry, in map order, row after row.
    entries: Vec<u32>,
}

impl<'a> ScopeKeys<'a> {
    pub(crate) fn collect(rows: &[RowRef<'a>], scope: Scope) -> Result<Self> {
        const NONE: u32 = u32::MAX;
        let mut keys: Vec<(&'a str, usize)> = Vec::new();
        let mut entries: Vec<u32> = Vec::new();
        let mut numbers: HashMap<&'a str, u32> = HashMap::new();
        // Rows of one source repeat their key sequence: try the key that last
        // followed the previous one first (at index number + 1; index 0 =
        // first in the map).
        let mut follows: Vec<u32> = vec![NONE];
        for r in rows {
            let mut at = 0usize;
            for k in scope_map(r, scope).keys() {
                let next = follows[at];
                let n = if keys.get(next as usize).is_some_and(|(x, _)| *x == k) {
                    next
                } else if let Some(n) = numbers.get(k.as_str()) {
                    *n
                } else {
                    let n = u32::try_from(keys.len())
                        .ok()
                        .filter(|n| *n != NONE)
                        .ok_or_else(|| Error::internal("too many attribute keys"))?;
                    numbers.insert(k, n);
                    keys.push((k, 0));
                    follows.push(NONE);
                    n
                };
                follows[at] = n;
                keys[n as usize].1 += 1;
                entries.push(n);
                at = n as usize + 1;
            }
        }
        Ok(Self { keys, entries })
    }

    /// (key, rows that have it), in no particular order.
    pub(crate) fn counts(&self) -> &[(&'a str, usize)] {
        &self.keys
    }
}

/// The attribute columns of one scope.
pub(crate) struct AttributeColumns {
    /// `Map` column of the keys that are not shredded, and its missing count.
    pub(crate) map: (Vec<u8>, u64),
    /// One `OptValue` column (0 = missing, 1 = value incl. null) and missing
    /// count per shredded key.
    pub(crate) shredded: Vec<(Vec<u8>, u64)>,
}

/// Encode the maps of `scope` in one pass: the values of `shred` (keys, any
/// order) go to their own columns, the other entries to the map column.
pub(crate) fn encode_attributes(
    rows: &[RowRef<'_>],
    scope: Scope,
    keys: &ScopeKeys<'_>,
    shred: &[&str],
) -> AttributeColumns {
    struct Column {
        e: Encoder,
        /// Rows encoded so far; rows between two values are missing.
        rows: usize,
        missing: u64,
    }
    impl Column {
        fn fill_missing(&mut self, to: usize) {
            const ZEROS: [u8; 64] = [0; 64];
            let mut n = to - self.rows;
            self.missing += n as u64;
            while n > 0 {
                let k = n.min(ZEROS.len());
                self.e.put_raw(&ZEROS[..k]);
                n -= k;
            }
        }
    }
    // Column of each key number; `shred.len()` = the map column.
    let column_of: Vec<usize> = keys
        .keys
        .iter()
        .map(|(k, _)| shred.iter().position(|s| s == k).unwrap_or(shred.len()))
        .collect();
    let mut columns: Vec<Column> = shred
        .iter()
        .map(|_| Column {
            e: Encoder::with_capacity(rows.len() * 2),
            rows: 0,
            missing: 0,
        })
        .collect();
    let mut map = Encoder::with_capacity(rows.len());
    let mut map_missing = 0;
    let mut entries = keys.entries.as_slice();
    for (i, r) in rows.iter().enumerate() {
        let m = scope_map(r, scope);
        let (mine, rest) = entries.split_at(m.len());
        entries = rest;
        let n = mine
            .iter()
            .filter(|k| column_of[**k as usize] == shred.len())
            .count();
        if n == 0 {
            map_missing += 1;
        }
        map.put_uvarint(n as u64);
        // BTreeMap iteration keeps keys strictly increasing (canonical encoding).
        for ((k, v), number) in m.iter().zip(mine) {
            match columns.get_mut(column_of[*number as usize]) {
                Some(c) => {
                    if c.rows < i {
                        c.fill_missing(i);
                    }
                    c.rows = i + 1;
                    c.e.put_u8(1);
                    encode_value(&mut c.e, v);
                }
                None => {
                    map.put_str(k);
                    encode_value(&mut map, v);
                }
            }
        }
    }
    AttributeColumns {
        map: (map.into_inner(), map_missing),
        shredded: columns
            .into_iter()
            .map(|mut c| {
                c.fill_missing(rows.len());
                (c.e.into_inner(), c.missing)
            })
            .collect(),
    }
}

/// Project a `Map`-encoded chunk onto `keys` (sorted, deduplicated): one
/// column per key, `None` where the row's map lacks it. Values of other keys
/// are skipped without allocation (validated like a full decode).
// `out` is indexed [key][row]; `row` selects within the matched key's column.
#[allow(clippy::needless_range_loop)]
pub(crate) fn project_map_keys(
    bytes: &[u8],
    rows: usize,
    keys: &[String],
) -> Result<Vec<Vec<Option<Value>>>> {
    let lim = DecodeLimits::default();
    let mut d = Decoder::new(bytes, "column chunk");
    if rows > bytes.len() {
        return Err(Error::corruption("column", "row count exceeds chunk size"));
    }
    let mut out: Vec<Vec<Option<Value>>> = keys.iter().map(|_| vec![None; rows]).collect();
    for row in 0..rows {
        let n = d.get_len(lim.max_items, 2)?;
        let mut prev = None;
        for _ in 0..n {
            let k = decode_map_key(&mut d, &lim, &mut prev)?;
            match keys.binary_search_by(|x| x.as_str().cmp(k)) {
                Ok(i) => out[i][row] = Some(decode_value(&mut d, &lim)?),
                Err(_) => skip_value(&mut d, &lim)?,
            }
        }
    }
    d.expect_end()?;
    Ok(out)
}

/// Start decoding the chunk of column `id`; `rows` comes from the
/// (checksummed) footer.
fn open_chunk<'a>(
    id: ColumnId,
    enc: Encoding,
    bytes: &'a [u8],
    rows: usize,
) -> Result<Decoder<'a>> {
    let expected = expected_encoding(id);
    if enc != expected {
        return Err(Error::corruption(
            "column",
            format!("column {id:?} has encoding {enc:?}, expected {expected:?}"),
        ));
    }
    // Every encoding uses >= 1 byte per row; reject impossible row counts early.
    if rows > bytes.len() {
        return Err(Error::corruption("column", "row count exceeds chunk size"));
    }
    Ok(Decoder::new(bytes, "column chunk"))
}

/// Whether the next row of an `OptValue` chunk has a value.
#[inline]
fn get_presence(d: &mut Decoder<'_>) -> Result<bool> {
    match d.get_u8()? {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(Error::corruption(
            "column",
            format!("invalid presence marker {other}"),
        )),
    }
}

/// The per-row codes that end a `DictStr` chunk with `entries` strings.
fn get_dict_codes(d: &mut Decoder<'_>, rows: usize, entries: usize) -> Result<Vec<u32>> {
    let out_of_range = || Error::corruption("column", "dictionary code out of range");
    if entries < 0x80 && d.remaining() == rows {
        // Every code of such a dictionary is a single byte.
        let raw = d.get_raw(rows)?;
        if raw.iter().max().is_some_and(|c| usize::from(*c) > entries) {
            return Err(out_of_range());
        }
        return Ok(raw.iter().map(|c| u32::from(*c)).collect());
    }
    let mut codes = Vec::with_capacity(rows);
    for _ in 0..rows {
        let code = u32::try_from(d.get_uvarint()?)
            .ok()
            .filter(|c| *c as usize <= entries)
            .ok_or_else(out_of_range)?;
        codes.push(code);
    }
    Ok(codes)
}

/// Decode a chunk. `rows` comes from the (checksummed) footer.
pub(crate) fn decode_column(
    id: ColumnId,
    enc: Encoding,
    bytes: &[u8],
    rows: usize,
) -> Result<ColumnData> {
    let lim = DecodeLimits::default();
    let mut d = open_chunk(id, enc, bytes, rows)?;
    let data = match enc {
        Encoding::DeltaVarint => {
            let mut v = Vec::with_capacity(rows);
            let mut prev = 0i64;
            for _ in 0..rows {
                prev = prev.wrapping_add(d.get_ivarint()?);
                v.push(prev);
            }
            ColumnData::Ints(std::sync::Arc::new(v))
        }
        Encoding::RawU8 => ColumnData::U8s(std::sync::Arc::new(d.get_raw(rows)?.to_vec())),
        Encoding::OptStr => return decode_opt_strs(bytes, rows).map(ColumnData::Strs),
        Encoding::DictStr => {
            let n = d.get_len(bytes.len(), 1)?;
            let mut dict = Vec::with_capacity(n);
            for _ in 0..n {
                dict.push(d.get_string(bytes.len())?);
            }
            // Kept dictionary-encoded: filters evaluate once per entry.
            let codes = get_dict_codes(&mut d, rows, n)?;
            ColumnData::Strs(StrColumn::from_dict(dict, codes)?)
        }
        Encoding::OptValue => {
            let mut v = Vec::with_capacity(rows);
            for _ in 0..rows {
                v.push(match get_presence(&mut d)? {
                    false => None,
                    true => Some(decode_value(&mut d, &lim)?),
                });
            }
            ColumnData::Values(std::sync::Arc::new(v))
        }
        Encoding::Map => {
            let mut v = Vec::with_capacity(rows);
            for _ in 0..rows {
                v.push(decode_map(&mut d, &lim)?);
            }
            ColumnData::Maps(std::sync::Arc::new(v))
        }
    };
    d.expect_end()?;
    Ok(data)
}

/// Validate a chunk without keeping its values: rejects exactly what
/// [`decode_column`] rejects.
pub(crate) fn check_column(id: ColumnId, enc: Encoding, bytes: &[u8], rows: usize) -> Result<()> {
    let mut d = open_chunk(id, enc, bytes, rows)?;
    match enc {
        Encoding::DeltaVarint => {
            for _ in 0..rows {
                d.get_uvarint()?;
            }
        }
        Encoding::RawU8 => {
            d.get_raw(rows)?;
        }
        Encoding::OptStr => {
            let mut text = 0usize;
            for _ in 0..rows {
                let Some(len) = d.get_uvarint()?.checked_sub(1) else {
                    continue;
                };
                let len = usize::try_from(len)
                    .map_err(|_| Error::corruption("column", "length overflow"))?;
                let raw = d.get_raw(len)?;
                if !raw.is_ascii() {
                    std::str::from_utf8(raw)
                        .map_err(|e| Error::corruption("column", format!("invalid UTF-8: {e}")))?;
                }
                text += len;
            }
            // Offsets of a decoded column are 32 bits wide.
            u32::try_from(text)
                .map_err(|_| Error::invalid_input("string column larger than 4 GiB"))?;
        }
        Encoding::DictStr => {
            let n = d.get_len(bytes.len(), 1)?;
            for _ in 0..n {
                d.get_str_bytes(bytes.len())?;
            }
            get_dict_codes(&mut d, rows, n)?;
        }
        Encoding::OptValue => return check_opt_values(bytes, rows, &[]).map(|_| ()),
        Encoding::Map => return check_maps(id, enc, bytes, rows, &[]).map(|_| ()),
    }
    d.expect_end()
}

/// [`check_column`] for a map column. Returns where the chunk holds one of
/// `keys` (sorted): `(index in keys, row)`, by increasing row.
pub(crate) fn check_maps(
    id: ColumnId,
    enc: Encoding,
    bytes: &[u8],
    rows: usize,
    keys: &[&str],
) -> Result<Vec<(usize, usize)>> {
    let lim = DecodeLimits::default();
    let mut d = open_chunk(id, enc, bytes, rows)?;
    let mut found = Vec::new();
    for row in 0..rows {
        skip_map(&mut d, &lim, |k| {
            if let Ok(i) = keys.binary_search_by(|x| x.as_bytes().cmp(k)) {
                found.push((i, row));
            }
        })?;
    }
    d.expect_end()?;
    Ok(found)
}

/// [`check_column`] for an `OptValue` chunk. Returns whether one of the rows
/// `at` (increasing) has a value.
pub(crate) fn check_opt_values(bytes: &[u8], rows: usize, at: &[usize]) -> Result<bool> {
    let lim = DecodeLimits::default();
    let mut d = open_chunk(ColumnId::Body, Encoding::OptValue, bytes, rows)?;
    let mut at = at.iter().peekable();
    let mut found = false;
    for row in 0..rows {
        let present = get_presence(&mut d)?;
        if present {
            skip_value(&mut d, &lim)?;
        }
        found |= at.next_if(|r| **r == row).is_some() && present;
    }
    d.expect_end()?;
    Ok(found)
}

pub(crate) fn stored_twice(key: &str) -> Error {
    Error::corruption(
        "column",
        format!("key {key:?} both shredded and in the map"),
    )
}

/// Decode the chunk of map column `id` together with the `shredded` keys of
/// its scope — (key, `OptValue` chunk), sorted by key — into complete maps.
pub(crate) fn decode_maps_merged<'a>(
    id: ColumnId,
    enc: Encoding,
    bytes: &'a [u8],
    rows: usize,
    shredded: &[(&str, Vec<u8>)],
) -> Result<Vec<BTreeMap<String, Value>>> {
    let lim = DecodeLimits::default();
    let mut d = open_chunk(id, enc, bytes, rows)?;
    let mut cols: Vec<(&str, Decoder<'_>)> = shredded
        .iter()
        .map(|(key, chunk)| (*key, Decoder::new(chunk, "shredded column chunk")))
        .collect();
    let mut out = Vec::with_capacity(rows);
    let mut entries: Vec<(String, Value)> = Vec::new();
    for _ in 0..rows {
        // The map chunk and the shredded keys are both sorted: merging them
        // yields the entries in map order.
        let mut left = d.get_len(lim.max_items, 2)?;
        let mut prev = None;
        let mut next_key = |d: &mut Decoder<'a>| -> Result<Option<String>> {
            if left == 0 {
                return Ok(None);
            }
            left -= 1;
            decode_map_key(d, &lim, &mut prev).map(|k| Some(k.to_owned()))
        };
        let mut next = next_key(&mut d)?;
        for (key, col) in &mut cols {
            while let Some(k) = next.take_if(|k| k.as_str() < *key) {
                entries.push((k, decode_value(&mut d, &lim)?));
                next = next_key(&mut d)?;
            }
            let of_key = |e: Error| Error::corruption(format!("shredded {key:?}"), e.to_string());
            if get_presence(col).map_err(of_key)? {
                if next.as_deref() == Some(*key) {
                    return Err(stored_twice(key));
                }
                let v = decode_value(col, &lim).map_err(of_key)?;
                entries.push(((*key).to_owned(), v));
            }
        }
        while let Some(k) = next {
            entries.push((k, decode_value(&mut d, &lim)?));
            next = next_key(&mut d)?;
        }
        out.push(map_from_sorted(&mut entries));
    }
    d.expect_end()?;
    for (key, col) in &cols {
        col.expect_end()
            .map_err(|e| Error::corruption(format!("shredded {key:?}"), e.to_string()))?;
    }
    Ok(out)
}

fn expected_encoding(id: ColumnId) -> Encoding {
    match id {
        ColumnId::EventTime
        | ColumnId::IngestTime
        | ColumnId::Seq
        | ColumnId::Idx
        | ColumnId::SchemaVersion => Encoding::DeltaVarint,
        ColumnId::Severity => Encoding::RawU8,
        ColumnId::Service | ColumnId::SeverityText => Encoding::DictStr,
        ColumnId::TraceId | ColumnId::SpanId | ColumnId::EventId => Encoding::OptStr,
        ColumnId::Body => Encoding::OptValue,
        ColumnId::Attributes | ColumnId::ResourceAttributes => Encoding::Map,
    }
}
