//! Test oracle: the mapping of Parquet rows as it was when it went through a
//! `serde_json::Value`, kept verbatim, and tests that the current one gives the
//! same event or the same error, and the same digest text, for any row.

#![allow(clippy::unwrap_used)] // test code: panics are failures

use super::*;
use parquet::data_type::Int32Type;
use serde_json::Map;
use stratadb_schema::json::event_from_json;
use stratadb_schema::{Event, Limits};

fn field_json(f: &Field) -> J {
    match f {
        Field::Null => J::Null,
        Field::Bool(b) => J::Bool(*b),
        Field::Byte(v) => J::from(*v),
        Field::Short(v) => J::from(*v),
        Field::Int(v) => J::from(*v),
        Field::Long(v) => J::from(*v),
        Field::UByte(v) => J::from(*v),
        Field::UShort(v) => J::from(*v),
        Field::UInt(v) => J::from(*v),
        Field::ULong(v) => J::from(*v),
        Field::Float(v) => J::from(f64::from(*v)),
        Field::Double(v) => J::from(*v),
        Field::Str(s) => J::String(s.clone()),
        // Exact: nanoseconds rendered as RFC 3339 with 9 fractional digits.
        Field::TimestampMillis(v) => J::String(stratadb_common::time::format_rfc3339(
            v.saturating_mul(1_000_000),
        )),
        Field::TimestampMicros(v) => J::String(stratadb_common::time::format_rfc3339(
            v.saturating_mul(1_000),
        )),
        // Nested columns keep their structure (struct → object, list → array,
        // map → object with string keys).
        Field::Group(row) => J::Object(
            row.get_column_iter()
                .map(|(k, v)| (k.clone(), field_json(v)))
                .collect(),
        ),
        Field::ListInternal(list) => J::Array(list.elements().iter().map(field_json).collect()),
        Field::MapInternal(map) => J::Object(
            map.entries()
                .iter()
                .map(|(k, v)| {
                    let key = match k {
                        Field::Str(s) => s.clone(),
                        other => field_json(other).to_string(),
                    };
                    (key, field_json(v))
                })
                .collect(),
        ),
        // Binary as lowercase hex (as StrataDB renders bytes elsewhere).
        Field::Bytes(b) => J::String(b.data().iter().map(|x| format!("{x:02x}")).collect()),
        // Dates, times, decimals, float16: their textual form.
        other => J::String(other.to_string()),
    }
}

/// Map one Parquet row to the JSON ingest shape.
fn old_row_to_input(row: &Row) -> Result<J> {
    let mut o = Map::new();
    let mut severity: Option<String> = None;
    let mut severity_text: Option<String> = None;
    for (name, f) in row.get_column_iter() {
        if matches!(f, Field::Null) {
            continue;
        }
        let parse_json = |s: &str| {
            serde_json::from_str::<J>(s)
                .map_err(|e| Error::invalid_input(format!("column `{name}`: invalid JSON: {e}")))
        };
        match (name.as_str(), f) {
            // Event-time columns: integer nanoseconds (exact).
            ("event_time" | "timestamp", f) if timestamp_nanos(f).is_some() => {
                o.insert(
                    name.clone(),
                    J::from(timestamp_nanos(f).unwrap_or_default()),
                );
            }
            ("severity", Field::Str(s)) => severity = Some(s.clone()),
            ("severity_text", Field::Str(s)) => severity_text = Some(s.clone()),
            ("body_json", Field::Str(s)) => {
                o.insert("body".into(), parse_json(s)?);
            }
            ("attributes" | "resource_attributes", Field::Str(s)) => {
                o.insert(name.clone(), parse_json(s)?);
            }
            (_, f) => {
                o.insert(name.clone(), field_json(f));
            }
        }
    }
    // Reproduce the exported (severity, severity_text) pair exactly.
    let sev = severity
        .as_deref()
        .and_then(Severity::parse)
        .unwrap_or(Severity::Unspecified);
    let input = match (&severity, &severity_text) {
        (None, None) => None,
        (Some(s), None) if Severity::parse(s).is_none() => Some(J::String(s.clone())),
        _ => severity_to_json(sev, severity_text.as_deref()),
    };
    if let Some(v) = input {
        o.insert("severity".into(), v);
    }
    Ok(J::Object(o))
}

