//! Per-segment value distributions for cardinality estimation (spec
//! STRATA-SYS-12-003, IV.45; ADR-0049). Footer extension tag 5, optional:
//! readers that do not know it ignore it, so segment format versions are
//! unchanged. Built once per segment (flush, compaction, index rebuild),
//! never per insert.
//!
//! **What is recorded.** For the top-level string fields (service, severity
//! text, trace/span/event id), ingest time, and up to [`MAX_SKETCH_KEYS`]
//! attribute and resource keys each (the most frequent, ties by name), one
//! [`FieldDist`] over the field's *hashable* values (all but null, NaN,
//! lists and maps):
//! - **NDV:** the number of distinct values: exact while a segment has at
//!   most [`EXACT_LIMIT`] of them, else a HyperLogLog estimate;
//! - **HyperLogLog** registers (precision [`HLL_P`], standard error ≈ 3.3%),
//!   mergeable across segments by register-wise max;
//! - **most common values:** up to [`MAX_MCV`] value hashes with their
//!   counts (count ≥ 2). Exact while the NDV is exact; afterwards a
//!   Misra–Gries summary of [`MG_K`] counters, whose counts are lower bounds
//!   off by at most `(values - Σ counts) / (MG_K + 1)`;
//! - **equi-depth histogram** of the numbers (or timestamps, whichever
//!   occur more): at most [`HIST_BUCKETS`] buckets with exact min and max,
//!   inner bounds from a deterministic reservoir sample of [`SAMPLE`]
//!   values.
//!
//! `event_time` gets a histogram too. The body is excluded: it is nearly
//! unique, long, and filtered with `LIKE`, where none of this helps.
//!
//! **Use.** Only for estimates (EXPLAIN, the query log, the filter's initial
//! conjunct order). Pruning never uses this extension: an estimate can be
//! wrong, a pruning decision must not be.
//!
//! **Value hash v1** (persistent; the MCV and HyperLogLog contents depend
//! on it): `splitmix64` over 8-byte little-endian words of a type-tagged
//! encoding. Numbers hash as their `f64` value (`-0.0` as `0.0`), matching
//! the query engine's `=`, which compares numbers through `f64`.
//!
//! ```text
//! u8 version (=1) | uvarint rows | u8 hll precision (=10)
//! u8 has_event_time_hist | [hist]
//! uvarint nfields | per field:
//!   field id: u8 kind | [bytes key]          (as in the statistics extension)
//!   uvarint values | uvarint ndv | u8 flags (1 exact, 2 histogram)
//!   hll: u8 enc 0 → uvarint n, n × u16 (index << 6 | rank), ascending
//!            enc 1 → 768 bytes: 1024 × 6-bit registers, little-endian bits
//!   uvarint nmcv | nmcv × (u64 hash, uvarint count), count desc, hash asc
//!   [hist]                                   if flags & 2
//! hist: u8 kind (1 numbers: u64 f64 bits; 2 timestamps: ivarint) |
//!       uvarint count | uvarint nbounds (2..=HIST_BUCKETS+1) | bounds, ascending
//! ```

use std::collections::BTreeMap;

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{Error, Result};
use stratadb_schema::Value;

use crate::index_input::{short_word, IndexInput};
use crate::stats::StatField;
use crate::{Extension, RowRef};

pub const EXT_SKETCH: u16 = 5;
const VERSION: u8 = 1;
/// HyperLogLog precision: `2^HLL_P` registers.
pub const HLL_P: u32 = 10;
const M: usize = 1 << HLL_P;
/// Largest register value: the rank of a zero remainder.
const MAX_RANK: u8 = (64 - HLL_P + 1) as u8;
/// Packed dense registers: 6 bits each.
const DENSE_BYTES: usize = M * 6 / 8;
/// Distinct values counted exactly per field and segment.
pub const EXACT_LIMIT: usize = 1024;
/// Misra–Gries counters once a field exceeds [`EXACT_LIMIT`].
pub const MG_K: usize = 128;
/// Most common values kept per field.
pub const MAX_MCV: usize = 64;
/// Histogram buckets (spec: ≤ 256).
pub const HIST_BUCKETS: usize = 64;
/// Reservoir sample a histogram's inner bounds come from.
pub const SAMPLE: usize = 4096;
/// Attribute (and, separately, resource) keys with distributions.
pub const MAX_SKETCH_KEYS: usize = 64;

// ---------------------------------------------------------------- hashing

fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

const TAG_BOOL: u64 = 1;
const TAG_NUM: u64 = 2;
const TAG_TS: u64 = 3;
const TAG_STR: u64 = 4;
const TAG_BYTES: u64 = 5;

fn bytes_hash(tag: u64, b: &[u8]) -> u64 {
    let mut h = splitmix64(tag ^ (b.len() as u64).rotate_left(8));
    for w in b.chunks(8) {
        h = splitmix64(h ^ short_word(w));
    }
    h
}

fn num_hash(x: f64) -> Option<u64> {
    if x.is_nan() {
        return None;
    }
    let x = if x == 0.0 { 0.0 } else { x };
    Some(splitmix64(splitmix64(TAG_NUM) ^ x.to_bits()))
}

fn ts_hash(t: i64) -> u64 {
    splitmix64(splitmix64(TAG_TS) ^ t as u64)
}

/// Hash v1 of a string value (same as `value_hash(&Value::String(s))`).
pub fn str_hash(s: &str) -> u64 {
    bytes_hash(TAG_STR, s.as_bytes())
}

/// Hash v1 of a value; `None` for values no `=` can match (null, NaN) and
/// for lists and maps.
pub fn value_hash(v: &Value) -> Option<u64> {
    match v {
        Value::Null | Value::List(_) | Value::Map(_) => None,
        Value::Bool(b) => Some(splitmix64(splitmix64(TAG_BOOL) ^ u64::from(*b))),
        Value::Int(x) => num_hash(*x as f64),
        Value::UInt(x) => num_hash(*x as f64),
        Value::Float(x) => num_hash(*x),
        Value::Timestamp(t) => Some(ts_hash(*t)),
        Value::String(s) => Some(str_hash(s)),
        Value::Bytes(b) => Some(bytes_hash(TAG_BYTES, b)),
    }
}

/// Occurrences by value hash: open addressing with linear probing, at most
/// half full.
#[derive(Default)]
struct Counts {
    /// `(hash, count)`, count 0 in a free slot. The length is a power of
    /// two.
    slots: Vec<(u64, u64)>,
    len: usize,
    /// Random and odd, so that chosen values cannot pile up on a few slots.
    /// The counts do not depend on it.
    key: u64,
}

impl Counts {
    fn new() -> Self {
        Counts {
            slots: vec![(0, 0); 64],
            len: 0,
            key: ahash::RandomState::new().hash_one(0u8) | 1,
        }
    }

    /// The slot of `h`, or the free slot where it belongs.
    #[inline]
    fn slot(&self, h: u64) -> usize {
        let mask = self.slots.len() - 1;
        let bits = self.slots.len().trailing_zeros();
        let mut i = (h.wrapping_mul(self.key) >> (64 - bits)) as usize;
        while self.slots[i].1 != 0 && self.slots[i].0 != h {
            i = (i + 1) & mask;
        }
        i
    }

