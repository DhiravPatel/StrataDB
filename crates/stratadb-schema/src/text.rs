//! String columns read in place: a decoded chunk is itself the text buffer
//! and each row is a span of it, so no heap allocation is made per row.
//!
//! [`ChunkSteps`] walks a chunk value by value without decoding it;
//! [`TextColumn`] is the result of walking a chunk of strings.

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{Error, Result};

use crate::codec::{encode_value, skip_value, tag, DecodeLimits};
use crate::Value;

/// Value tags of the shapes [`ChunkSteps`] recognizes without a [`Decoder`].
#[derive(Debug, Clone, Copy)]
struct Tags {
    string: u8,
    int: u8,
    uint: u8,
    timestamp: u8,
    float: u8,
}

impl Tags {
    /// Read off the encoder, which owns the numbering.
    fn new() -> Self {
        let tag = |v: Value| {
            let mut e = Encoder::new();
            encode_value(&mut e, &v);
            e.as_slice().first().copied().unwrap_or_default()
        };
        Self {
            string: tag(Value::String(String::new())),
            int: tag(Value::Int(0)),
            uint: tag(Value::UInt(0)),
            timestamp: tag(Value::Timestamp(0)),
            float: tag(Value::Float(0.0)),
        }
    }
}

/// Steps through the values of a decoded chunk, accepting exactly what
/// decoding them accepts (tags, lengths, limits, UTF-8, nesting, map key
/// order).
///
/// Each string must be valid UTF-8. Usually the whole chunk is: tags and
/// short lengths are ASCII. It is then checked once, and a string in it is
/// valid exactly when it starts and ends on character boundaries.
#[derive(Debug)]
pub struct ChunkSteps<'a> {
    buf: &'a [u8],
    /// The chunk, when all of it is UTF-8.
    text: Option<&'a str>,
    pos: usize,
    tags: Tags,
    lim: DecodeLimits,
}

