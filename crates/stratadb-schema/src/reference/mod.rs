//! Test oracle: the ingest mappings as they were when they went through a
//! `serde_json::Value`, kept verbatim, and property tests that the current
//! ones give the same event or the same error for any input.
//!
//! `PROPTEST_CASES` raises the number of cases (each checks 10 payloads).

mod json;
mod otlp;
mod otlp_proto;

use std::collections::BTreeMap;

use proptest::prelude::*;
use stratadb_common::{Error, Result, TenantId};

use crate::otlp::OtlpBatch;
use crate::otlp_proto::{put_bytes_field, put_varint};
use crate::{Event, Limits};

const NOW: i64 = 1_795_170_600_000_000_000;

/// Generates payloads: mostly well-formed, with `chaos` percent of the
/// choices being odd ones.
struct Gen {
    state: u64,
    chaos: u64,
}

const STRINGS: &[&str] = &[
    "",
    "a",
    "payment",
    "INFO",
    "warning",
    "error ",
    "17",
    "NaN",
    "Infinity",
    "line\nbreak \"quoted\" \\ /",
    "caf\u{e9} \u{1F600} \u{4e2d}",
    "\u{85}",
    "\u{7f}",
    "a string that is longer than the tight limit",
    "0123456789ABCDEF0123456789abcdef",
    "0123456789abcdef",
    "0000000000000000",
    "2026-11-20T10:30:00.123Z",
    "2026-11-20 10:30:00.123456789+05:30",
    "2020-01-01T00:00:00Z",
    "1795170600000000001",
    "18446744073709551615",
    "aGVsbG8=",
    "-9",
];
const SCALARS: &[&str] = &[
    "null",
    "true",
    "false",
    "0",
    "-0",
    "17",
    "-1",
    "1795170600000000001",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "-9223372036854775809",
    "18446744073709551615",
    "18446744073709551616",
    "0.1",
    "-0.0",
    "1E3",
    "1.7976931348623157e308",
    "4.9e-324",
    "123456789012345678901234567890.123456789",
];
/// OTLP attribute keys with a meaning, or repeated by chance.
const ODD_KEYS: &[&str] = &[
    "otel.flags",
    "otel.scope.name",
    "otel.event_name",
    "service.name",
    "",
    "a3",
];
const BROKEN: &[&str] = &[
    "1e999",
    "01",
    "1.",
    ".5",
    "+1",
    "nul",
    "NaN",
    "",
    "\"\\ud800\"",
    "\"\\x\"",
    "\"\t\"",
    "\"open",
    "[1,]",
    "{\"a\":1,}",
    "{a:1}",
    "{\"a\" 1}",
    "[1 2]",
    "'a'",
];

