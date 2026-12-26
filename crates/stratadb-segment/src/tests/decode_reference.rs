//! Differential tests of the reader: verification without materializing rows,
//! and the merged decoding of maps, against the implementation they replaced
//! (every column decoded into rows, shredded keys inserted one by one).
//!
//! Damage is applied to the decompressed chunks, and the checksums are
//! recomputed, so that it reaches the decoders.

use super::*;
use stratadb_common::codec::Decoder;
use stratadb_schema::codec::{decode_map, decode_value, encode_map, encode_value, DecodeLimits};
use stratadb_schema::column::{StrBuilder, StrColumn};

mod reference {
    use super::*;

    pub fn decode_column(
        id: ColumnId,
        enc: Encoding,
        bytes: &[u8],
        rows: usize,
    ) -> Result<ColumnData> {
        let expected = match id {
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
        };
        if enc != expected {
            return Err(Error::corruption("column", "unexpected encoding"));
        }
        let lim = DecodeLimits::default();
        let mut d = Decoder::new(bytes, "column chunk");
        if rows > bytes.len() {
            return Err(Error::corruption("column", "row count exceeds chunk size"));
        }
        let data = match enc {
            Encoding::DeltaVarint => {
                let mut v = Vec::with_capacity(rows);
                let mut prev = 0i64;
                for _ in 0..rows {
                    prev = prev.wrapping_add(d.get_ivarint()?);
                    v.push(prev);
                }
                ColumnData::Ints(v.into())
            }
            Encoding::RawU8 => ColumnData::U8s(d.get_raw(rows)?.to_vec().into()),
            Encoding::OptStr => {
                let mut v = StrBuilder::with_capacity(rows, bytes.len());
                for _ in 0..rows {
                    let n = d.get_uvarint()?;
                    if n == 0 {
                        v.push(None)?;
                    } else {
                        let len = usize::try_from(n - 1)
                            .map_err(|_| Error::corruption("column", "length overflow"))?;
                        let raw = d.get_raw(len)?;
                        let s = std::str::from_utf8(raw).map_err(|e| {
                            Error::corruption("column", format!("invalid UTF-8: {e}"))
                        })?;
                        v.push(Some(s))?;
                    }
                }
                ColumnData::Strs(v.finish())
            }
            Encoding::DictStr => {
                let n = d.get_len(bytes.len(), 1)?;
                let mut dict = Vec::with_capacity(n);
                for _ in 0..n {
                    dict.push(d.get_string(bytes.len())?);
                }
                let mut codes = Vec::with_capacity(rows);
                for _ in 0..rows {
                    let code = d.get_uvarint()?;
                    let code = u32::try_from(code)
                        .ok()
                        .filter(|c| *c as usize <= dict.len())
                        .ok_or_else(|| {
                            Error::corruption("column", "dictionary code out of range")
                        })?;
                    codes.push(code);
                }
                ColumnData::Strs(StrColumn::from_dict(dict, codes)?)
            }
            Encoding::OptValue => {
                let mut v = Vec::with_capacity(rows);
                for _ in 0..rows {
                    match d.get_u8()? {
                        0 => v.push(None),
                        1 => v.push(Some(decode_value(&mut d, &lim)?)),
                        other => {
                            return Err(Error::corruption(
                                "column",
                                format!("invalid presence marker {other}"),
                            ))
                        }
                    }
                }
                ColumnData::Values(v.into())
            }
            Encoding::Map => {
                let mut v = Vec::with_capacity(rows);
                for _ in 0..rows {
                    v.push(decode_map(&mut d, &lim)?);
                }
                ColumnData::Maps(v.into())
            }
        };
        d.expect_end()?;
        Ok(data)
    }

    fn read_chunk(r: &SegmentReader, chunk: ChunkRef) -> Result<Vec<u8>> {
        let loc = r.path.display().to_string();
        let len = usize::try_from(chunk.len).unwrap();
        let mut buf = r.file.read_vec(chunk.offset, len)?;
        if crc32c(&buf) != chunk.crc {
            return Err(Error::corruption(&loc, "checksum mismatch"));
        }
        if chunk.compression == compression::LZ4 {
            let raw_len = usize::try_from(chunk.raw_len).unwrap();
            let raw = lz4_flex::block::decompress(&buf, raw_len)
                .map_err(|e| Error::corruption(&loc, format!("decompression failed: {e}")))?;
            if raw.len() != raw_len {
                return Err(Error::corruption(&loc, "decompressed length mismatch"));
            }
            buf = raw;
        }
        Ok(buf)
    }