impl<'a> ChunkSteps<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self::with_text(buf, std::str::from_utf8(buf).ok())
    }

    fn with_text(buf: &'a [u8], text: Option<&'a str>) -> Self {
        Self {
            buf,
            text,
            pos: 0,
            tags: Tags::new(),
            lim: DecodeLimits::default(),
        }
    }

    /// Run `f` on a decoder at the current position and move to where it
    /// stopped. This is the reference for every shape not recognized here,
    /// and names what is wrong with a corrupt one.
    #[inline(never)]
    pub fn decode<T>(
        &mut self,
        f: impl FnOnce(&mut Decoder<'a>, &DecodeLimits) -> Result<T>,
    ) -> Result<T> {
        let mut d = Decoder::new(self.buf, "column chunk");
        d.get_raw(self.pos)?;
        let v = f(&mut d, &self.lim)?;
        self.pos = d.position();
        Ok(v)
    }

    /// The `len` bytes at `start`, if they are there and valid UTF-8.
    #[inline]
    fn str_at(&self, start: usize, len: usize) -> Option<&'a str> {
        let end = start.checked_add(len)?;
        match self.text {
            Some(t) => t.get(start..end),
            None => std::str::from_utf8(self.buf.get(start..end)?).ok(),
        }
    }

    /// The presence marker of an `OptValue` row.
    #[inline]
    pub fn present(&mut self) -> Result<bool> {
        let marker = self.buf.get(self.pos).copied();
        if let Some(m @ (0 | 1)) = marker {
            self.pos += 1;
            return Ok(m == 1);
        }
        self.decode(|d, _| {
            let other = d.get_u8()?;
            Err(Error::corruption(
                "column",
                format!("invalid presence marker {other}"),
            ))
        })
    }

    /// Step over the next value if it is a string, returning it and where
    /// it starts. `None`: it is not, and nothing was stepped over.
    #[inline]
    pub fn string(&mut self) -> Result<Option<(usize, &'a str)>> {
        if self.buf.get(self.pos) != Some(&self.tags.string) {
            return Ok(None);
        }
        let at = self.pos + 2;
        if let Some(&len) = self.buf.get(self.pos + 1).filter(|l| **l < 0x80) {
            if let Some(s) = self.str_at(at, usize::from(len)) {
                self.pos = at + s.len();
                return Ok(Some((at, s)));
            }
        }
        let s = self.decode(|d, lim| {
            d.get_u8()?;
            d.get_str(lim.max_string_bytes)
        })?;
        Ok(Some((self.pos - s.len(), s)))
    }

    /// Step over one value.
    #[inline]
    pub fn skip_value(&mut self) -> Result<()> {
        let t = self.tags;
        let int = |tag: u8| tag == t.int || tag == t.uint || tag == t.timestamp;
        let len = match self.buf.get(self.pos..) {
            Some(&[tag, len, ..]) if tag == t.string && len < 0x80 => self
                .str_at(self.pos + 2, usize::from(len))
                .map(|s| 2 + s.len()),
            // Integers of one or two varint bytes.
            Some(&[tag, a, ..]) if int(tag) && a < 0x80 => Some(2),
            Some(&[tag, _, b, ..]) if int(tag) && (1..0x80).contains(&b) => Some(3),
            Some(rest) if rest.len() > 8 && rest[0] == t.float => Some(9),
            _ => None,
        };
        match len {
            Some(n) => {
                self.pos += n;
                Ok(())
            }
            None => self.decode(skip_value),
        }
    }

    /// Step over rows as long as they are missing or a short string, adding
    /// their spans to `spans` until it holds `rows`. `head` tells such a row
    /// from its first bytes: how many come before the text, and the text's
    /// length (`None` = missing).
    ///
    /// Does nothing unless the whole chunk is UTF-8. The byte before a
    /// string is then an ASCII one (its length), so the string starts at a
    /// character; where it ends has to be checked.
    #[inline]
    fn short_strings<const N: usize>(
        &mut self,
        rows: usize,
        spans: &mut Vec<(u32, u32)>,
        head: impl Fn(&[u8; N]) -> Option<(usize, Option<u8>)>,
    ) {
        if self.text.is_none() {
            return;
        }
        while spans.len() < rows {
            let Some((skip, len)) = self
                .buf
                .get(self.pos..)
                .and_then(|b| b.first_chunk())
                .and_then(&head)
            else {
                return;
            };
            let start = self.pos + skip;
            let Some(len) = len else {
                spans.push(MISSING);
                self.pos = start;
                continue;
            };
            let end = start + usize::from(len);
            // A continuation byte: the string ends inside a character.
            let whole = match self.buf.get(end) {
                Some(b) => b & 0xc0 != 0x80,
                None => end == self.buf.len(),
            };
            if !whole {
                return;
            }
            spans.push((start as u32, end as u32));
            self.pos = end;
        }
    }

    /// The next `OptStr` row (`None` = missing) and where its text starts.
    #[inline]
    pub fn opt_str(&mut self) -> Result<Option<(usize, &'a str)>> {
        match self.buf.get(self.pos) {
            Some(0) => {
                self.pos += 1;
                return Ok(None);
            }
            Some(&n) if n < 0x80 => {
                let at = self.pos + 1;
                if let Some(s) = self.str_at(at, usize::from(n - 1)) {
                    self.pos = at + s.len();
                    return Ok(Some((at, s)));
                }
            }
            _ => {}
        }
        let s = self.decode(|d, _| {
            let n = d.get_uvarint()?;
            let Some(len) = n.checked_sub(1) else {
                return Ok(None);
            };
            let len =
                usize::try_from(len).map_err(|_| Error::corruption("column", "length overflow"))?;
            std::str::from_utf8(d.get_raw(len)?)
                .map(Some)
                .map_err(|e| Error::corruption("column", format!("invalid UTF-8: {e}")))
        })?;
        Ok(s.map(|s| (self.pos - s.len(), s)))
    }

    /// The number of entries of a map.
    #[inline]
    pub fn map_len(&mut self) -> Result<usize> {
        if self.buf.get(self.pos) == Some(&0) {
            self.pos += 1;
            return Ok(0);
        }
        self.decode(|d, lim| d.get_len(lim.max_items, 2))
    }

    /// The next key of a map.
    #[inline]
    pub fn key(&mut self) -> Result<&'a str> {
        if let Some(&len) = self.buf.get(self.pos).filter(|l| **l < 0x80) {
            if let Some(s) = self.str_at(self.pos + 1, usize::from(len)) {
                self.pos += 1 + s.len();
                return Ok(s);
            }
        }
        self.decode(|d, lim| d.get_str(lim.max_string_bytes))
    }

    /// Fail unless every byte has been stepped over.
    pub fn finish(mut self) -> Result<()> {
        self.decode(|d, _| d.expect_end())
    }
}