impl Gen {
    fn new(seed: u64) -> Self {
        let mut g = Self {
            state: seed,
            chaos: 0,
        };
        g.chaos = [0, 1, 5, 25][g.below(4)];
        g
    }

    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn percent(&mut self, p: u64) -> bool {
        self.next() % 100 < p
    }
    fn odd(&mut self) -> bool {
        self.percent(self.chaos)
    }
    fn pick(&mut self, of: &[&'static str]) -> &'static str {
        of[self.below(of.len())]
    }

    fn limits(&mut self) -> Limits {
        if self.percent(70) {
            return Limits::default();
        }
        Limits {
            max_event_bytes: 300,
            max_fields: [8, 40][self.below(2)],
            max_depth: self.below(4),
            max_key_bytes: 12,
            max_string_bytes: 40,
            ..Limits::default()
        }
    }

    // --- JSON text ---

    fn space(&mut self) -> &'static str {
        if self.percent(90) {
            ""
        } else {
            self.pick(&[" ", "\t", "\r", "  "])
        }
    }
    fn quoted(&mut self, s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            if self.percent(3) {
                for u in c.encode_utf16(&mut [0; 2]) {
                    out += &format!("\\u{u:04x}");
                }
            } else if c == '"' || c == '\\' || c.is_ascii_control() {
                out += serde_json::to_string(&c).unwrap().trim_matches('"');
                if c == '"' {
                    out += "\"";
                }
            } else {
                out.push(c);
            }
        }
        out + "\""
    }
    fn string(&mut self) -> String {
        let s = self.pick(STRINGS);
        self.quoted(s)
    }
    fn key(&mut self) -> String {
        if self.odd() {
            return self.pick(STRINGS).to_owned();
        }
        let i = self.below(26);
        // Not in alphabetical order.
        format!("{}{i}", ["k", "a", "z.x"][i % 3])
    }
    fn value(&mut self, depth: usize) -> String {
        if self.odd() && self.percent(20) {
            return self.pick(BROKEN).to_owned();
        }
        match self.below(if depth > 5 { 6 } else { 8 }) {
            0..=2 => self.string(),
            3..=5 => self.pick(SCALARS).to_owned(),
            6 => {
                let n = self.below(4);
                let items: Vec<_> = (0..n).map(|_| self.value(depth + 1)).collect();
                self.array(&items)
            }
            _ => self.free_object(depth + 1),
        }
    }
    fn array(&mut self, items: &[String]) -> String {
        let (a, b) = (self.space(), self.space());
        format!("[{a}{}]", items.join(&format!("{b},")))
    }
    fn free_object(&mut self, depth: usize) -> String {
        // Often enough keys for repeats and for bulk map building.
        let n = [0, 1, 3, 6, 14][self.below(5)];
        let mut fields: Vec<_> = (0..n).map(|_| (self.key(), self.value(depth))).collect();
        if self.percent(30) {
            fields.sort();
        }
        self.object(&fields)
    }
    fn object(&mut self, fields: &[(String, String)]) -> String {
        let mut out = String::from("{");
        for (i, (k, v)) in fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let k = self.quoted(k);
            out += &[self.space(), &k, self.space(), ":", self.space(), v].concat();
        }
        out + self.space() + "}"
    }
    /// `usual`, or any value.
    fn or_odd(&mut self, usual: String) -> String {
        if self.odd() {
            self.value(0)
        } else {
            usual
        }
    }
    /// Shuffle, and sometimes repeat a field with another value.
    fn finish(&mut self, mut fields: Vec<(String, String)>) -> String {
        for i in (1..fields.len()).rev() {
            fields.swap(i, self.below(i + 1));
        }
        if !fields.is_empty() && self.odd() {
            let k = fields[self.below(fields.len())].0.clone();
            let v = self.value(0);
            fields.insert(self.below(fields.len() + 1), (k, v));
        }
        self.object(&fields)
    }
    /// Truncate, extend or change a payload.
    fn damage(&mut self, b: &mut Vec<u8>) {
        while !b.is_empty() && self.odd() && self.percent(50) {
            let i = self.below(b.len());
            match self.below(5) {
                0 => b.truncate(i),
                1 => b[i] = self.next() as u8,
                2 => b[i] ^= 1 << self.below(8),
                3 => b.insert(i, b"\"{}[]:,\\ x0"[self.below(11)]),
                _ => b.extend_from_slice([&b" x"[..], b"{}", b"\n", b","][self.below(4)]),
            }
        }
    }

    fn time(&mut self) -> String {
        match self.below(4) {
            0 => (NOW - self.below(1 << 50) as i64).to_string(),
            1 => "\"2026-11-20T10:30:00.123Z\"".into(),
            2 => "\"2026-11-20T10:30:00+01:00\"".into(),
            _ => self.quoted("2026-11-01 00:00:00.000000001Z"),
        }
    }
    fn hex(&mut self, n: usize) -> String {
        let s = format!("{:016x}{:016X}", self.next(), self.next());
        s[..n].to_owned()
    }

    fn event_text(&mut self) -> String {
        if self.odd() && self.percent(20) {
            return self.value(0);
        }
        let mut f: Vec<(String, String)> = Vec::new();
        let mut add = |g: &mut Self, names: &[&'static str], v: String| {
            let v = g.or_odd(v);
            f.push((g.pick(names).into(), v));
            if g.odd() {
                let v = g.value(3);
                f.push((g.pick(names).into(), v));
            }
        };
        if self.percent(70) {
            let t = self.time();
            add(self, &["event_time", "timestamp"], t);
        }
        if self.percent(70) {
            let s = self.quoted("checkout");
            add(self, &["service"], s);
        }
        if self.percent(70) {
            let s = [
                "\"ERROR\"",
                "\"Warning\"",
                "\"info\"",
                "null",
                "18",
                "\"boom\"",
                "\"\"",
            ];
            let s = self.pick(&s).to_owned();
            add(self, &["severity", "level"], s);
        }
        if self.percent(70) {
            let v = self.value(2);
            add(self, &["body", "message"], v);
        }
        if self.percent(50) {
            let (t, s) = (self.hex(32), self.hex(16));
            let (t, s) = (self.quoted(&t), self.quoted(&s));
            add(self, &["trace_id"], t);
            add(self, &["span_id"], s);
        }
        if self.percent(20) {
            let s = self.quoted("evt-1");
            add(self, &["event_id"], s);
        }
        if self.percent(60) {
            let o = self.free_object(1);
            add(self, &["attributes"], o);
        }
        if self.percent(40) {
            let o = self.free_object(1);
            add(self, &["resource", "resource_attributes"], o);
        }
        if self.odd() {
            let v = self.value(2);
            add(self, &["ingest_time", "schema_version"], v);
        }
        for _ in 0..[0, 0, 2, 12][self.below(4)] {
            // Prefixed, so that conflicts with `attributes` are the exception.
            let odd = self.odd();
            let k = self.key();
            let v = self.value(1);
            f.push((if odd { k } else { format!("x{k}") }, v));
        }
        self.finish(f)
    }

    // --- OTLP/JSON text ---

    fn otlp_any(&mut self, depth: usize) -> String {
        let (k, v) = match self.below(if depth > 4 { 5 } else { 7 }) {
            0 => ("stringValue", self.string()),
            1 => ("boolValue", self.pick(&["true", "false"]).into()),
            2 => (
                "intValue",
                self.pick(&["\"-5\"", "7", "\"9223372036854775807\""])
                    .into(),
            ),
            3 if self.odd() => ("doubleValue", "\"NaN\"".into()),
            3 => ("doubleValue", self.pick(&["1.5", "3", "\"2.5\""]).into()),
            4 => (
                "bytesValue",
                self.pick(&["\"aGVsbG8=\"", "\"\"", "\"AAE\""]).into(),
            ),
            5 => {
                let n = self.below(4);
                let items: Vec<_> = (0..n).map(|_| self.otlp_any(depth + 1)).collect();
                let items = self.array(&items);
                ("arrayValue", self.finish(vec![("values".into(), items)]))
            }
            _ => {
                let items = self.otlp_attributes(depth + 1);
                ("kvlistValue", self.finish(vec![("values".into(), items)]))
            }
        };
        let mut f = vec![(k.to_owned(), self.or_odd(v))];
        if self.odd() {
            f.clear();
        }
        if self.odd() {
            let v = self.value(4);
            f.push((
                self.pick(&["intValue", "stringValue", "kvlistValue", "future"])
                    .into(),
                v,
            ));
        }
        self.finish(f)
    }
    fn otlp_attributes(&mut self, depth: usize) -> String {
        let n = [0, 1, 4, 12][self.below(4)];
        let start = self.below(20);
        let items: Vec<_> = (0..n)
            .map(|i| {
                let k = if self.odd() {
                    self.pick(ODD_KEYS).into()
                } else {
                    format!("a{}", (i * 7 + start) % 30)
                };
                let k = self.quoted(&k);
                let mut f = vec![("key".to_owned(), self.or_odd(k))];
                if !self.odd() {
                    f.push(("value".into(), self.otlp_any(depth)));
                }
                if self.odd() {
                    f.remove(0);
                }
                let o = self.finish(f);
                self.or_odd(o)
            })
            .collect();
        self.array(&items)
    }
    fn otlp_record(&mut self) -> String {
        let mut f: Vec<(String, String)> = Vec::new();
        let time = if self.odd() {
            self.pick(&[
                "\"9223372036854775808\"",
                "9223372036854775808",
                "\"-1\"",
                "-1",
            ])
        } else {
            self.pick(&[
                "\"1795170600000000000\"",
                "1795170600000000000",
                "\"0\"",
                "null",
            ])
        };
        let sev = self.pick(&["0", "9", "10", "\"17\"", "null", "-3"]);
        let text = self.pick(&["\"WARN\"", "\"\"", "\"Information\"", "null"]);
        let (trace, span) = (self.hex(32), self.hex(16));
        for (k, v) in [
            ("timeUnixNano", time.to_owned()),
            ("observedTimeUnixNano", "\"1795170600100000000\"".to_owned()),
            ("severityNumber", sev.to_owned()),
            ("severityText", text.to_owned()),
            ("body", self.otlp_any(1)),
            ("attributes", self.otlp_attributes(1)),
            ("traceId", self.quoted(&trace)),
            ("spanId", self.quoted(&span)),
            ("eventName", "\"my.event\"".to_owned()),
            (
                "flags",
                self.pick(&["0", "1", "-1", "null", "\"1\""]).to_owned(),
            ),
            ("droppedAttributesCount", self.pick(&["0", "2"]).to_owned()),
            ("future", self.value(3)),
        ] {
            if self.percent(60) {
                f.push((k.to_owned(), self.or_odd(v)));
            }
        }
        self.finish(f)
    }
    fn otlp_text(&mut self) -> String {
        let mut rls = Vec::new();
        for _ in 0..self.below(3) {
            let mut sls = Vec::new();
            for _ in 0..self.below(3) {
                let n = self.below(4);
                let lrs: Vec<_> = (0..n).map(|_| self.otlp_record()).collect();
                let mut f = vec![("logRecords".to_owned(), self.array(&lrs))];
                if self.percent(60) {
                    let s = vec![
                        ("name".to_owned(), "\"lib\"".to_owned()),
                        (
                            "version".to_owned(),
                            self.pick(&["\"\"", "\"1\"", "3"]).into(),
                        ),
                        ("attributes".to_owned(), self.otlp_attributes(1)),
                    ];
                    let s = self.finish(s);
                    f.push(("scope".into(), self.or_odd(s)));
                }
                sls.push(self.finish(f));
            }
            let attrs = self.otlp_attributes(1);
            let r = self.finish(vec![("attributes".into(), attrs)]);
            let r = self.or_odd(r);
            let sls = self.array(&sls);
            let sls = self.or_odd(sls);
            rls.push(self.finish(vec![("resource".into(), r), ("scopeLogs".into(), sls)]));
        }
        let rls = self.array(&rls);
        let rls = self.or_odd(rls);
        self.finish(vec![("resourceLogs".into(), rls)])
    }

    // --- OTLP protobuf ---

    /// Join encoded fields in any order, some of them repeated or unknown.
    fn message(&mut self, mut fields: Vec<Vec<u8>>) -> Vec<u8> {
        if self.odd() {
            let mut unknown = Vec::new();
            match self.below(16) {
                0..=4 => {
                    put_varint(&mut unknown, 90 << 3);
                    put_varint(&mut unknown, self.next());
                }
                5..=9 => {
                    put_varint(&mut unknown, (91 << 3) | 1);
                    unknown.extend_from_slice(&[1; 8]);
                }
                10..=13 => put_bytes_field(&mut unknown, 92, b"future"),
                // A known field number with any wire type; an invalid one.
                14 => {
                    let k = self.below(13 << 3) as u64;
                    put_varint(&mut unknown, k);
                    put_varint(&mut unknown, 1);
                    unknown.push(1);
                }
                _ => {
                    put_varint(&mut unknown, (1 << 3) | 2);
                    put_varint(&mut unknown, 3);
                    unknown.extend_from_slice(b"\xff\xfea");
                }
            }
            fields.push(unknown);
        }
        if !fields.is_empty() && self.odd() {
            fields.push(fields[self.below(fields.len())].clone());
        }
        if self.odd() {
            for i in (1..fields.len()).rev() {
                fields.swap(i, self.below(i + 1));
            }
        }
        fields.concat()
    }
    fn pb_any(&mut self, depth: usize) -> Vec<u8> {
        let mut f = Vec::new();
        for _ in 0..if self.odd() { self.below(3) } else { 1 } {
            let mut o = Vec::new();
            match self.below(if depth > 4 { 5 } else { 7 }) {
                0 => put_bytes_field(&mut o, 1, self.pick(STRINGS).as_bytes()),
                1 => o.extend_from_slice(&[2 << 3, self.below(2) as u8]),
                2 => {
                    o.push(3 << 3);
                    put_varint(&mut o, self.next() >> self.below(64));
                }
                3 => {
                    o.push((4 << 3) | 1);
                    let d = [1.5, -0.0, f64::NAN, f64::INFINITY, 0.1];
                    let d = d[if self.odd() { self.below(5) } else { 0 }];
                    o.extend_from_slice(&d.to_le_bytes());
                }
                4 => {
                    let n = self.below(9);
                    let b = self.next().to_le_bytes();
                    put_bytes_field(&mut o, 7, &b[..n]);
                }
                5 => {
                    let n = self.below(4);
                    let items = (0..n).map(|_| field(1, &self.pb_any(depth + 1))).collect();
                    put_bytes_field(&mut o, 5, &self.message(items));
                }
                _ => {
                    let items = self.pb_attributes(1, depth + 1);
                    put_bytes_field(&mut o, 6, &self.message(items));
                }
            }
            f.push(o);
        }
        self.message(f)
    }
    fn pb_attributes(&mut self, number: u64, depth: usize) -> Vec<Vec<u8>> {
        let n = [0, 1, 4, 12][self.below(4)];
        let start = self.below(20);
        (0..n)
            .map(|i| {
                let k = if self.odd() {
                    self.pick(ODD_KEYS).into()
                } else {
                    format!("a{}", (i * 7 + start) % 30)
                };
                let mut f = vec![field(1, k.as_bytes()), field(2, &self.pb_any(depth))];
                if self.odd() {
                    f.remove(self.below(2));
                }
                field(number, &self.message(f))
            })
            .collect()
    }
    fn pb_request(&mut self) -> Vec<u8> {
        let mut rls = Vec::new();
        for _ in 0..self.below(3) {
            let attrs = self.pb_attributes(1, 1);
            let mut rl = vec![field(1, &self.message(attrs))];
            for _ in 0..self.below(3) {
                let mut sl = Vec::new();
                if self.percent(60) {
                    let mut s = vec![field(1, b"lib"), field(2, b"1")];
                    s.extend(self.pb_attributes(3, 1));
                    sl.push(field(1, &self.message(s)));
                }
                for _ in 0..self.below(4) {
                    let mut f = Vec::new();
                    for (number, percent) in [(1u8, 70), (11, 40)] {
                        if self.percent(percent) {
                            let t = if self.odd() { self.next() } else { NOW as u64 };
                            f.push([&[(number << 3) | 1][..], &t.to_le_bytes()].concat());
                        }
                    }
                    if self.percent(70) {
                        let mut o = vec![2 << 3];
                        let n = if self.odd() {
                            self.next()
                        } else {
                            self.below(25) as u64
                        };
                        put_varint(&mut o, n);
                        f.push(o);
                    }
                    if self.percent(50) {
                        f.push(field(3, self.pick(&["WARN", "", "boom"]).as_bytes()));
                    }
                    if self.percent(70) {
                        f.push(field(5, &self.pb_any(1)));
                    }
                    f.extend(self.pb_attributes(6, 1));
                    if self.percent(20) {
                        f.push(vec![7 << 3, self.below(3) as u8]);
                    }
                    if self.percent(40) {
                        f.push(vec![(8 << 3) | 5, self.below(2) as u8, 0, 0, 0]);
                    }
                    if self.percent(50) {
                        let id = [self.next().to_le_bytes(), [0; 8]].concat();
                        let odd = self.odd();
                        f.push(field(9, if odd { &id[..5] } else { &id }));
                        f.push(field(10, &id[if odd { 8..16 } else { 0..8 }]));
                    }
                    if self.percent(20) {
                        f.push(field(12, self.pick(&["my.event", ""]).as_bytes()));
                    }
                    sl.push(field(2, &self.message(f)));
                }
                rl.push(field(2, &self.message(sl)));
            }
            rls.push(field(1, &self.message(rl)));
        }
        self.message(rls)
    }
}