const NOW: i64 = 1_795_170_600_000_000_000;

/// Generates rows: mostly sensible ones, some odd.
struct Gen {
    x: u64,
    /// Whether the document being made may have what makes a whole one invalid.
    harsh: bool,
}

impl Gen {
    fn below(&mut self, n: usize) -> usize {
        self.x ^= self.x << 13;
        self.x ^= self.x >> 7;
        self.x ^= self.x << 17;
        (self.x % n as u64) as usize
    }

    fn pick(&mut self, of: &[&str]) -> String {
        of[self.below(of.len())].to_owned()
    }

    fn string(&mut self) -> String {
        self.pick(&[
            "",
            "a",
            "ERROR",
            "warning",
            "boom",
            "17",
            "line\nbreak \"quoted\" \\",
            "caf\u{e9} \u{1F600}",
            "\u{85}",
            "a string that is longer than the tight limit",
            "0123456789ABCDEF0123456789abcdef",
            "2026-11-20T10:30:00.123Z",
            "{\"a\":1}",
        ])
    }

    fn key(&mut self) -> String {
        if self.harsh && self.below(10) == 0 {
            return String::new();
        }
        self.pick(&[
            "a",
            "b",
            "b",
            "k.x",
            "caf\u{e9}",
            "body",
            "service",
            "attributes",
            "zz",
        ])
    }

    /// A JSON text: repeated keys, numbers beyond every type, deep nesting.
    fn json(&mut self, depth: usize) -> String {
        match self.below(if depth == 0 { 7 } else { 11 }) {
            3 | 8 if !self.harsh => "18446744073709551615".into(),
            0 => "null".into(),
            1 => "true".into(),
            2 => self.pick(&["0", "-7", "9223372036854775807", "-9223372036854775808"]),
            3 => self.pick(&[
                "18446744073709551615",
                "18446744073709551616",
                "-9223372036854775809",
                "123456789012345678901234567890",
                "1e308",
                "1e999",
            ]),
            4 => self.pick(&["0.1", "-0.0", "1E-7", "1.0", "3.141592653589793238"]),
            5 | 6 => J::String(self.string()).to_string(),
            7 => {
                let n = self.below(5);
                let items: Vec<_> = (0..n).map(|_| self.json(depth - 1)).collect();
                format!("[{}]", items.join(" , "))
            }
            8 => {
                let n = [9, 130][self.below(2)];
                let core = self.json(0);
                let (open, close) = [("[", "]"), ("{\"d\":", "}")][self.below(2)];
                format!("{}{core}{}", open.repeat(n), close.repeat(n))
            }
            _ => self.object(depth),
        }
    }

    fn object(&mut self, depth: usize) -> String {
        let n = self.below(14);
        let items: Vec<_> = (0..n)
            .map(|_| {
                let k = J::String(self.key());
                format!("{k}:{}", self.json(depth - 1))
            })
            .collect();
        format!("{{{}}}", items.join(","))
    }

    /// The text of a JSON column: usually an object, sometimes damaged.
    fn document(&mut self) -> String {
        self.harsh = self.below(6) == 0;
        let mut s = match self.below(10) {
            0 => self.json(3),
            _ => self.object(3),
        };
        if self.below(12) == 0 {
            let at = (0..=self.below(s.len() + 1))
                .rev()
                .find(|i| s.is_char_boundary(*i))
                .unwrap_or(0);
            match self.below(3) {
                0 => s.truncate(at),
                1 => s.insert(at, ','),
                _ => s.insert(at, '\u{0}'),
            }
        }
        s
    }