    /// Put `h`, not counted yet, in its free slot `i`.
    #[inline]
    fn insert(&mut self, i: usize, h: u64) {
        self.slots[i] = (h, 1);
        self.len += 1;
        if self.len * 2 > self.slots.len() {
            self.rebuild(self.slots.len() * 2, 0);
        }
    }

    /// Subtract `cut` from every count, drop those it uses up, and move the
    /// others to a table of `slots` slots.
    #[cold]
    fn rebuild(&mut self, slots: usize, cut: u64) {
        let old = std::mem::replace(&mut self.slots, vec![(0, 0); slots]);
        self.len = 0;
        for (h, c) in old {
            if c > cut {
                let i = self.slot(h);
                self.slots[i] = (h, c - cut);
                self.len += 1;
            }
        }
    }

    /// Subtract one from every count.
    fn decrement(&mut self) {
        let mut gone = 0;
        for (_, c) in &mut self.slots {
            gone += usize::from(*c == 1);
            *c = c.saturating_sub(1);
        }
        // Slots freed in the middle of a run of taken ones would hide the
        // rest of the run.
        if gone > 0 && gone < self.len {
            self.rebuild(self.slots.len(), 0);
        } else {
            self.len -= gone;
        }
    }
}

// ------------------------------------------------------------ HyperLogLog

/// HyperLogLog registers (`2^HLL_P`), estimated with Ertl's improved raw
/// estimator ("New cardinality estimation algorithms for HyperLogLog
/// sketches", 2017): no empirical bias tables, accurate from 0 to 2^64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hll {
    regs: Vec<u8>,
}

impl Default for Hll {
    fn default() -> Self {
        Hll { regs: vec![0; M] }
    }
}

impl Hll {
    pub fn add_hash(&mut self, h: u64) {
        stratadb_common::hll::add(&mut self.regs, HLL_P, h);
    }

    /// Union: register-wise max.
    pub fn merge(&mut self, other: &Hll) {
        stratadb_common::hll::merge(&mut self.regs, &other.regs);
    }

    pub fn is_empty(&self) -> bool {
        self.regs.iter().all(|&r| r == 0)
    }

    pub fn estimate(&self) -> f64 {
        stratadb_common::hll::estimate(&self.regs, HLL_P)
    }

    fn encode(&self, e: &mut Encoder) {
        let nz = self.regs.iter().filter(|&&r| r != 0).count();
        if nz * 2 < DENSE_BYTES {
            e.put_u8(0);
            e.put_uvarint(nz as u64);
            for (i, &r) in self.regs.iter().enumerate() {
                if r != 0 {
                    e.put_u16(((i as u16) << 6) | u16::from(r));
                }
            }
        } else {
            e.put_u8(1);
            let mut out = vec![0u8; DENSE_BYTES];
            for (i, &r) in self.regs.iter().enumerate() {
                let bit = i * 6;
                let v = u16::from(r) << (bit % 8);
                out[bit / 8] |= v as u8;
                if let Some(x) = out.get_mut(bit / 8 + 1) {
                    *x |= (v >> 8) as u8;
                }
            }
            e.put_raw(&out);
        }
    }

    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let bad = |what: &str| Error::corruption("column distributions extension", what.to_owned());
        let mut regs = vec![0u8; M];
        match d.get_u8()? {
            0 => {
                let n = d.get_len(M, 2)?;
                let mut last: Option<usize> = None;
                for _ in 0..n {
                    let x = d.get_u16()?;
                    let (i, r) = (usize::from(x >> 6), (x & 63) as u8);
                    if i >= M || r == 0 || r > MAX_RANK || last.is_some_and(|l| l >= i) {
                        return Err(bad("invalid sparse register"));
                    }
                    regs[i] = r;
                    last = Some(i);
                }
            }
            1 => {
                let raw = d.get_raw(DENSE_BYTES)?;
                for (i, slot) in regs.iter_mut().enumerate() {
                    let bit = i * 6;
                    let lo = u16::from(raw[bit / 8]);
                    let hi = raw.get(bit / 8 + 1).map_or(0, |&b| u16::from(b));
                    let r = (((hi << 8) | lo) >> (bit % 8)) as u8 & 63;
                    if r > MAX_RANK {
                        return Err(bad("invalid register"));
                    }
                    *slot = r;
                }
            }
            _ => return Err(bad("unknown register encoding")),
        }
        Ok(Hll { regs })
    }
}

// -------------------------------------------------------------- histogram

/// What a histogram's bounds are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistKind {
    Numbers,
    Timestamps,
}

/// An equi-depth histogram: `bounds[0]` and `bounds[last]` are the exact
/// min and max; each of the `bounds.len() - 1` buckets holds about the same
/// share of the `count` values.
#[derive(Debug, Clone, PartialEq)]
pub struct Hist {
    pub kind: HistKind,
    pub count: u64,
    pub bounds: Vec<f64>,
}

impl Hist {
    /// Estimated fraction of the values `< x` (`inclusive`: `<= x`),
    /// interpolating linearly inside a bucket.
    pub fn fraction_below(&self, x: f64, inclusive: bool) -> f64 {
        let b = &self.bounds;
        let (Some(&lo), Some(&hi)) = (b.first(), b.last()) else {
            return 0.5;
        };
        if x < lo || (x == lo && !inclusive && lo < hi) {
            return 0.0;
        }
        if x > hi || (x == hi && inclusive) {
            return 1.0;
        }
        let n = (b.len() - 1) as f64;
        if lo == hi {
            return if inclusive { 1.0 } else { 0.0 };
        }
        // Buckets whose upper bound is below x are wholly below it; equal
        // bounds (a heavy value) are split by `inclusive`.
        let full = if inclusive {
            b.partition_point(|&v| v <= x)
        } else {
            b.partition_point(|&v| v < x)
        };
        let i = full.saturating_sub(1).min(b.len() - 2);
        let (a, z) = (b[i], b[i + 1]);
        let within = if z > a {
            ((x - a) / (z - a)).clamp(0.0, 1.0)
        } else if inclusive {
            1.0
        } else {
            0.0
        };
        ((i as f64 + within) / n).clamp(0.0, 1.0)
    }

    /// Estimated fraction of the values in `[lo, hi]` (inclusive bounds;
    /// `None` = unbounded).
    pub fn fraction_between(&self, lo: Option<f64>, hi: Option<f64>) -> f64 {
        let below_hi = hi.map_or(1.0, |h| self.fraction_below(h, true));
        let below_lo = lo.map_or(0.0, |l| self.fraction_below(l, false));
        (below_hi - below_lo).max(0.0)
    }

    fn encode(&self, e: &mut Encoder) {
        e.put_u8(match self.kind {
            HistKind::Numbers => 1,
            HistKind::Timestamps => 2,
        });
        e.put_uvarint(self.count);
        e.put_uvarint(self.bounds.len() as u64);
        for &b in &self.bounds {
            match self.kind {
                HistKind::Numbers => e.put_u64(b.to_bits()),
                HistKind::Timestamps => e.put_ivarint(b as i64),
            }
        }
    }

    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let bad = |what: &str| Error::corruption("column distributions extension", what.to_owned());
        let kind = match d.get_u8()? {
            1 => HistKind::Numbers,
            2 => HistKind::Timestamps,
            _ => return Err(bad("unknown histogram kind")),
        };
        let count = d.get_uvarint()?;
        let n = d.get_len(HIST_BUCKETS + 1, 1)?;
        if n < 2 {
            return Err(bad("histogram with fewer than two bounds"));
        }
        let mut bounds = Vec::with_capacity(n);
        for _ in 0..n {
            let b = match kind {
                HistKind::Numbers => f64::from_bits(d.get_u64()?),
                HistKind::Timestamps => d.get_ivarint()? as f64,
            };
            if b.is_nan() || bounds.last().is_some_and(|&l| l > b) {
                return Err(bad("histogram bounds not ascending"));
            }
            bounds.push(b);
        }
        Ok(Hist {
            kind,
            count,
            bounds,
        })
    }
}