fn field(number: u64, b: &[u8]) -> Vec<u8> {
    let mut o = Vec::new();
    put_bytes_field(&mut o, number, b);
    o
}

/// Everything observable: `Debug` tells `-0.0` and `Int`/`UInt` apart.
fn show(r: &Result<Event>) -> String {
    match r {
        Ok(e) => format!("{e:?}"),
        Err(e) => format!("{:?}: {e}", e.kind()),
    }
}
fn show_all(r: &Result<Vec<Result<Event>>>) -> Vec<String> {
    match r {
        Ok(records) => records.iter().map(show).collect(),
        Err(e) => vec![format!("request: {:?}: {e}", e.kind())],
    }
}
fn records(r: Result<OtlpBatch>) -> Result<Vec<Result<Event>>> {
    r.map(|b| b.records)
}
fn bad_json(e: serde_json::Error) -> Error {
    Error::invalid_input(format!("invalid JSON: {e}"))
}

fn tenant() -> TenantId {
    TenantId::new("t").unwrap()
}

fn old_line(line: &str, lim: &Limits) -> Result<Event> {
    let v = serde_json::from_str(line).map_err(bad_json)?;
    json::event_from_json(&v, &tenant(), NOW, lim)
}

/// Outcomes of one generated payload per entry point: `(old, new)`.
fn json_outcomes(g: &mut Gen) -> Vec<(String, Vec<String>, Vec<String>)> {
    let (t, lim) = (tenant(), g.limits());
    let mut text = g.event_text().into_bytes();
    g.damage(&mut text);
    let text = String::from_utf8_lossy(&text).into_owned();
    let mut out = Vec::new();

    let old = [show(&old_line(&text, &lim))].to_vec();
    let new = crate::json::event_from_str(&text, &t, NOW, &lim);
    out.push((text.clone(), old.clone(), vec![show(&new)]));
    if let Ok(v) = serde_json::from_str(&text) {
        let new = crate::json::event_from_json(&v, &t, NOW, &lim);
        out.push((text.clone(), old, vec![show(&new)]));
    }

    let more = [text, g.event_text(), g.event_text()];
    let lines = more.join(g.pick(&["\n", "\r\n", "\n \n\n"]));
    let old = lines
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| show(&old_line(l, &lim)))
        .collect();
    let new = crate::json::events_from_ndjson(&lines, &t, NOW, &lim);
    let new = new.map(|r| show(&r)).collect();
    out.push((lines, old, new));

    let document = if g.percent(80) {
        g.array(&more)
    } else {
        more[0].clone()
    };
    let old = serde_json::from_str(&document)
        .map_err(bad_json)
        .and_then(|v| match v {
            serde_json::Value::Array(items) => Ok(items),
            v @ serde_json::Value::Object(_) => Ok(vec![v]),
            _ => Err(Error::invalid_input("expected a JSON object or array")),
        })
        .map(|items| {
            items
                .iter()
                .map(|v| json::event_from_json(v, &t, NOW, &lim))
                .collect()
        });
    let new = crate::json::events_from_document(&document, &t, NOW, &lim).map(Iterator::collect);
    let new = show_all(&new);
    out.push((document, show_all(&old), new));
    out
}