    fn scalar(&mut self) -> Field {
        match self.below(18) {
            0 => Field::Null,
            1 => Field::Bool(true),
            2 => Field::Byte(-3),
            3 => Field::Short(300),
            4 => Field::Int(self.below(30) as i32),
            5 => Field::Long(NOW + self.below(1000) as i64),
            6 => Field::UByte(200),
            7 => Field::UShort(60_000),
            8 => Field::UInt(u32::MAX),
            9 => Field::ULong(u64::MAX - self.below(2) as u64),
            10 => Field::Float([0.1, f32::NAN, 1e30][self.below(3)]),
            11 => Field::Double([0.1, -0.0, 1e300, f64::INFINITY][self.below(4)]),
            12 => Field::TimestampMillis(NOW / 1_000_000 + self.below(9) as i64),
            13 => Field::TimestampMicros([NOW / 1_000, i64::MAX][self.below(2)]),
            14 => Field::Bytes(ByteArray::from(vec![0xff, 0x00, self.below(256) as u8])),
            15 => Field::Date(20_000 + self.below(9) as i32),
            _ => Field::Str(self.string()),
        }
    }

    fn row(&mut self) -> Row {
        let mut fields = Vec::new();
        for (name, percent) in [
            ("event_time", 60),
            ("timestamp", 5),
            ("service", 60),
            ("severity", 60),
            ("severity_text", 40),
            ("level", 5),
            ("body", 40),
            ("body_json", 40),
            ("message", 5),
            ("trace_id", 20),
            ("event_id", 20),
            ("attributes", 70),
            ("resource_attributes", 40),
            ("attributes", 4),
            ("region", 30),
            ("a", 10),
            ("ingest_time", 2),
        ] {
            if self.below(100) >= percent {
                continue;
            }
            let f = match name {
                "body_json" | "attributes" | "resource_attributes" if self.below(20) > 0 => {
                    Field::Str(self.document())
                }
                "event_time" | "timestamp" if self.below(4) > 0 => {
                    Field::TimestampMicros(NOW / 1_000 + self.below(99) as i64)
                }
                "service" | "severity" | "severity_text" | "trace_id" | "event_id"
                    if self.below(20) > 0 =>
                {
                    Field::Str(self.string())
                }
                "region" if self.below(3) == 0 => {
                    let inner = (0..self.below(4)).map(|_| (self.key(), self.scalar()));
                    Field::Group(Row::new(inner.collect::<Vec<_>>()))
                }
                _ => self.scalar(),
            };
            fields.push((name.to_owned(), f));
        }
        Row::new(fields)
    }
}

/// Both mappings of `row`: digest text and event or error.
fn both(row: &Row, lim: &Limits) -> [(String, std::result::Result<Event, String>); 2] {
    let t = TenantId::new("t").unwrap();
    let old = old_row_to_input(row);
    let mut new = row_to_input(row);
    let digests = (
        old.as_ref().map(ToString::to_string).unwrap_or_default(),
        new.as_mut().map(Record::to_json).unwrap_or_default(),
    );
    let old = old.and_then(|v| event_from_json(&v, &t, NOW, lim));
    let new = new.and_then(|r| r.into_event(&t, NOW, lim));
    [
        (digests.0, old.map_err(|e| e.to_string())),
        (
            String::from_utf8(digests.1).unwrap(),
            new.map_err(|e| e.to_string()),
        ),
    ]
}