    pub fn read_column(r: &SegmentReader, id: ColumnId) -> Result<ColumnData> {
        let loc = r.path.display().to_string();
        let wrap = |e: Error| Error::corruption(&loc, e.to_string());
        let rows = r.footer.row_count as usize;
        let meta = r
            .footer
            .column(id)
            .ok_or_else(|| Error::corruption(&loc, "missing column"))?;
        let buf = read_chunk(r, meta.into())?;
        let data = decode_column(id, meta.encoding, &buf, rows).map_err(wrap)?;
        let scope = match id {
            ColumnId::Attributes => Scope::Attributes,
            ColumnId::ResourceAttributes => Scope::Resource,
            _ => return Ok(data),
        };
        let mut maps = data.into_maps()?;
        for c in r.footer.shredded.iter().filter(|c| c.scope == scope) {
            let buf = read_chunk(r, c.into())?;
            let vals = decode_column(ColumnId::Body, Encoding::OptValue, &buf, rows)
                .map_err(wrap)?
                .into_values()?;
            for (m, v) in maps.iter_mut().zip(vals) {
                if let Some(v) = v {
                    if m.insert(c.key.clone(), v).is_some() {
                        return Err(Error::corruption(&loc, "key both shredded and in the map"));
                    }
                }
            }
        }
        Ok(ColumnData::Maps(maps.into()))
    }

    pub fn read_rows(r: &SegmentReader) -> Result<Vec<StoredRow>> {
        let n = r.footer.row_count as usize;
        let take = |id| read_column(r, id);
        let event_time = take(ColumnId::EventTime)?.into_ints()?;
        let ingest_time = take(ColumnId::IngestTime)?.into_ints()?;
        let seq = take(ColumnId::Seq)?.into_ints()?;
        let idx = take(ColumnId::Idx)?.into_ints()?;
        let schema = take(ColumnId::SchemaVersion)?.into_ints()?;
        let severity = take(ColumnId::Severity)?.into_u8s()?;
        let service = take(ColumnId::Service)?.into_strs()?;
        let sev_text = take(ColumnId::SeverityText)?.into_strs()?;
        let trace = take(ColumnId::TraceId)?.into_strs()?;
        let span = take(ColumnId::SpanId)?.into_strs()?;
        let event_id = take(ColumnId::EventId)?.into_strs()?;
        let body = take(ColumnId::Body)?.into_values()?;
        let attrs = take(ColumnId::Attributes)?.into_maps()?;
        let res = take(ColumnId::ResourceAttributes)?.into_maps()?;
        let bad = |what: &str| Error::corruption("reference", what);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            out.push(StoredRow {
                seq: u64::try_from(seq[i]).map_err(|_| bad("negative seq"))?,
                idx: u32::try_from(idx[i]).map_err(|_| bad("bad idx"))?,
                event: Event {
                    event_time: event_time[i],
                    ingest_time: ingest_time[i],
                    tenant_id: r.footer.tenant_id.clone(),
                    service: service[i].clone(),
                    severity: Severity::from_u8(severity[i]).ok_or_else(|| bad("severity"))?,
                    severity_text: sev_text[i].clone(),
                    body: body[i].clone(),
                    trace_id: trace[i].clone(),
                    span_id: span[i].clone(),
                    event_id: event_id[i].clone(),
                    attributes: attrs[i].clone(),
                    resource_attributes: res[i].clone(),
                    schema_version: u32::try_from(schema[i])
                        .map_err(|_| bad("bad schema version"))?,
                },
            });
        }
        Ok(out)
    }

    pub fn verify(r: &SegmentReader) -> Result<()> {
        let rows = read_rows(r)?;
        let f = &r.footer;
        let bad = |what: &str| Err(Error::corruption("reference", what));
        if rows.len() as u64 != f.row_count {
            return bad("row_count");
        }
        let min_t = rows.iter().map(|r| r.event.event_time).min().unwrap_or(0);
        let max_t = rows.iter().map(|r| r.event.event_time).max().unwrap_or(0);
        if min_t != f.min_event_time || max_t != f.max_event_time {
            return bad("time bounds");
        }
        let min_s = rows.iter().map(|r| r.seq).min().unwrap_or(0);
        let max_s = rows.iter().map(|r| r.seq).max().unwrap_or(0);
        if min_s != f.min_seq || max_s != f.max_seq {
            return bad("sequence bounds");
        }
        if !rows.windows(2).all(|w| {
            (w[0].event.event_time, w[0].seq, w[0].idx)
                < (w[1].event.event_time, w[1].seq, w[1].idx)
        }) {
            return bad("rows not strictly sorted by (event_time, seq, idx)");
        }
        Ok(())
    }
}