/// Deterministic reservoir sample (algorithm R, fixed seed) plus the exact
/// min and max.
#[derive(Debug, Clone)]
struct Reservoir {
    seen: u64,
    rng: u64,
    sample: Vec<f64>,
    min: f64,
    max: f64,
}

impl Default for Reservoir {
    fn default() -> Self {
        Reservoir {
            seen: 0,
            rng: 0x005E_ED0F_5EED,
            sample: Vec::new(),
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }
}

impl Reservoir {
    fn add(&mut self, x: f64) {
        self.min = self.min.min(x);
        self.max = self.max.max(x);
        if self.sample.len() < SAMPLE {
            self.sample.push(x);
        } else {
            self.rng = splitmix64(self.rng);
            // Uniform in 0..=seen by multiply-shift (no division).
            let j = ((u128::from(self.rng) * u128::from(self.seen + 1)) >> 64) as u64;
            if let Some(s) = self.sample.get_mut(j as usize) {
                *s = x;
            }
        }
        self.seen += 1;
    }

    fn finish(mut self, kind: HistKind) -> Option<Hist> {
        if self.seen == 0 {
            return None;
        }
        self.sample.sort_by(f64::total_cmp);
        let n = self.sample.len();
        let buckets = HIST_BUCKETS.min(n.max(1));
        let mut bounds = Vec::with_capacity(buckets + 1);
        bounds.push(self.min);
        for b in 1..buckets {
            let v = self.sample[b * (n - 1) / buckets];
            bounds.push(v.clamp(self.min, self.max));
        }
        bounds.push(self.max);
        if kind == HistKind::Timestamps {
            // Encoded as integers: keep the in-memory bounds identical to
            // the decoded ones.
            for b in &mut bounds {
                *b = (*b as i64) as f64;
            }
        }
        Some(Hist {
            kind,
            count: self.seen,
            bounds,
        })
    }
}

// ---------------------------------------------------------- field summary

/// The value distribution of one field over a segment's rows.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldDist {
    /// Hashable values (not null, NaN, list or map).
    pub values: u64,
    /// Distinct values (exact when `exact`).
    pub ndv: u64,
    /// NDV and MCV counts are exact.
    pub exact: bool,
    pub hll: Hll,
    /// `(value hash, count)`, count descending then hash ascending.
    pub mcv: Vec<(u64, u64)>,
    pub hist: Option<Hist>,
}

impl FieldDist {
    /// Estimated rows whose value equals the value hashing to `h`.
    pub fn eq_rows(&self, h: u64) -> f64 {
        if let Some(&(_, c)) = self.mcv.iter().find(|(x, _)| *x == h) {
            return c as f64;
        }
        if self.values == 0 {
            return 0.0;
        }
        let in_mcv: u64 = self.mcv.iter().map(|(_, c)| c).sum();
        let rest = self.values.saturating_sub(in_mcv) as f64;
        let rest_ndv = self.ndv.saturating_sub(self.mcv.len() as u64);
        if self.exact && (rest_ndv == 0 || rest == 0.0) {
            return 0.0; // every distinct value is listed: not present
        }
        // Values outside the list are no more common than its least one.
        let cap = self.mcv.last().map_or(f64::INFINITY, |&(_, c)| c as f64);
        (rest / rest_ndv.max(1) as f64).min(cap)
    }

    /// Estimated rows whose value is not the one hashing to `h`.
    pub fn ne_rows(&self, h: u64) -> f64 {
        (self.values as f64 - self.eq_rows(h)).max(0.0)
    }
}

#[derive(Default)]
struct FieldBuilder {
    values: u64,
    hll: Hll,
    counts: Counts,
    exact: bool,
    /// Count values (NDV exactness, common values); off for fields that
    /// are unique in practice (ingest time).
    count: bool,
    nums: Reservoir,
    ts: Reservoir,
}

impl FieldBuilder {
    fn new() -> Self {
        FieldBuilder {
            counts: Counts::new(),
            exact: true,
            count: true,
            ..Default::default()
        }
    }

    /// NDV from HyperLogLog and a histogram only.
    fn uncounted() -> Self {
        FieldBuilder {
            exact: false,
            count: false,
            ..Default::default()
        }
    }

    fn add(&mut self, v: &Value) {
        match v {
            Value::Int(x) => self.add_num(*x as f64),
            Value::UInt(x) => self.add_num(*x as f64),
            Value::Float(x) => self.add_num(*x),
            Value::Timestamp(t) => self.add_ts(*t),
            Value::String(s) => self.add_str(s),
            _ => {
                if let Some(h) = value_hash(v) {
                    self.add_hash(h);
                }
            }
        }
    }

    fn add_num(&mut self, x: f64) {
        if let Some(h) = num_hash(x) {
            self.nums.add(x);
            self.add_hash(h);
        }
    }

    fn add_ts(&mut self, t: i64) {
        self.ts.add(t as f64);
        self.add_hash(ts_hash(t));
    }

    fn add_str(&mut self, s: &str) {
        self.add_hash(str_hash(s));
    }

    fn add_hash(&mut self, h: u64) {
        self.values += 1;
        self.hll.add_hash(h);
        if !self.count {
            return;
        }
        let i = self.counts.slot(h);
        if self.counts.slots[i].1 != 0 {
            self.counts.slots[i].1 += 1;
        } else if self.counts.len < if self.exact { EXACT_LIMIT } else { MG_K } {
            self.counts.insert(i, h);
        } else {
            self.add_to_full();
        }
    }

    /// Count a new value when every counter is taken.
    #[cold]
    fn add_to_full(&mut self) {
        if self.exact {
            // Too many distinct values to count exactly: continue as a
            // Misra–Gries summary of the counts so far, plus this value.
            self.exact = false;
            reduce(&mut self.counts);
        } else {
            // Misra–Gries step: the new value and one occurrence of every
            // counted value cancel out.
            self.counts.decrement();
        }
    }

    fn finish(self) -> FieldDist {
        let ndv = if self.exact {
            self.counts.len as u64
        } else {
            (self.hll.estimate().round() as u64).clamp(1, self.values)
        };
        let mut mcv = self.counts.slots;
        mcv.retain(|&(_, c)| c >= 2);
        mcv.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        mcv.truncate(MAX_MCV);
        let hist = if self.nums.seen >= self.ts.seen {
            self.nums.finish(HistKind::Numbers)
        } else {
            self.ts.finish(HistKind::Timestamps)
        };
        FieldDist {
            values: self.values,
            ndv,
            exact: self.exact,
            hll: self.hll,
            mcv,
            hist,
        }
    }
}