/// `STRATA_PARQUET_CASES` raises the number of rows.
#[test]
fn rows_map_as_before() {
    let cases = std::env::var("STRATA_PARQUET_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30_000u64);
    let tight = Limits {
        max_event_bytes: 2000,
        max_fields: 12,
        max_depth: 3,
        max_key_bytes: 3,
        max_string_bytes: 40,
        ..Limits::default()
    };
    let (mut ok, mut json, mut deep, mut other) = (0, 0, 0, 0);
    for seed in 1..=cases {
        let mut g = Gen {
            x: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
            harsh: false,
        };
        let row = g.row();
        let lim = if seed % 4 == 0 {
            tight.clone()
        } else {
            Limits::default()
        };
        let [old, new] = both(&row, &lim);
        assert_eq!(new, old, "seed {seed}: {row}");
        match old.1 {
            Ok(_) => ok += 1,
            Err(e) if e.contains("invalid JSON") => json += 1,
            Err(e) if e.contains("nesting exceeds") => deep += 1,
            Err(_) => other += 1,
        }
    }
    // The generator reaches every outcome often enough.
    let least = cases / 50;
    assert!(
        ok > cases / 6 && json > least && deep > least && other > least,
        "{ok} {json} {deep} {other}"
    );
}

/// Lists and maps cannot be made outside the parquet crate, only read.
#[test]
fn nested_columns_map_as_before() {
    let schema = "message m {
        optional group tags (LIST) { repeated group list { optional binary element (STRING); } }
        required group ports (MAP) { repeated group key_value { required int32 key; optional int64 value; } }
        required group host { required binary name (STRING); optional binary raw; }
    }";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested.parquet");
    let schema = Arc::new(parquet::schema::parser::parse_message_type(schema).unwrap());
    let file = File::create(&path).unwrap();
    let mut w = SerializedFileWriter::new(file, schema, Default::default()).unwrap();
    let mut rg = w.next_row_group().unwrap();
    let text = |v: &[&str]| v.iter().map(|x| ByteArray::from(*x)).collect::<Vec<_>>();
    // Row 1: tags [x, null], ports {80: 1, 81: null, 80: 2}, host {n1, raw}.
    // Row 2: no tags, no ports, host {n2}. Row 3: tags [], ports {-1: 5}.
    let mut i = 0;
    while let Some(mut c) = rg.next_column().unwrap() {
        let r: &[i16] = &[0, 1, 1, 0, 0];
        match i {
            0 => c.typed::<ByteArrayType>().write_batch(
                &text(&["x"]),
                Some(&[3, 2, 0, 1]),
                Some(&[0, 1, 0, 0]),
            ),
            1 => c.typed::<Int32Type>().write_batch(
                &[80, 81, 80, -1],
                Some(&[1, 1, 1, 0, 1]),
                Some(r),
            ),
            2 => c
                .typed::<Int64Type>()
                .write_batch(&[1, 2, 5], Some(&[2, 1, 2, 0, 2]), Some(r)),
            3 => c
                .typed::<ByteArrayType>()
                .write_batch(&text(&["n1", "n2", "n3"]), None, None),
            _ => c.typed::<ByteArrayType>().write_batch(
                &[ByteArray::from(vec![0xff, 0xfe])],
                Some(&[1, 0, 0]),
                None,
            ),
        }
        .unwrap();
        c.close().unwrap();
        i += 1;
    }
    rg.close().unwrap();
    w.close().unwrap();
    let reader = SerializedFileReader::new(File::open(&path).unwrap()).unwrap();
    let mut seen = Vec::new();
    for row in reader.get_row_iter(None).unwrap() {
        let [old, new] = both(&row.unwrap(), &Limits::default());
        assert_eq!(new, old);
        old.1.unwrap();
        seen.push(old.0);
    }
    assert_eq!(
        seen,
        [
            r#"{"host":{"name":"n1","raw":"fffe"},"ports":{"80":2,"81":null},"tags":["x",null]}"#,
            r#"{"host":{"name":"n2","raw":null},"ports":{}}"#,
            r#"{"host":{"name":"n3","raw":null},"ports":{"-1":5},"tags":[]}"#,
        ]
    );
}

/// Text that is not UTF-8 ends the import with an error, as before: the reader
/// cannot go past it.
#[test]
fn text_that_is_not_utf8_is_a_read_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.parquet");
    let schema = "message m { required binary attributes (JSON); }";
    let schema = Arc::new(parquet::schema::parser::parse_message_type(schema).unwrap());
    let file = File::create(&path).unwrap();
    let mut w = SerializedFileWriter::new(file, schema, Default::default()).unwrap();
    let mut rg = w.next_row_group().unwrap();
    let mut c = rg.next_column().unwrap().unwrap();
    let v = [ByteArray::from(b"{\"a\":\"\xff\"}".to_vec())];
    c.typed::<ByteArrayType>()
        .write_batch(&v, None, None)
        .unwrap();
    c.close().unwrap();
    rg.close().unwrap();
    w.close().unwrap();
    let e = read_rows(&path, |_, _| panic!("no row can be read")).unwrap_err();
    assert_eq!(e.kind(), stratadb_common::ErrorKind::Corruption, "{e}");
}
