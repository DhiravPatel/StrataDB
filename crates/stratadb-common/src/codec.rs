//! Little-endian binary encoding primitives with bounds-checked decoding.
//!
//! Invariants (spec §26.3):
//! * Decoding untrusted bytes never panics.
//! * Decoding never allocates more than the remaining input length for any
//!   length-prefixed field, so memory use is bounded by input size.
//! * Varints are canonical: overlong or overflowing encodings are rejected.

use crate::error::{Error, Result};

/// Maximum bytes in a LEB128-encoded u64.
pub const MAX_VARINT_LEN: usize = 10;

/// Append-only encoder over a `Vec<u8>`.
#[derive(Debug, Default)]
pub struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    pub fn from_vec(buf: Vec<u8>) -> Self {
        Self { buf }
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn into_inner(self) -> Vec<u8> {
        self.buf
    }

    pub fn put_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn put_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_bits().to_le_bytes());
    }

    pub fn put_uvarint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    /// Zig-zag encoded signed varint.
    pub fn put_ivarint(&mut self, v: i64) {
        self.put_uvarint(((v << 1) ^ (v >> 63)) as u64);
    }

    pub fn put_raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// A byte string after its length as a `u32`.
    pub fn put_bytes_u32(&mut self, bytes: &[u8]) {
        self.put_u32(bytes.len() as u32);
        self.buf.extend_from_slice(bytes);
    }

    /// Length-prefixed (uvarint) byte string.
    pub fn put_bytes(&mut self, bytes: &[u8]) {
        self.put_uvarint(bytes.len() as u64);
        self.buf.extend_from_slice(bytes);
    }

    pub fn put_str(&mut self, s: &str) {
        self.put_bytes(s.as_bytes());
    }
}

/// Bounds-checked decoder. `what` names the structure being decoded so that
/// corruption errors identify their location.
///
/// The small reads are inlined into the row loops of the callers; building an
/// error is kept out of line so that it costs them nothing.
#[derive(Debug, Clone)]
pub struct Decoder<'a> {
    /// Input not consumed yet.
    rest: &'a [u8],
    /// Length of the whole input.
    len: usize,
    what: &'static str,
}

impl<'a> Decoder<'a> {
    pub fn new(buf: &'a [u8], what: &'static str) -> Self {
        Self {
            rest: buf,
            len: buf.len(),
            what,
        }
    }

    #[inline]
    pub fn position(&self) -> usize {
        self.len - self.rest.len()
    }