/// A segment taken apart: the footer and the decompressed chunks, columns
/// first, then shredded keys.
#[derive(Clone)]
struct Parts {
    footer: Footer,
    chunks: Vec<Vec<u8>>,
}

impl Parts {
    fn of(events: &[Event], dir: &Path) -> Self {
        let mut rows: Vec<RowRef<'_>> = events
            .iter()
            .enumerate()
            .map(|(i, e)| RowRef {
                seq: 5 + i as u64 / 4,
                idx: (i % 4) as u32,
                event: e.into(),
            })
            .collect();
        let path = dir.join("parts.sseg");
        write_segment(&path, 1, &tenant(), &mut rows, 0).unwrap();
        let r = SegmentReader::open(&path).unwrap();
        let f = r.footer().clone();
        let chunks = (f.columns.iter().map(ChunkRef::from))
            .chain(f.shredded.iter().map(ChunkRef::from))
            .map(|c| r.read_chunk("chunk", c).unwrap())
            .collect();
        Self { footer: f, chunks }
    }

    fn column(&mut self, id: ColumnId) -> &mut Vec<u8> {
        let i = self.footer.columns.iter().position(|c| c.id == id).unwrap();
        &mut self.chunks[i]
    }

    fn shredded(&mut self, key: &str) -> &mut Vec<u8> {
        let i = self.footer.shredded.iter().position(|c| c.key == key);
        &mut self.chunks[self.footer.columns.len() + i.unwrap()]
    }

    /// Write the parts back with matching offsets, lengths and checksums.
    /// `packed(chunk, bytes)` may damage the stored bytes of a chunk before
    /// they are checksummed.
    fn write(&self, path: &Path, lz4: bool, packed: impl Fn(usize, &mut Vec<u8>)) {
        let mut f = self.footer.clone();
        let mut body = Encoder::new();
        body.put_raw(&MAGIC);
        body.put_u16(FORMAT_VERSION);
        body.put_raw(&[0; 6]);
        for (i, raw) in self.chunks.iter().enumerate() {
            let mut stored = if lz4 {
                lz4_flex::block::compress(raw)
            } else {
                raw.clone()
            };
            packed(i, &mut stored);
            let (offset, len, crc) = (body.len() as u64, stored.len() as u64, crc32c(&stored));
            body.put_raw(&stored);
            let comp = u8::from(lz4);
            let raw_len = if lz4 { raw.len() as u64 } else { len };
            if let Some(c) = f.columns.get_mut(i) {
                (c.offset, c.len, c.crc) = (offset, len, crc);
                (c.compression, c.raw_len) = (comp, raw_len);
            } else {
                let c = &mut f.shredded[i - self.footer.columns.len()];
                (c.offset, c.len, c.crc) = (offset, len, crc);
                (c.compression, c.raw_len) = (comp, raw_len);
            }
        }
        let fb = encode_footer(&f);
        body.put_raw(&fb);
        body.put_u32(fb.len() as u32);
        body.put_u32(crc32c(&fb));
        body.put_raw(&MAGIC);
        std::fs::write(path, body.into_inner()).unwrap();
    }

    fn open(&self, dir: &Path, lz4: bool) -> SegmentReader {
        let path = dir.join("damaged.sseg");
        self.write(&path, lz4, |_, _| ());
        SegmentReader::open(&path).unwrap()
    }
}

fn text<T: std::fmt::Debug>(r: Result<T>) -> std::result::Result<String, ErrorKind> {
    // As text: damage can make a NaN, which differs from itself.
    r.map(|v| format!("{v:?}")).map_err(|e| e.kind())
}