/// Shrink a full exact table to a summary of [`MG_K`] counters by subtracting
/// the `(MG_K + 1)`-th largest count from all (the Misra–Gries merge
/// reduction; keeps the error bound). It is at least one, so this uses up the
/// value that no longer fitted as well.
fn reduce(counts: &mut Counts) {
    let mut cs: Vec<u64> = counts.slots.iter().map(|s| s.1).collect();
    let (_, &mut cut, _) = cs.select_nth_unstable_by(MG_K, |a, b| b.cmp(a));
    counts.rebuild((2 * MG_K).next_power_of_two(), cut);
}

// ---------------------------------------------------------------- the set

/// A segment's value distributions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DistSet {
    pub rows: u64,
    pub event_time: Option<Hist>,
    pub fields: BTreeMap<StatField, FieldDist>,
}

impl DistSet {
    /// Distributions of `rows`. Deterministic: equal rows give equal bytes.
    pub fn build(rows: &[RowRef<'_>]) -> Self {
        Self::from_input(&IndexInput::new(rows))
    }

    /// As [`DistSet::build`], from rows that are already grouped by key.
    pub fn from_input(input: &IndexInput<'_>) -> Self {
        let top = [
            StatField::Service,
            StatField::SeverityText,
            StatField::TraceId,
            StatField::SpanId,
            StatField::EventId,
        ];
        let mut tops: Vec<FieldBuilder> = top.iter().map(|_| FieldBuilder::new()).collect();
        let mut ingest_time = FieldBuilder::uncounted();
        let mut et = Reservoir::default();
        for r in input.rows {
            let e = r.event;
            et.add(e.event_time as f64);
            for (b, v) in tops.iter_mut().zip([
                e.service,
                e.severity_text,
                e.trace_id,
                e.span_id,
                e.event_id,
            ]) {
                if let Some(s) = v {
                    b.add_str(s);
                }
            }
            ingest_time.add_ts(e.ingest_time);
        }
        let mut fields = BTreeMap::new();
        for (f, b) in top.into_iter().zip(tops) {
            if b.values > 0 {
                fields.insert(f, b.finish());
            }
        }
        if ingest_time.values > 0 {
            fields.insert(StatField::IngestTime, ingest_time.finish());
        }
        for (f, vals) in input.frequent_keys(MAX_SKETCH_KEYS) {
            let mut b = FieldBuilder::new();
            for v in vals {
                b.add(v);
            }
            fields.insert(f, b.finish());
        }
        DistSet {
            rows: input.rows.len() as u64,
            event_time: et.finish(HistKind::Timestamps),
            fields,
        }
    }

    pub fn get(&self, f: &StatField) -> Option<&FieldDist> {
        self.fields.get(f)
    }

    /// Approximate decoded size.
    pub fn size_bytes(&self) -> usize {
        let hist = |h: &Option<Hist>| h.as_ref().map_or(0, |h| 32 + h.bounds.len() * 8);
        64 + hist(&self.event_time)
            + self
                .fields
                .iter()
                .map(|(f, d)| {
                    let key = match f {
                        StatField::Attr(k) | StatField::Resource(k) => k.len(),
                        _ => 0,
                    };
                    96 + key + M + d.mcv.len() * 16 + hist(&d.hist)
                })
                .sum::<usize>()
    }

    pub fn to_extension(&self) -> Extension {
        let mut e = Encoder::new();
        e.put_u8(VERSION);
        e.put_uvarint(self.rows);
        e.put_u8(HLL_P as u8);
        match &self.event_time {
            Some(h) => {
                e.put_u8(1);
                h.encode(&mut e);
            }
            None => e.put_u8(0),
        }
        e.put_uvarint(self.fields.len() as u64);
        for (f, d) in &self.fields {
            put_field(&mut e, f);
            e.put_uvarint(d.values);
            e.put_uvarint(d.ndv);
            e.put_u8(u8::from(d.exact) | u8::from(d.hist.is_some()) << 1);
            d.hll.encode(&mut e);
            e.put_uvarint(d.mcv.len() as u64);
            for &(h, c) in &d.mcv {
                e.put_u64(h);
                e.put_uvarint(c);
            }
            if let Some(h) = &d.hist {
                h.encode(&mut e);
            }
        }
        Extension {
            tag: EXT_SKETCH,
            required: false,
            data: e.into_inner(),
        }
    }

    /// Decode and validate. Errors mean the extension is unusable (queries
    /// then estimate without it); they never affect reading rows.
    pub fn decode(data: &[u8]) -> Result<Self> {
        let bad = |what: &str| Error::corruption("column distributions extension", what.to_owned());
        let mut d = Decoder::new(data, "column distributions extension");
        if d.get_u8()? != VERSION {
            return Err(Error::unsupported("unknown column distributions version"));
        }
        let rows = d.get_uvarint()?;
        if u32::from(d.get_u8()?) != HLL_P {
            return Err(Error::unsupported("unknown HyperLogLog precision"));
        }
        let event_time = match d.get_u8()? {
            0 => None,
            1 => Some(Hist::decode(&mut d)?),
            _ => return Err(bad("invalid event time flag")),
        };
        let n = d.get_len(6 + 2 * MAX_SKETCH_KEYS, 5)?;
        let mut fields = BTreeMap::new();
        for _ in 0..n {
            let f = get_field(&mut d)?;
            let values = d.get_uvarint()?;
            let ndv = d.get_uvarint()?;
            let flags = d.get_u8()?;
            if flags & !0b11 != 0 {
                return Err(bad("unknown flags"));
            }
            if values > rows || ndv > values {
                return Err(bad("counts exceed the rows"));
            }
            let hll = Hll::decode(&mut d)?;
            let nm = d.get_len(MAX_MCV, 9)?;
            let mut mcv = Vec::with_capacity(nm);
            let mut total = 0u64;
            for _ in 0..nm {
                let (h, c) = (d.get_u64()?, d.get_uvarint()?);
                if c < 2 {
                    return Err(bad("common value with a count below two"));
                }
                if let Some(&(ph, pc)) = mcv.last() {
                    if (pc, std::cmp::Reverse(ph)) <= (c, std::cmp::Reverse(h)) {
                        return Err(bad("common values out of order"));
                    }
                }
                total = total.saturating_add(c);
                mcv.push((h, c));
            }
            if total > values {
                return Err(bad("common value counts exceed the values"));
            }
            let hist = if flags & 2 != 0 {
                let h = Hist::decode(&mut d)?;
                if h.count > values {
                    return Err(bad("histogram count exceeds the values"));
                }
                Some(h)
            } else {
                None
            };
            let fd = FieldDist {
                values,
                ndv,
                exact: flags & 1 != 0,
                hll,
                mcv,
                hist,
            };
            if fields.insert(f, fd).is_some() {
                return Err(bad("duplicate field"));
            }
        }
        d.expect_end()?;
        Ok(DistSet {
            rows,
            event_time,
            fields,
        })
    }
}

fn put_field(e: &mut Encoder, f: &StatField) {
    match f {
        StatField::Service => e.put_u8(1),
        StatField::SeverityText => e.put_u8(2),
        StatField::TraceId => e.put_u8(3),
        StatField::SpanId => e.put_u8(4),
        StatField::EventId => e.put_u8(5),
        StatField::Body => e.put_u8(6),
        StatField::IngestTime => e.put_u8(7),
        StatField::Attr(k) => {
            e.put_u8(8);
            e.put_bytes(k.as_bytes());
        }
        StatField::Resource(k) => {
            e.put_u8(9);
            e.put_bytes(k.as_bytes());
        }
    }
}

fn get_field(d: &mut Decoder<'_>) -> Result<StatField> {
    Ok(match d.get_u8()? {
        1 => StatField::Service,
        2 => StatField::SeverityText,
        3 => StatField::TraceId,
        4 => StatField::SpanId,
        5 => StatField::EventId,
        6 => StatField::Body,
        7 => StatField::IngestTime,
        8 => StatField::Attr(d.get_string(1024)?),
        9 => StatField::Resource(d.get_string(1024)?),
        _ => {
            return Err(Error::corruption(
                "column distributions extension",
                "unknown field kind".to_owned(),
            ))
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

    use super::*;
    use proptest::prelude::*;
    use stratadb_common::TenantId;
    use stratadb_schema::Event;

    fn hll_of(n: u64, salt: u64) -> Hll {
        let mut h = Hll::default();
        for i in 0..n {
            h.add_hash(value_hash(&Value::Int((i ^ salt << 40) as i64)).unwrap());
        }
        h
    }

    #[test]
    fn hll_is_accurate_across_the_range() {
        // Relative standard error 1.04 / sqrt(1024) ≈ 3.3%; allow 4 sigma.
        for n in [0u64, 1, 2, 10, 100, 1000, 5000, 20_000, 200_000] {
            let e = hll_of(n, 7).estimate();
            let tol = (n as f64 * 0.13).max(1.0);
            assert!((e - n as f64).abs() <= tol, "n={n} estimate={e}");
        }
    }

    #[test]
    fn hll_merge_is_the_union() {
        let (a, b) = (hll_of(30_000, 1), hll_of(30_000, 1));
        let mut m = a.clone();
        m.merge(&b);
        assert_eq!(m, a, "merging equal sets changes nothing");
        let mut u = hll_of(20_000, 1);
        u.merge(&hll_of(20_000, 2));
        let e = u.estimate();
        assert!((e - 40_000.0).abs() < 40_000.0 * 0.13, "union estimate {e}");
    }

    #[test]
    fn numbers_hash_by_their_f64_value() {
        let h = |v: Value| value_hash(&v);
        assert_eq!(h(Value::Int(5)), h(Value::Float(5.0)));
        assert_eq!(h(Value::UInt(5)), h(Value::Int(5)));
        assert_eq!(h(Value::Float(0.0)), h(Value::Float(-0.0)));
        assert_ne!(h(Value::Int(5)), h(Value::String("5".into())));
        assert_ne!(h(Value::Timestamp(5)), h(Value::Int(5)));
        assert_eq!(h(Value::Float(f64::NAN)), None);
        assert_eq!(h(Value::Null), None);
        assert_eq!(h(Value::String("ab".into())), Some(str_hash("ab")));
        // Length is part of the hash: zero padding does not collide.
        assert_ne!(str_hash("a"), str_hash("a\0"));
    }

    fn events(vals: &[Value]) -> Vec<Event> {
        let t = TenantId::new("t").unwrap();
        vals.iter()
            .enumerate()
            .map(|(i, v)| {
                let mut e = Event::new(t.clone(), i as i64 * 10, 1);
                e.attributes.insert("k".into(), v.clone());
                e
            })
            .collect()
    }

    fn build(evs: &[Event]) -> DistSet {
        let rows: Vec<RowRef<'_>> = evs
            .iter()
            .enumerate()
            .map(|(i, e)| RowRef {
                seq: 1,
                idx: i as u32,
                event: e.into(),
            })
            .collect();
        DistSet::build(&rows)
    }

    fn key() -> StatField {
        StatField::Attr("k".into())
    }

    #[test]
    fn low_cardinality_fields_are_exact() {
        // 70% "a", 20% "b", 10% distinct singletons.
        let mut vals = Vec::new();
        for i in 0..1000 {
            vals.push(Value::from(match i % 10 {
                0..=6 => "a".to_owned(),
                7 | 8 => "b".to_owned(),
                _ => format!("u{i}"),
            }));
        }
        let d = build(&events(&vals));
        let f = d.get(&key()).unwrap();
        assert!(f.exact);
        assert_eq!((f.values, f.ndv), (1000, 102));
        assert_eq!(f.mcv.len(), 2, "singletons are not common values");
        assert_eq!(f.eq_rows(str_hash("a")), 700.0);
        assert_eq!(f.eq_rows(str_hash("b")), 200.0);
        assert_eq!(f.eq_rows(str_hash("u9")), 1.0);
        assert_eq!(f.ne_rows(str_hash("a")), 300.0);
    }

    #[test]
    fn high_cardinality_fields_keep_heavy_hitters() {
        // 5000 distinct values plus a heavy one at 20%.
        let mut vals: Vec<Value> = (0..5000).map(|i| Value::from(format!("v{i}"))).collect();
        for i in 0..1250 {
            vals.insert(i * 4, Value::from("heavy"));
        }
        let d = build(&events(&vals));
        let f = d.get(&key()).unwrap();
        assert!(!f.exact);
        assert!(
            (f.ndv as f64 - 5001.0).abs() < 5001.0 * 0.13,
            "ndv {}",
            f.ndv
        );
        // Misra–Gries: the count is a lower bound within N/(k+1).
        let heavy = f.eq_rows(str_hash("heavy"));
        let n = vals.len() as f64;
        assert!(
            heavy <= 1250.0 && heavy >= 1250.0 - n / (MG_K as f64 + 1.0),
            "{heavy}"
        );
        let rare = f.eq_rows(str_hash("v17"));
        assert!((0.5..=3.0).contains(&rare), "{rare}");
    }

    #[test]
    fn late_heavy_hitters_are_found() {
        // 3000 distinct values fill the summary first; the heavy value
        // arrives only in the last quarter.
        let mut vals: Vec<Value> = (0..3000).map(|i| Value::from(format!("v{i}"))).collect();
        vals.extend((0..1000).map(|_| Value::from("late")));
        let d = build(&events(&vals));
        let f = d.get(&key()).unwrap();
        assert!(!f.exact);
        let late = f.eq_rows(str_hash("late"));
        let bound = 1000.0 - vals.len() as f64 / (MG_K as f64 + 1.0);
        assert!(late >= bound && late <= 1000.0, "{late}");
        assert_eq!(f.mcv.first().map(|x| x.0), Some(str_hash("late")));
    }

    #[test]
    fn histograms_estimate_ranges() {
        let vals: Vec<Value> = (0..10_000).map(|i| Value::Int(i % 1000)).collect();
        let d = build(&events(&vals));
        let h = d.get(&key()).unwrap().hist.clone().unwrap();
        assert_eq!(h.kind, HistKind::Numbers);
        assert_eq!((h.bounds[0], *h.bounds.last().unwrap()), (0.0, 999.0));
        for (x, want) in [(0.0, 0.0), (250.0, 0.25), (500.0, 0.5), (900.0, 0.9)] {
            let got = h.fraction_below(x, false);
            assert!((got - want).abs() < 0.03, "x={x} got={got}");
        }
        assert_eq!(h.fraction_below(-1.0, true), 0.0);
        assert_eq!(h.fraction_below(999.0, true), 1.0);
        assert_eq!(h.fraction_below(5000.0, false), 1.0);
        let mid = h.fraction_between(Some(100.0), Some(199.0));
        assert!((mid - 0.1).abs() < 0.03, "{mid}");
        // event_time 0..99_990 step 10.
        let et = d.event_time.unwrap();
        assert!((et.fraction_below(50_000.0, false) - 0.5).abs() < 0.03);
    }

    #[test]
    fn a_single_heavy_value_histogram() {
        let vals: Vec<Value> = (0..100).map(|_| Value::Int(7)).collect();
        let d = build(&events(&vals));
        let h = d.get(&key()).unwrap().hist.clone().unwrap();
        assert_eq!(h.fraction_below(7.0, true), 1.0);
        assert_eq!(h.fraction_below(7.0, false), 0.0);
    }

    #[test]
    fn build_is_deterministic_and_round_trips() {
        let vals: Vec<Value> = (0..3000)
            .map(|i| match i % 5 {
                0 => Value::Int(i),
                1 => Value::from(format!("s{}", i % 40)),
                2 => Value::Timestamp(i * 1000),
                3 => Value::Null,
                _ => Value::Float(i as f64 / 3.0),
            })
            .collect();
        let evs = events(&vals);
        let a = build(&evs).to_extension();
        let b = build(&evs).to_extension();
        assert_eq!(a.data, b.data);
        assert_eq!(a.tag, EXT_SKETCH);
        assert!(!a.required);
        let d = DistSet::decode(&a.data).unwrap();
        assert_eq!(d, build(&evs));
    }

    #[test]
    fn dense_and_sparse_registers_round_trip() {
        for n in [0u64, 3, 300, 100_000] {
            let h = hll_of(n, 3);
            let mut e = Encoder::new();
            h.encode(&mut e);
            let bytes = e.into_inner();
            let mut d = Decoder::new(&bytes, "t");
            assert_eq!(Hll::decode(&mut d).unwrap(), h, "n={n}");
            d.expect_end().unwrap();
        }
    }

    #[test]
    fn key_limit_keeps_the_most_frequent() {
        let t = TenantId::new("t").unwrap();
        let evs: Vec<Event> = (0..200)
            .map(|i| {
                let mut e = Event::new(t.clone(), i, 1);
                for k in 0..=(i % 100) {
                    e.attributes.insert(format!("k{k:03}"), Value::Int(1));
                }
                e
            })
            .collect();
        let d = build(&evs);
        let keys: Vec<&StatField> = d.fields.keys().collect();
        assert_eq!(keys.len(), MAX_SKETCH_KEYS + 1, "64 keys plus ingest_time");
        assert!(d.get(&StatField::Attr("k000".into())).is_some());
        assert!(d.get(&StatField::Attr("k099".into())).is_none());
    }

    #[test]
    fn corrupt_extensions_are_rejected() {
        // 100 rows: the row count is one varint byte, so byte 2 is the
        // precision.
        let vals: Vec<Value> = (0..100).map(|i| Value::Int(i % 7)).collect();
        let good = build(&events(&vals)).to_extension().data;
        assert!(DistSet::decode(&good).is_ok());
        for i in 0..good.len() {
            let _ = DistSet::decode(&good[..i]); // truncation: never panics
            assert!(DistSet::decode(&good[..i]).is_err(), "prefix {i} decoded");
        }
        let mut v = good.clone();
        v[0] = 9;
        assert!(DistSet::decode(&v).is_err());
        let mut p = good.clone();
        p[2] = 12; // precision
        assert!(DistSet::decode(&p).is_err());
        let mut t = good;
        t.push(0);
        assert!(DistSet::decode(&t).is_err());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn decode_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = DistSet::decode(&bytes);
        }

        /// Misra–Gries guarantee: every value occurring more than
        /// N/(k+1) times is kept, and no count is over-reported.
        #[test]
        fn heavy_hitters_are_kept(
            seed in any::<u64>(),
            distinct in 1usize..4000,
            heavy in 0usize..400,
        ) {
            let mut vals = Vec::new();
            let mut r = seed;
            for _ in 0..3000 {
                r = splitmix64(r);
                vals.push(Value::Int((r % distinct as u64) as i64));
            }
            for i in 0..heavy {
                vals.insert((i * 7) % (vals.len() + 1), Value::Int(-1));
            }
            let mut truth: std::collections::HashMap<u64, u64> = Default::default();
            for v in &vals {
                *truth.entry(value_hash(v).unwrap()).or_default() += 1;
            }
            let d = build(&events(&vals));
            let f = d.get(&key()).unwrap();
            let n = vals.len() as f64;
            for &(h, c) in &f.mcv {
                prop_assert!(c <= truth[&h], "over-reported");
                if f.exact {
                    prop_assert_eq!(c, truth[&h]);
                }
            }
            if f.mcv.len() < MAX_MCV {
                for (&h, &c) in &truth {
                    if c as f64 > n / (MG_K as f64 + 1.0) && c >= 2 {
                        prop_assert!(f.mcv.iter().any(|x| x.0 == h), "lost a heavy hitter");
                    }
                }
            }
            prop_assert_eq!(f.exact, truth.len() <= EXACT_LIMIT);
            if f.exact {
                prop_assert_eq!(f.ndv, truth.len() as u64);
            }
        }

        /// Histogram fractions are monotone in x and within [0, 1].
        #[test]
        fn histogram_fractions_are_monotone(
            xs in proptest::collection::vec(-1e6f64..1e6, 1..600),
            probes in proptest::collection::vec(-2e6f64..2e6, 1..20),
        ) {
            let vals: Vec<Value> = xs.iter().map(|&x| Value::Float(x)).collect();
            let d = build(&events(&vals));
            let h = d.get(&key()).unwrap().hist.clone().unwrap();
            let mut ps = probes;
            ps.sort_by(f64::total_cmp);
            let (mut last_lt, mut last_le) = (0.0, 0.0);
            for p in ps {
                let lt = h.fraction_below(p, false);
                let le = h.fraction_below(p, true);
                prop_assert!((0.0..=1.0).contains(&lt) && (0.0..=1.0).contains(&le));
                prop_assert!(lt <= le + 1e-12);
                prop_assert!(lt + 1e-12 >= last_lt && le + 1e-12 >= last_le);
                (last_lt, last_le) = (lt, le);
            }
        }
    }
}

/// The builders this module had before it read an [`IndexInput`] and counted
/// in its own table, compared with the current ones.
#[cfg(test)]
mod reference {
    use std::collections::HashMap;
    use std::hash::{BuildHasherDefault, Hasher};

    use super::{Counts as NewCounts, FieldBuilder as NewFieldBuilder, *};
    use crate::index_input::testgen;
    use proptest::prelude::*;

    fn reference_bytes_hash(tag: u64, b: &[u8]) -> u64 {
        let mut h = splitmix64(tag ^ (b.len() as u64).rotate_left(8));
        let mut words = b.chunks_exact(8);
        for w in &mut words {
            let mut a = [0u8; 8];
            a.copy_from_slice(w);
            h = splitmix64(h ^ u64::from_le_bytes(a));
        }
        let rest = words.remainder();
        if !rest.is_empty() {
            let mut a = [0u8; 8];
            a[..rest.len()].copy_from_slice(rest);
            h = splitmix64(h ^ u64::from_le_bytes(a));
        }
        h
    }

    fn reference_hash(v: &Value) -> Option<u64> {
        match v {
            Value::String(s) => Some(reference_bytes_hash(TAG_STR, s.as_bytes())),
            Value::Bytes(b) => Some(reference_bytes_hash(TAG_BYTES, b)),
            v => value_hash(v),
        }
    }

    /// Keys are already uniform hashes: hash them by identity.
    #[derive(Default)]
    struct IdHasher(u64);

    impl Hasher for IdHasher {
        fn finish(&self) -> u64 {
            self.0
        }
        fn write(&mut self, bytes: &[u8]) {
            for &b in bytes {
                self.0 = (self.0 << 8) | u64::from(b);
            }
        }
        fn write_u64(&mut self, v: u64) {
            self.0 = v;
        }
    }

    type Counts = HashMap<u64, u64, BuildHasherDefault<IdHasher>>;

    #[derive(Default)]
    struct FieldBuilder {
        values: u64,
        hll: Hll,
        counts: Counts,
        exact: bool,
        count: bool,
        nums: Reservoir,
        ts: Reservoir,
    }

    impl FieldBuilder {
        fn new() -> Self {
            FieldBuilder {
                exact: true,
                count: true,
                ..Default::default()
            }
        }

        fn uncounted() -> Self {
            FieldBuilder {
                exact: false,
                count: false,
                ..Default::default()
            }
        }

        fn add(&mut self, v: &Value) {
            match v {
                Value::Int(x) => self.nums.add(*x as f64),
                Value::UInt(x) => self.nums.add(*x as f64),
                Value::Float(x) if !x.is_nan() => self.nums.add(*x),
                Value::Timestamp(t) => self.ts.add(*t as f64),
                _ => {}
            }
            if let Some(h) = reference_hash(v) {
                self.add_hash(h);
            }
        }

        fn add_str(&mut self, s: &str) {
            self.add_hash(reference_bytes_hash(TAG_STR, s.as_bytes()));
        }

        fn add_hash(&mut self, h: u64) {
            self.values += 1;
            self.hll.add_hash(h);
            if !self.count {
                return;
            }
            if let Some(c) = self.counts.get_mut(&h) {
                *c += 1;
                return;
            }
            let cap = if self.exact { EXACT_LIMIT } else { MG_K };
            if self.counts.len() < cap {
                self.counts.insert(h, 1);
            } else if self.exact {
                // Too many distinct values to count exactly: continue as a
                // Misra–Gries summary of the counts so far, plus this value.
                self.exact = false;
                self.counts.insert(h, 1);
                reduce(&mut self.counts, MG_K);
                // Its steps scan every bucket: size it for MG_K counters.
                self.counts.shrink_to(2 * MG_K);
            } else {
                // Misra–Gries step: the new value and one occurrence of every
                // counted value cancel out.
                self.counts.retain(|_, c| {
                    *c -= 1;
                    *c > 0
                });
            }
        }

        fn finish(self) -> FieldDist {
            let ndv = if self.exact {
                self.counts.len() as u64
            } else {
                (self.hll.estimate().round() as u64).clamp(1, self.values)
            };
            let mut mcv: Vec<(u64, u64)> =
                self.counts.into_iter().filter(|&(_, c)| c >= 2).collect();
            mcv.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            mcv.truncate(MAX_MCV);
            let hist = if self.nums.seen >= self.ts.seen {
                self.nums.finish(HistKind::Numbers)
            } else {
                self.ts.finish(HistKind::Timestamps)
            };
            FieldDist {
                values: self.values,
                ndv,
                exact: self.exact,
                hll: self.hll,
                mcv,
                hist,
            }
        }
    }

    /// Shrink a counter summary to `k` counters by subtracting the `(k+1)`-th
    /// largest count from all (the Misra–Gries merge reduction; keeps the
    /// error bound).
    fn reduce(counts: &mut Counts, k: usize) {
        if counts.len() <= k {
            return;
        }
        let mut cs: Vec<u64> = counts.values().copied().collect();
        cs.sort_unstable_by(|a, b| b.cmp(a));
        let cut = cs[k];
        counts.retain(|_, c| {
            *c = c.saturating_sub(cut);
            *c > 0
        });
    }

    /// The builder this module had before it read an [`IndexInput`].
    fn reference(rows: &[RowRef<'_>]) -> DistSet {
        let top = [
            StatField::Service,
            StatField::SeverityText,
            StatField::TraceId,
            StatField::SpanId,
            StatField::EventId,
            StatField::IngestTime,
        ];
        let mut tops: Vec<FieldBuilder> = top
            .iter()
            .map(|f| match f {
                StatField::IngestTime => FieldBuilder::uncounted(),
                _ => FieldBuilder::new(),
            })
            .collect();
        // Only the most frequent keys are kept; count key frequencies first
        // so builders exist only for them. Keys sorted, builders alongside.
        let (mut attr_keys, mut res_keys) = frequent_keys(rows);
        attr_keys.sort_unstable();
        res_keys.sort_unstable();
        let mut attrs: Vec<FieldBuilder> = attr_keys.iter().map(|_| FieldBuilder::new()).collect();
        let mut res: Vec<FieldBuilder> = res_keys.iter().map(|_| FieldBuilder::new()).collect();
        let mut et = Reservoir::default();
        for r in rows {
            let e = r.event;
            et.add(e.event_time as f64);
            for (b, v) in tops.iter_mut().zip([
                e.service,
                e.severity_text,
                e.trace_id,
                e.span_id,
                e.event_id,
            ]) {
                if let Some(s) = v {
                    b.add_str(s);
                }
            }
            if let Some(b) = tops.get_mut(5) {
                b.add(&Value::Timestamp(e.ingest_time));
            }
            for (k, v) in e.attributes {
                if let Ok(i) = attr_keys.binary_search(&k.as_str()) {
                    attrs[i].add(v);
                }
            }
            for (k, v) in e.resource_attributes {
                if let Ok(i) = res_keys.binary_search(&k.as_str()) {
                    res[i].add(v);
                }
            }
        }
        let mut fields = BTreeMap::new();
        for (f, b) in top.into_iter().zip(tops) {
            if b.values > 0 {
                fields.insert(f, b.finish());
            }
        }
        for (k, b) in attr_keys.into_iter().zip(attrs) {
            fields.insert(StatField::Attr(k.to_owned()), b.finish());
        }
        for (k, b) in res_keys.into_iter().zip(res) {
            fields.insert(StatField::Resource(k.to_owned()), b.finish());
        }
        DistSet {
            rows: rows.len() as u64,
            event_time: et.finish(HistKind::Timestamps),
            fields,
        }
    }

    /// The [`MAX_SKETCH_KEYS`] most frequent attribute and resource keys (ties
    /// by name).
    fn frequent_keys<'a>(rows: &[RowRef<'a>]) -> (Vec<&'a str>, Vec<&'a str>) {
        /// Key counts, where consecutive rows with the same key set (the
        /// common case) cost one comparison per key.
        struct Runs<'a> {
            counts: BTreeMap<&'a str, u64>,
            prev: Option<&'a BTreeMap<String, Value>>,
            run: u64,
        }
        impl<'a> Runs<'a> {
            fn add(&mut self, m: &'a BTreeMap<String, Value>) {
                if let Some(p) = self.prev {
                    if p.len() == m.len() && p.keys().zip(m.keys()).all(|(x, y)| x == y) {
                        self.run += 1;
                        return;
                    }
                }
                self.flush();
                self.prev = Some(m);
                self.run = 1;
            }
            fn flush(&mut self) {
                if let Some(p) = self.prev {
                    for k in p.keys() {
                        *self.counts.entry(k.as_str()).or_default() += self.run;
                    }
                }
            }
        }
        let mut a = Runs {
            counts: BTreeMap::new(),
            prev: None,
            run: 0,
        };
        let mut r = Runs {
            counts: BTreeMap::new(),
            prev: None,
            run: 0,
        };
        for row in rows {
            a.add(row.event.attributes);
            r.add(row.event.resource_attributes);
        }
        a.flush();
        r.flush();
        let (a, r) = (a.counts, r.counts);
        let top = |m: BTreeMap<&'a str, u64>| {
            let mut v: Vec<(&'a str, u64)> = m.into_iter().collect();
            v.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(y.0)));
            v.truncate(MAX_SKETCH_KEYS);
            v.into_iter().map(|(k, _)| k).collect()
        };
        (top(a), top(r))
    }

    proptest! {
        #![proptest_config(testgen::config())]

        #[test]
        fn build_matches_the_reference(events in testgen::events()) {
            let rows = testgen::rows(&events);
            let new = DistSet::build(&rows).to_extension().data;
            prop_assert_eq!(new, reference(&rows).to_extension().data);
        }

        #[test]
        fn value_hash_v1_is_unchanged(v in testgen::value()) {
            prop_assert_eq!(value_hash(&v), reference_hash(&v));
        }

        /// Counting agrees through the exact phase, the reduction and the
        /// Misra–Gries steps, for uniform and skewed streams and for hashes
        /// that share their low or high bits.
        #[test]
        fn counting_matches_the_reference(
            seed in any::<u64>(),
            n in 0usize..12_000,
            distinct in prop_oneof![1u64..200, 1000u64..1100, 1u64..20_000],
            skew in 1i32..5,
            shape in 0u8..4,
        ) {
            let (mut new, mut old) = (NewFieldBuilder::new(), FieldBuilder::new());
            let mut r = seed;
            for _ in 0..n {
                r = splitmix64(r);
                let u = (r >> 11) as f64 / (1u64 << 53) as f64;
                let v = (distinct as f64 * u.powi(skew)) as u64;
                let h = match shape {
                    0 => splitmix64(v),
                    1 => v,
                    2 => v << 44,
                    _ => v.rotate_right(8) | 0xFF_FF00,
                };
                new.add_hash(h);
                old.add_hash(h);
            }
            prop_assert_eq!(new.values, n as u64);
            if n > 0 {
                prop_assert_eq!(new.finish(), old.finish());
            }
        }
    }

    /// The counts around the cut all differ, so a cut at another rank shows.
    #[test]
    fn reduction_cuts_at_the_same_rank() {
        let (mut new, mut old) = (NewFieldBuilder::new(), FieldBuilder::new());
        for v in 0..=EXACT_LIMIT as u64 {
            assert!(new.exact);
            let n = if v < 1024 {
                1 + v.saturating_sub(800)
            } else {
                1
            };
            for _ in 0..n {
                new.add_hash(splitmix64(v));
                old.add_hash(splitmix64(v));
            }
        }
        assert!(!new.exact);
        assert_eq!(new.counts.len, MG_K);
        let left = |h: &u64| new.counts.slots[new.counts.slot(*h)].1;
        assert!(old.counts.iter().all(|(h, &c)| left(h) == c));
        assert_eq!(new.finish(), old.finish());
    }

    #[test]
    fn counters_survive_partial_decrements() {
        // Neighbouring slots: freeing some must not hide the others.
        let mut c = NewCounts::new();
        for h in 0..32u64 {
            let i = c.slot(h);
            c.insert(i, h);
            c.slots[i].1 = 1 + h % 3;
        }
        for left in [21, 10, 0, 0] {
            c.decrement();
            assert_eq!(c.len, left);
            let taken = c.slots.iter().filter(|s| s.1 > 0).count();
            assert_eq!(taken, left);
            for &(h, n) in c.slots.iter().filter(|s| s.1 > 0) {
                assert_eq!(c.slots[c.slot(h)], (h, n));
            }
        }
    }
}