fn otlp_json_both(body: &[u8], lim: &Limits) -> (Vec<String>, Vec<String>) {
    let t = tenant();
    let old = serde_json::from_slice(body)
        .map_err(bad_json)
        .and_then(|v| otlp::map_export_request(&v, &t, NOW, lim));
    let new = crate::otlp::events_from_json(body, &t, NOW, lim);
    (show_all(&records(old)), show_all(&records(new)))
}
fn otlp_json_outcome(g: &mut Gen) -> (Vec<u8>, Vec<String>, Vec<String>) {
    let lim = g.limits();
    let mut body = g.otlp_text().into_bytes();
    g.damage(&mut body);
    let (old, new) = otlp_json_both(&body, &lim);
    (body, old, new)
}

fn otlp_proto_outcome(g: &mut Gen) -> (Vec<u8>, Vec<String>, Vec<String>) {
    let (t, lim) = (tenant(), g.limits());
    let mut body = g.pb_request();
    g.damage(&mut body);
    let old = otlp_proto::decode_export_request(&body)
        .and_then(|v| otlp::map_export_request(&v, &t, NOW, &lim));
    let new = crate::otlp_proto::events_from_protobuf(&body, &t, NOW, &lim);
    (body, show_all(&records(old)), show_all(&records(new)))
}