/// Every read of `r` agrees with the reference. Returns whether the segment
/// verifies.
fn agree(r: &SegmentReader, what: &str) -> bool {
    let verified = r.verify();
    assert_eq!(
        text(verified),
        text(reference::verify(r)),
        "verify: {what}: {:?} vs {:?}",
        r.verify(),
        reference::verify(r)
    );
    assert_eq!(
        text(r.read_rows()),
        text(reference::read_rows(r)),
        "read_rows: {what}"
    );
    for id in ColumnId::ALL {
        let want = text(reference::read_column(r, id));
        assert_eq!(text(r.read_column(id)), want, "{id:?}: {what}");
        let checked = r.check_column(id, &mut vec![7; 100]);
        assert_eq!(
            checked.map_err(|e| e.kind()).err(),
            want.err(),
            "check {id:?}: {what}"
        );
    }
    r.verify().is_ok()
}

/// 48 rows using every column, with frequent (shredded) and rare attribute
/// keys, multi-byte text and nested values.
fn sample() -> Vec<Event> {
    (0..48i64)
        .map(|i| {
            let mut e = Event::new(tenant(), 1_000 + i / 3, 2_000 - i);
            e.service = (i % 5 != 0).then(|| ["api", "döner", "web"][(i % 3) as usize].to_owned());
            e.severity = [Severity::Info, Severity::Error][(i % 2) as usize];
            e.severity_text = (i % 7 == 0).then(|| "warn".to_owned());
            e.trace_id = (i % 2 == 0).then(|| format!("{i:032x}"));
            e.span_id = (i % 4 == 0).then(|| "é".repeat(i as usize % 5));
            e.event_id = (i % 9 == 0).then(String::new);
            e.body = (i % 6 != 0).then(|| match i % 4 {
                0 => Value::Map(BTreeMap::from([
                    ("k".to_owned(), Value::Int(i * 1000)),
                    ("l".to_owned(), Value::List(vec![Value::from("ü"); 3])),
                ])),
                1 => Value::Float(i as f64 / 7.0),
                _ => Value::String(format!("message {i} — ok")),
            });
            e.attributes.insert("b.often".into(), Value::Int(i * 100));
            if i % 2 == 0 {
                e.attributes
                    .insert("d.half".into(), Value::from("eu-west-1"));
            }
            if i % 3 == 0 {
                e.attributes.insert("e.null".into(), Value::Null);
            }
            if i % 20 == 1 {
                e.attributes.insert("a.rare".into(), Value::Int(i));
                e.attributes.insert("c.rare".into(), Value::Bool(true));
                e.attributes
                    .insert("z.rare".into(), Value::Bytes(vec![1, 200]));
            }
            e.resource_attributes
                .insert("host".into(), Value::String(format!("h{}", i % 3)));
            e
        })
        .collect()
}

#[test]
fn intact_segments_agree() {
    let dir = tempfile::tempdir().unwrap();
    let p = Parts::of(&sample(), dir.path());
    let shredded: Vec<&str> = p.footer.shredded.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(shredded, ["b.often", "d.half", "e.null", "host"]);
    for lz4 in [false, true] {
        assert!(agree(&p.open(dir.path(), lz4), "intact"));
    }
    // An empty segment (no writer makes one).
    let mut empty = p.clone();
    empty.chunks.iter_mut().for_each(Vec::clear);
    *empty.column(ColumnId::Service) = vec![0];
    *empty.column(ColumnId::SeverityText) = vec![0];
    empty.footer.row_count = 0;
    let f = &mut empty.footer;
    (f.min_event_time, f.max_event_time, f.min_seq, f.max_seq) = (0, 0, 0, 0);
    assert!(agree(&empty.open(dir.path(), false), "empty"));
    empty.footer.max_seq = 1;
    assert!(!agree(&empty.open(dir.path(), false), "empty, bad bounds"));
}