/// Walks rows `0..n` telling which ones a selection wants (`None`: all).
#[derive(Debug, Clone)]
pub struct RowPicker<'a> {
    rest: &'a [u32],
    all: bool,
}

impl<'a> RowPicker<'a> {
    /// `select` must be strictly ascending row numbers below `rows`.
    pub fn new(select: Option<&'a [u32]>, rows: usize) -> Result<Self> {
        let rest = select.unwrap_or_default();
        if !rest.windows(2).all(|w| w[0] < w[1]) || rest.last().is_some_and(|r| *r as usize >= rows)
        {
            return Err(Error::internal(
                "row selection not ascending or out of range",
            ));
        }
        Ok(Self {
            rest,
            all: select.is_none(),
        })
    }

    /// Whether `row` is wanted; to be asked for every row in order.
    #[inline]
    pub fn take(&mut self, row: usize) -> bool {
        match self.rest.split_first() {
            Some((r, rest)) if *r as usize == row => {
                self.rest = rest;
                true
            }
            _ => self.all,
        }
    }
}

/// The span of a row without a value (never a position: chunks are smaller).
const MISSING: (u32, u32) = (u32::MAX, u32::MAX);

/// A column of optional strings as spans of one buffer.
#[derive(Debug, Clone)]
pub struct TextColumn {
    text: String,
    /// `(start, end)` per row, ascending, or [`MISSING`].
    spans: Vec<(u32, u32)>,
}

/// Collects the spans of a [`TextColumn`]: of the chunk itself, or of copies
/// when the chunk is not UTF-8 throughout.
struct Spans {
    spans: Vec<(u32, u32)>,
    copied: String,
    in_place: bool,
}

impl Spans {
    #[inline]
    fn push(&mut self, v: Option<(usize, &str)>) {
        self.spans.push(match v {
            None => MISSING,
            Some((at, s)) if self.in_place => (at as u32, (at + s.len()) as u32),
            Some((_, s)) => {
                let at = self.copied.len();
                self.copied.push_str(s);
                (at as u32, self.copied.len() as u32)
            }
        });
    }
}