#[cfg(test)]
mod cost {
    #![allow(clippy::unwrap_used)] // measurement code

    use super::*;
    use stratadb_common::TenantId;
    use stratadb_schema::Event;

    /// Build cost per row, against the column statistics. Run with
    /// `cargo test --release -p stratadb-segment --lib sketch::cost --
    /// --ignored --nocapture`.
    #[test]
    #[ignore = "measurement, not a check"]
    fn build_cost() {
        let t = TenantId::new("t").unwrap();
        let evs: Vec<Event> = (0..20_000i64)
            .map(|n| {
                let r = splitmix64(n as u64);
                let mut e = Event::new(t.clone(), n * 1000, n);
                e.service = Some(format!("svc-{}", r % 8));
                e.trace_id = Some(format!("{r:032x}"));
                e.attributes.insert(
                    "status".into(),
                    Value::Int([200, 404, 500][(r % 3) as usize]),
                );
                e.attributes
                    .insert("latency".into(), Value::Int((r >> 16) as i64 % 10_000));
                e.attributes.insert(
                    "user".into(),
                    Value::String(format!("u{}", (r >> 24) % 15_000)),
                );
                e
            })
            .collect();
        let rows: Vec<RowRef<'_>> = evs
            .iter()
            .enumerate()
            .map(|(i, e)| RowRef {
                seq: 1,
                idx: i as u32,
                event: e.into(),
            })
            .collect();
        let min = |f: &mut dyn FnMut()| {
            (0..15)
                .map(|_| {
                    let t = std::time::Instant::now();
                    f();
                    t.elapsed().as_nanos() as f64 / 20_000.0
                })
                .fold(f64::INFINITY, f64::min)
        };
        let keys = min(&mut || {
            std::hint::black_box(IndexInput::new(&rows));
        });
        let hash = min(&mut || {
            let mut x = 0u64;
            for r in &rows {
                let e = r.event;
                x ^= str_hash(e.service.unwrap_or(""));
                x ^= str_hash(e.trace_id.unwrap_or(""));
                x ^= value_hash(&Value::Timestamp(e.ingest_time)).unwrap_or(0);
                for v in e.attributes.values() {
                    x ^= value_hash(v).unwrap_or(0);
                }
            }
            std::hint::black_box(x);
        });
        let fb = || FieldBuilder::new();
        let counting = min(&mut || {
            let mut b: Vec<FieldBuilder> = (0..6).map(|_| fb()).collect();
            for r in &rows {
                let e = r.event;
                b[0].add_hash(str_hash(e.service.unwrap_or("")));
                b[1].add_hash(str_hash(e.trace_id.unwrap_or("")));
                b[2].add(&Value::Timestamp(e.ingest_time));
                for (i, v) in e.attributes.values().enumerate() {
                    b[3 + i].add(v);
                }
            }
            std::hint::black_box(b.into_iter().map(FieldBuilder::finish).count());
        });
        let full = min(&mut || {
            std::hint::black_box(DistSet::build(&rows));
        });
        let stats = min(&mut || {
            std::hint::black_box(crate::stats::StatsSet::build(&rows));
        });
        println!(
            "ns/row, min of 15: grouping by key {keys:.0}, hashing {hash:.0}, field builders {counting:.0}, full build {full:.0}; column statistics {stats:.0}; {} B encoded",
            DistSet::build(&rows).to_extension().data.len()
        );
    }
}