/// Each kind of invalid content is rejected, by the reference too.
#[test]
fn every_kind_of_invalid_content_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let good = Parts::of(&sample(), dir.path());
    let n = good.footer.row_count as usize;
    let rejected = |what: &str, damage: &dyn Fn(&mut Parts)| {
        let mut p = good.clone();
        damage(&mut p);
        for lz4 in [false, true] {
            assert!(!agree(&p.open(dir.path(), lz4), what), "{what} accepted");
        }
    };
    let ints = |f: &dyn Fn(usize) -> i64| {
        let mut e = Encoder::new();
        let mut prev = 0i64;
        for i in 0..n {
            e.put_ivarint(f(i).wrapping_sub(prev));
            prev = f(i);
        }
        e.into_inner()
    };
    // The attribute map chunk with `entries` (in this order) in row `at`.
    let map_chunk = |at: usize, entries: &[(&[u8], Value)]| {
        let mut e = Encoder::new();
        for row in 0..n {
            e.put_uvarint(if row == at { entries.len() as u64 } else { 0 });
            for (k, v) in entries.iter().filter(|_| row == at) {
                e.put_bytes(k);
                encode_value(&mut e, v);
            }
        }
        e.into_inner()
    };
    // The body chunk with the encoded value `v` in the last row.
    let body_chunk = |v: &[u8]| {
        let mut b = vec![0; n - 1];
        b.push(1);
        b.extend_from_slice(v);
        b
    };

    // Structure of every chunk.
    for i in 0..good.chunks.len() {
        rejected(&format!("trailing byte in chunk {i}"), &|p| {
            p.chunks[i].push(0);
        });
        rejected(&format!("missing byte in chunk {i}"), &|p| {
            p.chunks[i].pop();
        });
        rejected(&format!("chunk {i} is empty"), &|p| p.chunks[i].clear());
    }
    for i in 0..good.footer.columns.len() {
        rejected(&format!("wrong encoding of column {i}"), &|p| {
            let c = &mut p.footer.columns[i];
            c.encoding = match c.encoding {
                Encoding::Map => Encoding::OptValue,
                _ => Encoding::Map,
            };
        });
        rejected(&format!("column {i} is missing"), &|p| {
            p.footer.columns.remove(i);
            p.chunks.remove(i);
        });
    }

    // Map keys.
    let int = Value::Int(1);
    let entries = |keys: &[&'static str]| -> Vec<(&'static [u8], Value)> {
        keys.iter().map(|k| (k.as_bytes(), int.clone())).collect()
    };
    for (what, keys) in [
        ("duplicate map key", ["x", "x"]),
        ("unsorted map keys", ["y", "x"]),
        ("shredded key in the map too", ["a", "d.half"]),
        ("null shredded key in the map too", ["a", "e.null"]),
    ] {
        // Row 0 has every shredded key.
        rejected(what, &|p| {
            *p.column(ColumnId::Attributes) = map_chunk(0, &entries(&keys));
        });
    }
    rejected("map key is not UTF-8", &|p| {
        *p.column(ColumnId::Attributes) = map_chunk(3, &[(b"\xff", int.clone())]);
    });
    rejected("duplicate key in a nested map", &|p| {
        let mut e = Encoder::new();
        e.put_u8(10);
        e.put_uvarint(2);
        for _ in 0..2 {
            e.put_str("k");
            e.put_u8(0);
        }
        *p.column(ColumnId::Body) = body_chunk(e.as_slice());
    });

    // Values.
    rejected("unknown value tag", &|p| {
        *p.column(ColumnId::Body) = body_chunk(&[11]);
    });
    rejected("text is not UTF-8", &|p| {
        *p.column(ColumnId::Body) = body_chunk(&[6, 2, 0xc3, 0x28]);
    });
    rejected("overlong varint", &|p| {
        *p.column(ColumnId::Body) = body_chunk(&[4, 0x81, 0x00]);
    });
    rejected("overlong varint with more input behind it", &|p| {
        let mut b = vec![1, 4, 0x81, 0x00];
        b.resize(b.len() + n - 1, 0);
        *p.column(ColumnId::Body) = b;
    });
    rejected("value nested too deep", &|p| {
        let mut v = [9u8, 1].repeat(70);
        v.push(0);
        *p.column(ColumnId::Body) = body_chunk(&v);
    });
    rejected("invalid presence marker", &|p| {
        p.column(ColumnId::Body)[0] = 2;
    });
    rejected("invalid presence marker of a shredded key", &|p| {
        *p.shredded("e.null").last_mut().unwrap() = 2;
    });
    rejected("shredded text is not UTF-8", &|p| {
        let c = p.shredded("d.half");
        let i = c.iter().position(|b| *b == b'w').unwrap();
        c[i] = 0xff;
    });

    // String columns.
    rejected("id is not UTF-8", &|p| {
        p.column(ColumnId::TraceId)[1] = 0xff;
    });
    rejected("character cut between two rows", &|p| {
        let mut b = vec![2, 0xc3, 2, 0xa9];
        b.resize(b.len() + n - 2, 0);
        *p.column(ColumnId::SpanId) = b;
    });
    rejected("dictionary code out of range", &|p| {
        *p.column(ColumnId::Service).last_mut().unwrap() = 4;
    });
    rejected("dictionary entry is not UTF-8", &|p| {
        let c = p.column(ColumnId::Service);
        let i = c.iter().position(|b| *b == 0xc3).unwrap();
        c[i] = b'x';
    });

    // Numbers.
    rejected("invalid severity", &|p| {
        p.column(ColumnId::Severity)[7] = 2;
    });
    let seq = |i: usize| 5 + i as i64 / 4;
    rejected("negative seq", &|p| {
        *p.column(ColumnId::Seq) = ints(&|i| if i == 0 { -1 } else { seq(i) });
    });
    for bad in [-1, i64::from(u32::MAX) + 1] {
        rejected("idx out of range", &|p| {
            *p.column(ColumnId::Idx) = ints(&|i| if i == 9 { bad } else { i as i64 % 4 });
        });
        rejected("schema version out of range", &|p| {
            *p.column(ColumnId::SchemaVersion) = ints(&|i| if i == 9 { bad } else { 1 });
        });
    }

    // Order: rows 0..3 share event time 1000 and seq 5.
    rejected("rows out of order", &|p| {
        *p.column(ColumnId::Idx) = ints(&|i| [1, 0, 2, 3][i % 4]);
    });
    rejected("two rows with the same key", &|p| {
        *p.column(ColumnId::Idx) = ints(&|i| if i == 1 { 0 } else { i as i64 % 4 });
    });
    rejected("times out of order", &|p| {
        *p.column(ColumnId::EventTime) =
            ints(&|i| if i == 20 { 1000 } else { 1000 + i as i64 / 3 });
    });

    // Footer statistics.
    for d in [-1i64, 1] {
        rejected("row_count", &|p| {
            p.footer.row_count = p.footer.row_count.wrapping_add_signed(d);
        });
        rejected("min_event_time", &|p| p.footer.min_event_time += d);
        rejected("max_event_time", &|p| p.footer.max_event_time += d);
        rejected("min_seq", &|p| {
            p.footer.min_seq = p.footer.min_seq.wrapping_add_signed(d);
        });
        rejected("max_seq", &|p| {
            p.footer.max_seq = p.footer.max_seq.wrapping_add_signed(d);
        });
    }
}