    #[inline]
    pub fn remaining(&self) -> usize {
        self.rest.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    #[cold]
    #[inline(never)]
    fn err(&self, detail: impl Into<String>) -> Error {
        Error::corruption(
            format!("{} at byte {}", self.what, self.position()),
            detail.into(),
        )
    }

    /// Fail unless every byte has been consumed.
    pub fn expect_end(&self) -> Result<()> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(self.err(format!("{} unexpected trailing bytes", self.remaining())))
        }
    }

    #[cold]
    #[inline(never)]
    fn truncated(&self, n: usize) -> Error {
        self.err(format!(
            "truncated: need {n} bytes, have {}",
            self.remaining()
        ))
    }

    #[inline]
    pub fn get_raw(&mut self, n: usize) -> Result<&'a [u8]> {
        match self.rest.split_at_checked(n) {
            Some((s, rest)) => {
                self.rest = rest;
                Ok(s)
            }
            None => Err(self.truncated(n)),
        }
    }

    #[inline]
    fn get_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        match self.rest.split_first_chunk::<N>() {
            Some((a, rest)) => {
                self.rest = rest;
                Ok(*a)
            }
            None => Err(self.truncated(N)),
        }
    }

    #[inline]
    pub fn get_u8(&mut self) -> Result<u8> {
        Ok(self.get_array::<1>()?[0])
    }

    #[inline]
    pub fn get_u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.get_array()?))
    }

    #[inline]
    pub fn get_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.get_array()?))
    }

    #[inline]
    pub fn get_u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.get_array()?))
    }

    #[inline]
    pub fn get_i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.get_array()?))
    }

    #[inline]
    pub fn get_f64(&mut self) -> Result<f64> {
        Ok(f64::from_bits(u64::from_le_bytes(self.get_array()?)))
    }

    /// The `f64` after the byte `tag`, if these are the next bytes; else
    /// `None`, with nothing consumed.
    #[inline]
    pub fn get_tagged_f64(&mut self, tag: u8) -> Option<f64> {
        let (t, rest) = self.rest.split_first()?;
        let (x, rest) = rest.split_first_chunk().filter(|_| *t == tag)?;
        self.rest = rest;
        Some(f64::from_bits(u64::from_le_bytes(*x)))
    }

    #[inline]
    pub fn get_uvarint(&mut self) -> Result<u64> {
        // Most varints are lengths, counts and codes below 128.
        match self.rest.split_first() {
            Some((&b, rest)) if b < 0x80 => {
                self.rest = rest;
                Ok(u64::from(b))
            }
            _ => self
                .get_long_uvarint()
                .ok_or_else(|| self.invalid_uvarint()),
        }
    }

    /// A varint of any length; `None`, with nothing consumed, if it is invalid.
    #[inline(never)]
    fn get_long_uvarint(&mut self) -> Option<u64> {
        // Up to eight bytes at once: the first byte without the high bit
        // ends the varint, and the 7-bit groups are moved together pairwise.
        if let Some(w) = self.rest.first_chunk::<8>() {
            let w = u64::from_le_bytes(*w);
            let ends = !w & 0x8080_8080_8080_8080;
            if ends != 0 {
                let bits = ends.trailing_zeros() + 1;
                let w = w & (u64::MAX >> (64 - bits));
                // Overlong: the last of several bytes is zero.
                if bits > 8 && w >> (bits - 8) == 0 {
                    return None;
                }
                self.rest = self.rest.get(bits as usize / 8..)?;
                let w = (w & 0x007f_007f_007f_007f) | ((w & 0x7f00_7f00_7f00_7f00) >> 1);
                let w = (w & 0x0000_3fff_0000_3fff) | ((w & 0x3fff_0000_3fff_0000) >> 2);
                return Some((w & 0x0fff_ffff) | ((w & 0x0fff_ffff_0000_0000) >> 4));
            }
        }
        let mut result: u64 = 0;
        for (i, b) in self.rest.iter().take(MAX_VARINT_LEN).enumerate() {
            let low = u64::from(b & 0x7f);
            result |= low << (7 * i);
            if b & 0x80 == 0 {
                let overlong = i > 0 && *b == 0;
                let overflow = i == MAX_VARINT_LEN - 1 && low > 1;
                if overlong || overflow {
                    return None;
                }
                self.rest = self.rest.get(i + 1..)?;
                return Some(result);
            }
        }
        None
    }

    /// Why the varint at the current position is invalid (consumes it).
    #[cold]
    #[inline(never)]
    fn invalid_uvarint(&mut self) -> Error {
        for i in 0..MAX_VARINT_LEN {
            let b = match self.get_u8() {
                Ok(b) => b,
                Err(e) => return e,
            };
            if i == MAX_VARINT_LEN - 1 && b & 0x7f > 1 {
                return self.err("varint overflows u64");
            }
            if b & 0x80 == 0 {
                return self.err("non-canonical (overlong) varint");
            }
        }
        self.err("varint longer than 10 bytes")
    }

    #[inline]
    pub fn get_ivarint(&mut self) -> Result<i64> {
        let u = self.get_uvarint()?;
        Ok(((u >> 1) as i64) ^ -((u & 1) as i64))
    }

    /// Read a varint used as a length or count and check it against both an
    /// explicit cap and the remaining input (each element needs >= `min_elem_bytes`).
    #[inline]
    pub fn get_len(&mut self, max: usize, min_elem_bytes: usize) -> Result<usize> {
        let n = self.get_uvarint()?;
        let n = usize::try_from(n).map_err(|_| self.err("length does not fit in usize"))?;
        if n > max {
            return Err(self.over_limit("length", n, max));
        }
        if n.saturating_mul(min_elem_bytes.max(1)) > self.remaining() && min_elem_bytes > 0 {
            return Err(self.implausible_len(n));
        }
        Ok(n)
    }

    #[cold]
    #[inline(never)]
    fn over_limit(&self, what: &str, n: usize, max: usize) -> Error {
        self.err(format!("{what} {n} exceeds limit {max}"))
    }

    #[cold]
    #[inline(never)]
    fn implausible_len(&self, n: usize) -> Error {
        self.err(format!(
            "length {n} cannot fit in remaining {} bytes",
            self.remaining()
        ))
    }

    #[inline]
    pub fn get_bytes(&mut self, max: usize) -> Result<&'a [u8]> {
        let n = self.get_uvarint()?;
        let n = usize::try_from(n).map_err(|_| self.err("length does not fit in usize"))?;
        if n > max {
            return Err(self.over_limit("byte string length", n, max));
        }
        self.get_raw(n)
    }

    #[inline]
    pub fn get_str(&mut self, max: usize) -> Result<&'a str> {
        let b = self.get_bytes(max)?;
        std::str::from_utf8(b).map_err(|e| self.invalid_utf8(&e))
    }

    #[cold]
    #[inline(never)]
    fn invalid_utf8(&self, e: &std::str::Utf8Error) -> Error {
        self.err(format!("invalid UTF-8: {e}"))
    }

    /// [`Decoder::get_str`] for callers that only need the validation: the
    /// same inputs are rejected, but the bytes are returned as they are, which
    /// for ASCII text costs a fraction of building a `&str`.
    #[inline]
    pub fn get_str_bytes(&mut self, max: usize) -> Result<&'a [u8]> {
        let b = self.get_bytes(max)?;
        if !b.is_ascii() {
            std::str::from_utf8(b).map_err(|e| self.invalid_utf8(&e))?;
        }
        Ok(b)
    }

    pub fn get_string(&mut self, max: usize) -> Result<String> {
        self.get_str(max).map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {

    /// UTF-8 validation throughput (spec STRATA-SYS-08-016: >= 10 GB/s/core
    /// on ASCII-heavy input). Run with `cargo test --release -p
    /// stratadb-common codec::tests::utf8_validation_throughput -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "timing measurement"]
    fn utf8_validation_throughput() {
        let line = r#"{"service":"checkout","severity":"INFO","body":"request 12345 served in 17 ms","attributes":{"region":"eu-west-1"}}"#;
        let ascii: Vec<u8> = line.repeat((1 << 20) / line.len()).into_bytes();
        // ~2% multi-byte characters (names, symbols in log text).
        let mixed: Vec<u8> = line
            .replace("served", "servéd → ok")
            .repeat((1 << 20) / line.len())
            .into_bytes();
        for (name, buf) in [("ASCII JSON", &ascii), ("mixed (~2% multi-byte)", &mixed)] {
            let reps = 2000;
            let t = std::time::Instant::now();
            let mut ok = 0usize;
            for _ in 0..reps {
                ok += usize::from(std::str::from_utf8(std::hint::black_box(buf)).is_ok());
            }
            let gbs = (buf.len() * reps) as f64 / t.elapsed().as_secs_f64() / 1e9;
            assert_eq!(ok, reps);
            println!("std::str::from_utf8 {name:24} {gbs:6.2} GB/s");
        }
    }
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn varint_boundaries() {
        for v in [0u64, 1, 127, 128, 16383, 16384, u32::MAX as u64, u64::MAX] {
            let mut e = Encoder::new();
            e.put_uvarint(v);
            let mut d = Decoder::new(e.as_slice(), "t");
            assert_eq!(d.get_uvarint().unwrap(), v);
            d.expect_end().unwrap();
        }
    }

    #[test]
    fn rejects_overlong_and_overflow() {
        // 0 encoded with a redundant continuation byte.
        assert!(Decoder::new(&[0x80, 0x00], "t").get_uvarint().is_err());
        // 11-byte varint.
        assert!(Decoder::new(&[0xff; 11], "t").get_uvarint().is_err());
        // 10th byte > 1 overflows u64.
        let mut b = vec![0xffu8; 9];
        b.push(0x02);
        assert!(Decoder::new(&b, "t").get_uvarint().is_err());
    }

    /// The decoder before the one-byte fast path: one bounds check per byte.
    mod reference {
        use crate::error::{Error, Result};

        pub struct Decoder<'a> {
            buf: &'a [u8],
            pub pos: usize,
            what: &'static str,
        }

        impl<'a> Decoder<'a> {
            pub fn new(buf: &'a [u8], what: &'static str) -> Self {
                Self { buf, pos: 0, what }
            }

            fn remaining(&self) -> usize {
                self.buf.len() - self.pos
            }

            fn err(&self, detail: impl Into<String>) -> Error {
                Error::corruption(format!("{} at byte {}", self.what, self.pos), detail.into())
            }

            pub fn get_raw(&mut self, n: usize) -> Result<&'a [u8]> {
                if n > self.remaining() {
                    return Err(self.err(format!(
                        "truncated: need {n} bytes, have {}",
                        self.remaining()
                    )));
                }
                let s = &self.buf[self.pos..self.pos + n];
                self.pos += n;
                Ok(s)
            }

            fn get_array<const N: usize>(&mut self) -> Result<[u8; N]> {
                let s = self.get_raw(N)?;
                let mut a = [0u8; N];
                a.copy_from_slice(s);
                Ok(a)
            }

            pub fn get_u8(&mut self) -> Result<u8> {
                Ok(self.get_array::<1>()?[0])
            }

            pub fn get_u16(&mut self) -> Result<u16> {
                Ok(u16::from_le_bytes(self.get_array()?))
            }

            pub fn get_u32(&mut self) -> Result<u32> {
                Ok(u32::from_le_bytes(self.get_array()?))
            }

            pub fn get_u64(&mut self) -> Result<u64> {
                Ok(u64::from_le_bytes(self.get_array()?))
            }

            pub fn get_i64(&mut self) -> Result<i64> {
                Ok(i64::from_le_bytes(self.get_array()?))
            }

            pub fn get_f64(&mut self) -> Result<f64> {
                Ok(f64::from_bits(u64::from_le_bytes(self.get_array()?)))
            }

            pub fn get_uvarint(&mut self) -> Result<u64> {
                let mut result: u64 = 0;
                for i in 0..super::MAX_VARINT_LEN {
                    let b = self.get_u8()?;
                    let low = u64::from(b & 0x7f);
                    if i == super::MAX_VARINT_LEN - 1 && low > 1 {
                        return Err(self.err("varint overflows u64"));
                    }
                    result |= low << (7 * i);
                    if b & 0x80 == 0 {
                        if i > 0 && b == 0 {
                            return Err(self.err("non-canonical (overlong) varint"));
                        }
                        return Ok(result);
                    }
                }
                Err(self.err("varint longer than 10 bytes"))
            }

            pub fn get_ivarint(&mut self) -> Result<i64> {
                let u = self.get_uvarint()?;
                Ok(((u >> 1) as i64) ^ -((u & 1) as i64))
            }

            pub fn get_len(&mut self, max: usize, min_elem_bytes: usize) -> Result<usize> {
                let n = self.get_uvarint()?;
                let n = usize::try_from(n).map_err(|_| self.err("length does not fit in usize"))?;
                if n > max {
                    return Err(self.err(format!("length {n} exceeds limit {max}")));
                }
                if n.saturating_mul(min_elem_bytes.max(1)) > self.remaining() && min_elem_bytes > 0
                {
                    return Err(self.err(format!(
                        "length {n} cannot fit in remaining {} bytes",
                        self.remaining()
                    )));
                }
                Ok(n)
            }

            pub fn get_bytes(&mut self, max: usize) -> Result<&'a [u8]> {
                let n = self.get_uvarint()?;
                let n = usize::try_from(n).map_err(|_| self.err("length does not fit in usize"))?;
                if n > max {
                    return Err(self.err(format!("byte string length {n} exceeds limit {max}")));
                }
                self.get_raw(n)
            }

            pub fn get_str(&mut self, max: usize) -> Result<&'a str> {
                let b = self.get_bytes(max)?;
                std::str::from_utf8(b).map_err(|e| self.err(format!("invalid UTF-8: {e}")))
            }
        }
    }

    /// Encoded values, varints of every length (valid, overlong, overflowing)
    /// and noise, back to back and possibly cut.
    fn arb_input() -> impl Strategy<Value = Vec<u8>> {
        let piece = prop_oneof![
            (any::<u64>(), 0u32..64).prop_map(|(v, s)| {
                let mut e = Encoder::new();
                e.put_uvarint(v >> s);
                e.into_inner()
            }),
            (1usize..12, 0u8..4).prop_map(|(n, last)| {
                let mut v = vec![0xffu8; n];
                v.push(last);
                v
            }),
            "[a-z\u{e9}\u{4e2d}]{0,8}".prop_map(|s| {
                let mut e = Encoder::new();
                e.put_str(&s);
                e.into_inner()
            }),
            proptest::collection::vec(any::<u8>(), 0..12),
        ];
        (
            proptest::collection::vec(piece, 0..12),
            any::<prop::sample::Index>(),
            any::<bool>(),
        )
            .prop_map(|(pieces, cut, whole)| {
                let mut v = pieces.concat();
                if !whole && !v.is_empty() {
                    v.truncate(cut.index(v.len()));
                }
                v
            })
    }

    /// Every varint length, at the end of the input and followed by more.
    #[test]
    fn long_varints_agree_with_reference() {
        for len in 1..=11 {
            for last in [0u8, 1, 2, 0x7f, 0x80, 0xff] {
                for fill in [0x80u8, 0xff, 0xa5] {
                    for tail in [0usize, 1, 7, 8, 20] {
                        let mut b = vec![fill; len - 1];
                        b.push(last);
                        b.extend(std::iter::repeat_n(0x33, tail));
                        let mut new = Decoder::new(&b, "t");
                        let mut old = reference::Decoder::new(&b, "t");
                        let (n, o) = (new.get_uvarint(), old.get_uvarint());
                        assert_eq!(
                            n.map_err(|e| e.to_string()),
                            o.map_err(|e| e.to_string()),
                            "{b:x?}"
                        );
                        assert_eq!(new.position(), old.pos, "{b:x?}");
                    }
                }
            }
        }
    }

    #[test]
    fn truncated_reads_error() {
        let mut d = Decoder::new(&[1, 2, 3], "t");
        assert!(d.get_u32().is_err());
        let mut d = Decoder::new(&[5, b'a'], "t");
        assert!(d.get_bytes(100).is_err());
    }

    #[test]
    fn len_respects_remaining() {
        let mut e = Encoder::new();
        e.put_uvarint(1_000_000);
        let mut d = Decoder::new(e.as_slice(), "t");
        assert!(d.get_len(usize::MAX, 1).is_err());
    }

    proptest! {
        #[test]
        fn ivarint_roundtrip(v in any::<i64>()) {
            let mut e = Encoder::new();
            e.put_ivarint(v);
            let mut d = Decoder::new(e.as_slice(), "t");
            prop_assert_eq!(d.get_ivarint().unwrap(), v);
        }

        /// The decoder reads, rejects and reports exactly like the
        /// byte-by-byte one it replaced, from any input.
        #[test]
        fn decoder_agrees_with_reference(
            bytes in arb_input(),
            ops in proptest::collection::vec((0u8..13, 0usize..40), 1..40),
        ) {
            let mut new = Decoder::new(&bytes, "t");
            let mut old = reference::Decoder::new(&bytes, "t");
            for (op, arg) in ops {
                macro_rules! same {
                    ($m:ident $(, $a:expr)*) => {
                        prop_assert_eq!(
                            new.$m($($a),*).map(|v| format!("{v:?}")).map_err(|e| e.to_string()),
                            old.$m($($a),*).map(|v| format!("{v:?}")).map_err(|e| e.to_string())
                        )
                    };
                }
                match op {
                    0 => same!(get_u8),
                    1 => same!(get_u16),
                    2 => same!(get_u32),
                    3 => same!(get_u64),
                    4 => same!(get_i64),
                    5 => same!(get_f64),
                    6 | 7 => same!(get_uvarint),
                    8 => same!(get_ivarint),
                    9 => same!(get_len, arg * 7, arg % 4),
                    10 => same!(get_bytes, arg),
                    11 => same!(get_raw, arg / 4),
                    _ => {
                        // The validating read is `get_str` without the type.
                        let text = new.clone().get_str(arg).map(str::to_owned);
                        prop_assert_eq!(
                            new.get_str_bytes(arg).map(<[u8]>::to_vec).map_err(|e| e.to_string()),
                            text.as_ref().map(|s| s.clone().into_bytes()).map_err(|e| e.to_string())
                        );
                        prop_assert_eq!(
                            text.map_err(|e| e.to_string()),
                            old.get_str(arg).map(str::to_owned).map_err(|e| e.to_string())
                        );
                    }
                }
                prop_assert_eq!(new.position(), old.pos);
                prop_assert_eq!(new.remaining(), bytes.len() - old.pos);
                prop_assert_eq!(new.is_empty(), old.pos == bytes.len());
                prop_assert_eq!(new.expect_end().is_ok(), old.pos == bytes.len());
            }
        }

        #[test]
        fn decoder_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            let mut d = Decoder::new(&bytes, "fuzz");
            let _ = d.get_uvarint();
            let _ = d.get_str(16);
            let _ = d.get_len(8, 1);
            let _ = d.get_u64();
        }
    }
}