impl TextColumn {
    /// The strings of an `OptValue` chunk of `rows` rows, or the chunk back
    /// when a selected row holds a value of another type. Rows outside
    /// `select` read as missing; they are validated like the others.
    pub fn from_opt_values(
        buf: Vec<u8>,
        rows: usize,
        select: Option<&[u32]>,
    ) -> Result<std::result::Result<Self, Vec<u8>>> {
        // A column of numbers shows in its first value: do not check its
        // bytes for UTF-8 first.
        if select.is_none() {
            let first = buf.iter().position(|b| *b != 0).filter(|i| *i < rows);
            let tag = first.and_then(|i| buf.get(i + 1));
            if tag.is_some_and(|t| *t != Tags::new().string) {
                return Ok(Err(buf));
            }
        }
        let short = |steps: &mut ChunkSteps<'_>, spans: &mut Vec<_>| {
            steps.short_strings(rows, spans, |head| match *head {
                [0, _, _] => Some((1, None)),
                [1, tag::STRING, len @ 0..0x80] => Some((3, Some(len))),
                _ => None,
            });
        };
        Self::collect(buf, rows, select, short, |steps, wanted| {
            if !steps.present()? {
                return Ok(Some(None));
            }
            Ok(match steps.string()? {
                Some(s) => Some(Some(s)),
                None if wanted => None,
                None => {
                    steps.skip_value()?;
                    Some(None)
                }
            })
        })
    }

    /// The strings of an `OptStr` chunk of `rows` rows. Rows outside
    /// `select` read as missing; they are validated like the others.
    pub fn from_opt_strs(buf: Vec<u8>, rows: usize, select: Option<&[u32]>) -> Result<Self> {
        let short = |steps: &mut ChunkSteps<'_>, spans: &mut Vec<_>| {
            steps.short_strings(rows, spans, |head| match *head {
                [0] => Some((1, None)),
                [n @ 1..0x80] => Some((1, Some(n - 1))),
                _ => None,
            });
        };
        Self::collect(buf, rows, select, short, |steps, _| {
            steps.opt_str().map(Some)
        })?
        .map_err(|_| Error::internal("a string chunk is always text"))
    }

    /// Steps through `rows` rows with `next` (given whether the row is
    /// wanted; `None` = not text, give the chunk back). When every row is
    /// wanted, `short` takes the rows it can first, any number of them.
    #[inline]
    #[allow(clippy::type_complexity)]
    fn collect(
        buf: Vec<u8>,
        rows: usize,
        select: Option<&[u32]>,
        short: impl Fn(&mut ChunkSteps<'_>, &mut Vec<(u32, u32)>),
        next: impl for<'b> Fn(&mut ChunkSteps<'b>, bool) -> Result<Option<Option<(usize, &'b str)>>>,
    ) -> Result<std::result::Result<Self, Vec<u8>>> {
        // Every encoding uses >= 1 byte per row.
        if rows > buf.len() {
            return Err(Error::corruption("column", "row count exceeds chunk size"));
        }
        if u32::try_from(buf.len()).is_err() {
            return Err(Error::corruption(
                "column",
                "string chunk larger than 4 GiB",
            ));
        }
        let mut pick = RowPicker::new(select, rows)?;
        let (whole, buf) = match String::from_utf8(buf) {
            Ok(s) => (Some(s), Vec::new()),
            Err(e) => (None, e.into_bytes()),
        };
        let mut steps = match &whole {
            Some(s) => ChunkSteps::with_text(s.as_bytes(), Some(s)),
            None => ChunkSteps::with_text(&buf, None),
        };
        let mut out = Spans {
            spans: Vec::with_capacity(rows),
            copied: String::new(),
            in_place: whole.is_some(),
        };
        while out.spans.len() < rows {
            if select.is_none() {
                short(&mut steps, &mut out.spans);
            }
            let row = out.spans.len();
            if row == rows {
                break;
            }
            let wanted = pick.take(row);
            let Some(v) = next(&mut steps, wanted)? else {
                return Ok(Err(whole.map_or(buf, String::into_bytes)));
            };
            out.push(v.filter(|_| wanted));
        }
        steps.finish()?;
        Ok(Ok(Self {
            text: whole.unwrap_or(out.copied),
            spans: out.spans,
        }))
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Row `i` (`None` = missing). Panics if `i >= len`.
    #[inline]
    pub fn get(&self, i: usize) -> Option<&str> {
        let (start, end) = self.spans[i];
        // `MISSING` is out of range, and spans fall on char boundaries.
        self.text.get(start as usize..end as usize)
    }

    /// Where row `i` is in [`TextColumn::text`] (`None` = missing). Rows'
    /// spans are ascending and disjoint. Panics if `i >= len`.
    #[inline]
    pub fn span(&self, i: usize) -> Option<std::ops::Range<usize>> {
        let (start, end) = self.spans[i];
        ((start, end) != MISSING).then_some(start as usize..end as usize)
    }

    /// Row `i` as [`encode_string_value`] writes it, when the buffer has
    /// exactly those bytes there (a short string of an `OptValue` chunk).
    /// Panics if `i >= len`.
    ///
    /// [`encode_string_value`]: crate::codec::encode_string_value
    #[inline]
    pub fn encoded(&self, i: usize) -> Option<&[u8]> {
        let (start, end) = self.spans[i];
        let head = (start as usize).checked_sub(2)?;
        let bytes = self.text.as_bytes().get(head..end as usize)?;
        match bytes {
            [tag::STRING, len, s @ ..] if *len < 0x80 && usize::from(*len) == s.len() => {
                Some(bytes)
            }
            _ => None,
        }
    }

    /// The buffer rows are spans of. Text between them belongs to no row.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Approximate heap bytes held.
    pub fn approx_bytes(&self) -> usize {
        self.text.capacity() + self.spans.capacity() * std::mem::size_of::<(u32, u32)>()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use proptest::sample::Index;

    use super::*;
    use crate::codec::{decode_value, encode_map};

    fn arb_string() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => "[ -~]{0,20}",
            2 => ".{0,12}",
            // Lengths of two varint bytes.
            1 => "[a-z]{120,140}",
            1 => "(\u{e9}|\u{4e2d}|\u{1f600}){40,50}",
        ]
    }

    fn arb_value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            6 => arb_string().prop_map(Value::String),
            1 => Just(Value::Null),
            1 => any::<bool>().prop_map(Value::Bool),
            1 => any::<i64>().prop_map(Value::Int),
            1 => (-9000i64..9000).prop_map(Value::Int),
            1 => any::<u64>().prop_map(Value::UInt),
            1 => (0u64..9000).prop_map(Value::UInt),
            1 => any::<f64>().prop_map(Value::Float),
            1 => any::<i64>().prop_map(Value::Timestamp),
            1 => prop::collection::vec(any::<u8>(), 0..9).prop_map(Value::Bytes),
        ];
        leaf.prop_recursive(3, 12, 4, |v| {
            prop_oneof![
                prop::collection::vec(v.clone(), 0..4).prop_map(Value::List),
                prop::collection::btree_map("[a-c]{0,2}", v, 0..4).prop_map(Value::Map),
            ]
        })
    }

    /// Damage to a chunk: bytes overwritten, then the end cut off.
    type Damage = (Vec<(Index, u8)>, Option<Index>);

    fn arb_damage() -> impl Strategy<Value = Damage> {
        let byte = prop_oneof![any::<u8>(), 0u8..12, Just(0x80u8), Just(0xffu8)];
        (
            prop::collection::vec((any::<Index>(), byte), 0..3),
            prop::option::weighted(0.2, any::<Index>()),
        )
    }

    fn damage(buf: &mut Vec<u8>, (bytes, cut): &Damage) {
        if buf.is_empty() {
            return;
        }
        for (i, b) in bytes {
            let i = i.index(buf.len());
            buf[i] = *b;
        }
        if let Some(c) = cut {
            buf.truncate(c.index(buf.len()));
        }
    }

    fn opt_values(rows: &[Option<Value>]) -> Vec<u8> {
        let mut e = Encoder::new();
        for v in rows {
            e.put_u8(u8::from(v.is_some()));
            if let Some(v) = v {
                encode_value(&mut e, v);
            }
        }
        e.into_inner()
    }

    /// Reference: every value decoded.
    fn decode_values(buf: &[u8], rows: usize) -> Result<Vec<Option<Value>>> {
        let mut d = Decoder::new(buf, "column chunk");
        let mut out = Vec::new();
        for _ in 0..rows {
            out.push(match d.get_u8()? {
                0 => None,
                1 => Some(decode_value(&mut d, &DecodeLimits::default())?),
                m => return Err(Error::corruption("column", format!("marker {m}"))),
            });
        }
        d.expect_end()?;
        Ok(out)
    }

    /// Reference: every `OptStr` row decoded.
    fn decode_strs(buf: &[u8], rows: usize) -> Result<Vec<Option<String>>> {
        let mut d = Decoder::new(buf, "column chunk");
        let mut out = Vec::new();
        for _ in 0..rows {
            let n = d.get_uvarint()?;
            out.push(match n.checked_sub(1) {
                None => None,
                Some(len) => {
                    let raw = d.get_raw(usize::try_from(len).unwrap_or(usize::MAX))?;
                    let s = std::str::from_utf8(raw)
                        .map_err(|e| Error::corruption("column", e.to_string()))?;
                    Some(s.to_owned())
                }
            });
        }
        d.expect_end()?;
        Ok(out)
    }

    fn selection(mask: &[bool], rows: usize) -> Vec<u32> {
        (0..rows as u32)
            .filter(|i| mask.get(*i as usize % mask.len().max(1)) != Some(&false))
            .collect()
    }

    /// Strings of an `OptValue` chunk are read as they are encoded, if the
    /// chunk is kept as it is. One with a longer string is not: the length
    /// takes two bytes, which are not UTF-8.
    #[test]
    fn encoded_strings_are_found_in_place() {
        let text = |strings: &[&str]| {
            let mut rows: Vec<_> = strings.iter().map(|s| Some(Value::from(*s))).collect();
            rows.push(None);
            TextColumn::from_opt_values(opt_values(&rows), rows.len(), None)
                .unwrap()
                .unwrap()
        };
        let short = ["", "a", "caf\u{e9}", &"x".repeat(127)];
        let t = text(&short);
        for (i, s) in short.iter().enumerate() {
            let mut e = Encoder::new();
            crate::codec::encode_string_value(&mut e, s);
            assert_eq!(t.encoded(i), Some(e.as_slice()), "{s:?}");
        }
        assert_eq!(t.encoded(short.len()), None);

        let mixed = ["a", &"y".repeat(128), "b"];
        let t = text(&mixed);
        for (i, s) in mixed.iter().enumerate() {
            assert_eq!((t.get(i), t.encoded(i)), (Some(*s), None));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// Text accepts and rejects exactly the chunks decoding does, and
        /// reads the same strings, whichever rows are selected.
        #[test]
        fn text_of_values_equals_decoding(
            rows in prop::collection::vec(prop::option::of(arb_value()), 0..12),
            all_strings in any::<bool>(),
            hurt in arb_damage(),
            mask in prop::option::of(prop::collection::vec(any::<bool>(), 1..12)),
        ) {
            let mut rows = rows;
            if all_strings {
                rows.retain(|v| matches!(v, None | Some(Value::String(_))));
            }
            let mut buf = opt_values(&rows);
            damage(&mut buf, &hurt);
            let want = decode_values(&buf, rows.len());
            let sel = mask.map(|m| selection(&m, rows.len()));
            let picked = |i: usize| sel.as_ref().is_none_or(|s| s.contains(&(i as u32)));
            match TextColumn::from_opt_values(buf.clone(), rows.len(), sel.as_deref()) {
                Ok(Ok(t)) => {
                    let want = want.expect("text of a chunk that does not decode");
                    prop_assert_eq!(t.len(), want.len());
                    for (i, w) in want.iter().enumerate() {
                        let w = w.as_ref().filter(|_| picked(i));
                        let got = t.get(i).map(|s| Value::String(s.to_owned()));
                        prop_assert_eq!(got.as_ref(), w);
                        prop_assert_eq!(t.span(i).map(|r| &t.text()[r]), t.get(i));
                        if let Some(bytes) = t.encoded(i) {
                            let mut e = Encoder::new();
                            encode_value(&mut e, w.expect("an encoding of a missing row"));
                            prop_assert_eq!(bytes, e.as_slice());
                        }
                    }
                }
                Ok(Err(back)) => {
                    prop_assert_eq!(&back, &buf);
                    if let Ok(want) = want {
                        let not_text = want.iter().enumerate().any(|(i, v)| {
                            picked(i) && !matches!(v, None | Some(Value::String(_)))
                        });
                        prop_assert!(not_text);
                    }
                }
                Err(e) => prop_assert!(want.is_err(), "{e}, but it decodes"),
            }
        }

        #[test]
        fn text_of_strings_equals_decoding(
            rows in prop::collection::vec(prop::option::of(arb_string()), 0..12),
            hurt in arb_damage(),
            mask in prop::option::of(prop::collection::vec(any::<bool>(), 1..12)),
        ) {
            let mut e = Encoder::new();
            for s in &rows {
                match s {
                    None => e.put_u8(0),
                    Some(s) => {
                        e.put_uvarint(s.len() as u64 + 1);
                        e.put_raw(s.as_bytes());
                    }
                }
            }
            let mut buf = e.into_inner();
            damage(&mut buf, &hurt);
            let want = decode_strs(&buf, rows.len());
            let sel = mask.map(|m| selection(&m, rows.len()));
            let picked = |i: usize| sel.as_ref().is_none_or(|s| s.contains(&(i as u32)));
            match TextColumn::from_opt_strs(buf, rows.len(), sel.as_deref()) {
                Ok(t) => {
                    let want = want.expect("text of a chunk that does not decode");
                    prop_assert_eq!(t.len(), want.len());
                    for (i, w) in want.iter().enumerate() {
                        let w = w.as_deref().filter(|_| picked(i));
                        prop_assert_eq!(t.get(i), w);
                        if let Some(bytes) = t.encoded(i) {
                            let mut e = Encoder::new();
                            crate::codec::encode_string_value(&mut e, w.unwrap_or("?"));
                            prop_assert_eq!(bytes, e.as_slice());
                        }
                    }
                }
                Err(e) => prop_assert!(want.is_err(), "{e}, but it decodes"),
            }
        }

        /// Stepping over values and maps moves exactly as far as decoding
        /// them, and fails exactly when decoding fails.
        #[test]
        fn steps_equal_decoding(
            maps in prop::collection::vec(
                prop::collection::btree_map("[a-d.]{0,3}", arb_value(), 0..5),
                1..6,
            ),
            hurt in arb_damage(),
        ) {
            let mut e = Encoder::new();
            maps.iter().for_each(|m: &BTreeMap<String, Value>| encode_map(&mut e, m));
            let mut buf = e.into_inner();
            damage(&mut buf, &hurt);
            let mut steps = ChunkSteps::new(&buf);
            let mut d = Decoder::new(&buf, "column chunk");
            let lim = DecodeLimits::default();
            for _ in 0..maps.len() {
                let n = d.get_len(lim.max_items, 2);
                let got = steps.map_len();
                prop_assert_eq!(n.is_ok(), got.is_ok());
                let (Ok(n), Ok(got)) = (n, got) else { return Ok(()) };
                prop_assert_eq!(n, got);
                for _ in 0..n {
                    let (k, got) = (d.get_str(lim.max_string_bytes), steps.key());
                    prop_assert_eq!(k.is_ok(), got.is_ok());
                    let (Ok(k), Ok(got)) = (k, got) else { return Ok(()) };
                    prop_assert_eq!(k, got);
                    let (v, got) = (decode_value(&mut d, &lim), steps.skip_value());
                    prop_assert_eq!(v.is_ok(), got.is_ok(), "{:?} {:?}", v, got);
                    if v.is_err() {
                        return Ok(());
                    }
                    prop_assert_eq!(d.position(), steps.pos);
                }
            }
            prop_assert_eq!(d.expect_end().is_ok(), steps.finish().is_ok());
        }
    }

    /// A string that ends inside a character is damage, also when the rest
    /// of the character could be the next row's length and all else fits.
    #[test]
    fn a_string_ending_inside_a_character_is_an_error() {
        // Two bytes, "a" and half of "\u{e9}"; the other half and 1 are the
        // varint 169: a string of 168 bytes.
        let mut chunk = vec![3, b'a', 0xc3, 0xa9, 1];
        chunk.extend([b'x'; 168]);
        assert!(std::str::from_utf8(&chunk).is_ok());
        assert!(TextColumn::from_opt_strs(chunk, 2, None).is_err());
    }

    #[test]
    fn a_chunk_that_is_not_utf8_throughout_still_reads_its_strings() {
        // The bytes of a value are not text, the strings around them are.
        let rows = [
            Some(Value::String("a\u{e9}".into())),
            Some(Value::Bytes(vec![0xff, 0xfe])),
            None,
            Some(Value::String("b".repeat(200))),
        ];
        let buf = opt_values(&rows);
        assert!(std::str::from_utf8(&buf).is_err());
        let t = TextColumn::from_opt_values(buf.clone(), 4, Some(&[0, 3]))
            .unwrap()
            .unwrap();
        assert_eq!(t.get(0), Some("a\u{e9}"));
        assert_eq!((t.get(1), t.get(2)), (None, None));
        assert_eq!(t.get(3).map(str::len), Some(200));
        // Selecting the bytes: not text, the chunk comes back.
        assert_eq!(
            TextColumn::from_opt_values(buf.clone(), 4, Some(&[1]))
                .unwrap()
                .unwrap_err(),
            buf
        );
    }

    #[test]
    fn a_length_ending_inside_a_character_is_corrupt() {
        let mut buf = opt_values(&[Some(Value::String("\u{e9}\u{e9}".into())), None]);
        // [present, tag, len, c3 a9 c3 a9, missing]: a length of 3 splits
        // the second character, and the chunk as a whole stays UTF-8.
        assert_eq!(buf[2], 4);
        buf[2] = 3;
        assert!(std::str::from_utf8(&buf).is_ok());
        for select in [None, Some(&[1u32][..])] {
            assert!(TextColumn::from_opt_values(buf.clone(), 2, select).is_err());
        }
        assert!(decode_values(&buf, 2).is_err());
    }

    #[test]
    fn unusable_selections_and_row_counts_are_refused() {
        let buf = opt_values(&[None, Some(Value::String("x".into())), None]);
        for bad in [&[1u32, 1][..], &[2, 1], &[3], &[0, u32::MAX]] {
            assert!(TextColumn::from_opt_values(buf.clone(), 3, Some(bad)).is_err());
            assert!(RowPicker::new(Some(bad), 3).is_err());
        }
        assert!(TextColumn::from_opt_values(buf.clone(), 2, None).is_err());
        assert!(TextColumn::from_opt_values(buf.clone(), 4, None).is_err());
        assert!(TextColumn::from_opt_values(buf, usize::MAX, None).is_err());
        let none = TextColumn::from_opt_values(Vec::new(), 0, Some(&[]))
            .unwrap()
            .unwrap();
        assert!(none.is_empty());
    }
}