/// What is unusual but was always accepted still is: a shredded key in the
/// map chunk for a row that lacks it in its own chunk, in any row order.
#[test]
fn shredded_key_in_the_map_of_other_rows_is_merged() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = Parts::of(&sample(), dir.path());
    let n = p.footer.row_count as usize;
    // "d.half" is missing in odd rows, "e.null" in two of three.
    let mut e = Encoder::new();
    for row in 0..n {
        let mut m = BTreeMap::new();
        if row % 2 == 1 {
            m.insert("d.half".to_owned(), Value::Int(row as i64));
            m.insert("c".to_owned(), Value::Null);
        }
        if row % 3 == 2 {
            m.insert("e.null".to_owned(), Value::from("x"));
            m.insert("z".to_owned(), Value::Null);
        }
        encode_map(&mut e, &m);
    }
    *p.column(ColumnId::Attributes) = e.into_inner();
    let r = p.open(dir.path(), true);
    assert!(agree(&r, "moved keys"));
    let rows = r.read_rows().unwrap();
    assert_eq!(rows[5].event.attributes["d.half"], Value::Int(5));
    assert_eq!(rows[5].event.attributes["e.null"], Value::from("x"));
    // The directory does not have to be sorted by key.
    let cols = p.footer.columns.len();
    p.footer.shredded.reverse();
    p.chunks[cols..].reverse();
    let r2 = p.open(dir.path(), true);
    assert!(agree(&r2, "unsorted directory"));
    assert_eq!(r2.read_rows().unwrap(), rows);
    // Nor does its order hide a key stored twice in one row.
    for key in ["b.often", "d.half", "e.null"] {
        let mut e = Encoder::new();
        for row in 0..n {
            // Row 0 has every shredded key.
            let keys = ["a", key, "z"].map(|k| (k.to_owned(), Value::Null));
            encode_map(&mut e, &keys.into_iter().filter(|_| row == 0).collect());
        }
        *p.column(ColumnId::Attributes) = e.into_inner();
        for lz4 in [false, true] {
            assert!(!agree(&p.open(dir.path(), lz4), key), "{key} twice");
        }
    }
}