proptest! {
    #[test]
    fn json_equals_reference(seed in any::<u64>()) {
        let mut g = Gen::new(seed);
        for _ in 0..10 {
            for (input, old, new) in json_outcomes(&mut g) {
                prop_assert_eq!(old, new, "{}", input);
            }
        }
    }

    #[test]
    fn otlp_json_equals_reference(seed in any::<u64>()) {
        let mut g = Gen::new(seed);
        for _ in 0..10 {
            let (input, old, new) = otlp_json_outcome(&mut g);
            prop_assert_eq!(old, new, "{}", String::from_utf8_lossy(&input));
        }
    }

    #[test]
    fn otlp_proto_equals_reference(seed in any::<u64>()) {
        let mut g = Gen::new(seed);
        for _ in 0..10 {
            let (input, old, new) = otlp_proto_outcome(&mut g);
            prop_assert_eq!(old, new, "{:?}", input);
        }
    }
}

/// An attribute nested too deeply is an error even if it has no value. Too
/// rare among the generated payloads to rely on.
#[test]
fn attribute_without_value_is_checked_for_depth() {
    for (depth, attribute) in [
        (1, r#"{"key":"a"}"#),
        (
            2,
            r#"{"key":"a","value":{"kvlistValue":{"values":[{"key":"b"}]}}}"#,
        ),
    ] {
        let body = format!(
            r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{{"attributes":[{attribute}]}}]}}]}}]}}"#
        );
        for max_depth in 0..4 {
            let lim = Limits {
                max_depth,
                ..Limits::default()
            };
            let (old, new) = otlp_json_both(body.as_bytes(), &lim);
            assert_eq!(old, new, "max_depth {max_depth}: {body}");
            assert_eq!(
                new[0].contains("OTLP value nested too deeply"),
                max_depth < depth,
                "max_depth {max_depth}: {new:?}"
            );
        }
    }
}

/// The property tests are only worth something if the generated payloads
/// are often accepted and otherwise fail in every way the mapping knows.
#[test]
fn generated_payloads_reach_every_outcome() {
    let mut seen: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for seed in 0..300 {
        let mut g = Gen::new(seed);
        for _ in 0..10 {
            for (_, old, _) in json_outcomes(&mut g) {
                seen.entry("json").or_default().extend(old);
            }
            seen.entry("otlp")
                .or_default()
                .extend(otlp_json_outcome(&mut g).1);
            seen.entry("proto")
                .or_default()
                .extend(otlp_proto_outcome(&mut g).1);
        }
    }
    let limits = [
        "nesting exceeds",
        "attribute fields",
        "serialized size exceeds",
        "key longer than",
        "empty attribute key",
        "contains control characters",
        "older than the maximum",
    ];
    let mapping = [
        "nested too deeply",
        "duplicate attribute key",
        "collides with an OTLP mapping key",
        "traceId must be 32 hex characters",
        "timestamp beyond year 2262",
        "non-finite float",
    ];
    let expected: [(&str, Vec<&str>); 3] = [
        (
            "json",
            [
                &limits[..],
                &[
                    "invalid JSON: number out of range",
                    "invalid JSON: trailing characters",
                    "invalid JSON: EOF while parsing",
                    "event must be a JSON object",
                    "expected a JSON object or array",
                    "conflicts with `event_time`",
                    "conflicts with `severity`",
                    "conflicts with `body`",
                    "conflicts with `resource`",
                    "integer nanoseconds expected",
                    "RFC 3339 string or integer nanoseconds",
                    "invalid RFC 3339 timestamp",
                    "field `service`: must be a string",
                    "field `trace_id`: must be a string",
                    "field `trace_id`: must be 32 lowercase hex",
                    "integer severity number expected",
                    "field `severity`: must be a string or number",
                    "field `attributes`: must be an object",
                    "field `resource_attributes`: must be an object",
                    "`schema_version`: reserved field",
                    "present both at top level",
                    "field `severity_text`: must be 1..=64",
                ],
            ]
            .concat(),
        ),
        (
            "otlp",
            [
                &mapping[..],
                &[
                    "invalid JSON",
                    "attributes must be an array",
                    "attribute without key",
                    "unknown AnyValue variant",
                    "AnyValue must be an object",
                    "stringValue must be a string",
                    "bytesValue is not base64",
                    "resourceLogs must be an array",
                    "invalid int64",
                    "expected an integer",
                    "timeUnixNano: expected unsigned integer",
                    "timeUnixNano: invalid uint64",
                ],
            ]
            .concat(),
        ),
        (
            "proto",
            [
                &mapping[..],
                &[
                    "string field is not UTF-8",
                    "length exceeds message",
                    "truncated varint",
                    "unsupported wire type",
                    "field number 0",
                    "expected 2",
                ],
            ]
            .concat(),
        ),
    ];
    let mut missing = Vec::new();
    for (which, errors) in expected {
        let outcomes = &seen[which];
        let accepted = outcomes.iter().filter(|o| o.starts_with("Event")).count();
        if accepted * 4 < outcomes.len() {
            missing.push((which, "enough accepted payloads"));
        }
        let reached = |e: &str| outcomes.iter().any(|o| o.contains(e));
        missing.extend(errors.iter().filter(|e| !reached(e)).map(|e| (which, *e)));
    }
    assert!(missing.is_empty(), "never generated: {missing:?}");
}