/// Damaged stored bytes: a wrong checksum, and LZ4 blocks that decompress to
/// too few or too many bytes, or not at all.
#[test]
fn damaged_stored_chunks_agree() {
    let dir = tempfile::tempdir().unwrap();
    let p = Parts::of(&sample(), dir.path());
    let path = dir.path().join("lz4.sseg");
    let mut accepted = 0;
    for chunk in 0..p.chunks.len() {
        for at in (0..200).step_by(13) {
            for flip in [0x01u8, 0xff] {
                p.write(&path, true, |i, b| {
                    if i == chunk && at < b.len() {
                        b[at] ^= flip;
                    }
                });
                let r = SegmentReader::open(&path).unwrap();
                accepted += u32::from(agree(&r, "damaged LZ4 block"));
            }
        }
        let r = p.open(dir.path(), true);
        let mut bytes = std::fs::read(r.path()).unwrap();
        let first = (r.footer.columns.iter().map(|c| c.offset))
            .chain(r.footer.shredded.iter().map(|c| c.offset))
            .nth(chunk)
            .unwrap();
        bytes[first as usize] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let r = SegmentReader::open(&path).unwrap();
        assert!(!agree(&r, "checksum"), "chunk {chunk}");
    }
    assert!(accepted > 0, "some damage only changes text");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Arbitrary damage of the decoded chunks and of the footer numbers.
    #[test]
    fn damaged_segments_agree(
        rows in 1usize..48,
        chunk in any::<prop::sample::Index>(),
        damage in prop::collection::vec(
            (any::<prop::sample::Index>(), prop_oneof![
                any::<u8>(), Just(0u8), Just(1), Just(2), Just(10), Just(0x80), Just(0xff)
            ], 0u8..4),
            1..4,
        ),
        row_count in prop_oneof![9 => Just(0i64), 1 => -2i64..3],
        lz4 in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut p = Parts::of(&sample()[..rows], dir.path());
        let i = chunk.index(p.chunks.len());
        for (at, x, how) in damage {
            let c = &mut p.chunks[i];
            if c.is_empty() {
                break;
            }
            let at = at.index(c.len());
            match how {
                0 => c[at] = x,
                1 => c[at] ^= 1 << (x % 8),
                2 => c.insert(at, x),
                _ => { c.remove(at); }
            }
        }
        p.footer.row_count = p.footer.row_count.saturating_add_signed(row_count);
        agree(&p.open(dir.path(), lz4), &format!("chunk {i}"));
    }

    /// The chunk decoders by themselves, for any encoding and row count.
    #[test]
    fn damaged_chunks_agree(
        id in prop::sample::select(ColumnId::ALL.to_vec()),
        enc in prop::option::weighted(0.1, 1u8..7),
        rows in -1i64..2,
        distinct in prop_oneof![Just(3usize), Just(126), Just(127), Just(128), Just(300)],
        damage in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..3),
        cut in prop::option::weighted(0.2, any::<prop::sample::Index>()),
    ) {
        // Dictionaries of up to 127 entries have one-byte codes.
        let events: Vec<Event> = sample()
            .into_iter()
            .cycle()
            .take(if distinct > 3 { distinct + 5 } else { 48 })
            .enumerate()
            .map(|(i, mut e)| {
                if distinct > 3 {
                    e.service = Some(format!("s{}", i % distinct));
                }
                e
            })
            .collect();
        let refs: Vec<RowRef<'_>> =
            events.iter().map(|e| RowRef { seq: 1, idx: 0, event: e.into() }).collect();
        let (own, mut b, _) = columns::encode_column(id, &refs);
        for (i, x) in damage {
            let i = i.index(b.len());
            b[i] = x;
        }
        if let Some(c) = cut {
            b.truncate(c.index(b.len()));
        }
        let enc = enc.and_then(Encoding::from_u8).unwrap_or(own);
        let rows = refs.len().saturating_add_signed(rows as isize);
        let want = text(reference::decode_column(id, enc, &b, rows));
        prop_assert_eq!(&text(columns::decode_column(id, enc, &b, rows)), &want);
        let checked = columns::check_column(id, enc, &b, rows);
        prop_assert_eq!(checked.map_err(|e| e.kind()).err(), want.err());
    }
}
