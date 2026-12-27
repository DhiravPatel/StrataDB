//! `approx_count_distinct(x)` state (spec IV.66; ADR-0050).
//!
//! - **Hashing:** values are hashed with the value hash v1 of the segment
//!   sketches (`stratadb_storage::scan::value_hash`). Numbers hash as
//!   `f64`, so `5` and `5.0` are one value, as under `=`. Null, NaN, lists
//!   and maps are not counted.
//! - **Exact phase:** up to [`EXACT_MAX`] distinct hashes are kept in a
//!   sorted list, so the count is exact (up to 64-bit hash collisions).
//! - **HyperLogLog phase:** beyond that, a HyperLogLog of precision
//!   [`PRECISION`] (4096 registers, relative standard error [`RSE`] ≈
//!   1.6%) holds them; the list is folded into it.
//! - **Determinism:** merging partial states (parallel workers, cached
//!   per-segment partials) gives the same final state in any order. The
//!   union of hash sets and register-wise maximum are both associative and
//!   commutative, and the state is HyperLogLog exactly when the union has
//!   more than `EXACT_MAX` hashes, whatever the path.
//! - **Memory:** at most `EXACT_MAX × 8` bytes (2 KiB) in the exact phase,
//!   then 4 KiB. Growth is reported to the caller for accounting.

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{hll, Error, Result};

/// HyperLogLog precision of query-time sketches.
pub const PRECISION: u32 = 12;
const REGISTERS: usize = 1 << PRECISION;
/// Distinct values counted exactly before switching to HyperLogLog.
pub const EXACT_MAX: usize = 256;
/// Relative standard error once the HyperLogLog phase is reached.
pub const RSE: f64 = 0.01625;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DistinctSketch {
    /// Sorted, unique.
    Exact(Vec<u64>),
    Hll(Box<[u8]>),
}

impl Default for DistinctSketch {
    fn default() -> Self {
        DistinctSketch::Exact(Vec::new())
    }
}

impl DistinctSketch {
    /// Heap bytes held.
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            DistinctSketch::Exact(v) => v.capacity() * 8,
            DistinctSketch::Hll(r) => r.len(),
        }
    }

    /// Add one hash; returns the heap growth in bytes.
    #[inline]
    pub(crate) fn insert(&mut self, h: u64) -> usize {
        if let DistinctSketch::Hll(regs) = self {
            hll::add(regs, PRECISION, h);
            return 0;
        }
        self.insert_exact(h)
    }

    fn insert_exact(&mut self, h: u64) -> usize {
        match self {
            DistinctSketch::Exact(v) => match v.binary_search(&h) {
                Ok(_) => 0,
                Err(at) if v.len() < EXACT_MAX => {
                    let before = v.capacity();
                    v.insert(at, h);
                    (v.capacity() - before) * 8
                }
                Err(_) => {
                    let before = v.capacity() * 8;
                    let mut regs = vec![0u8; REGISTERS].into_boxed_slice();
                    for &x in v.iter() {
                        hll::add(&mut regs, PRECISION, x);
                    }
                    hll::add(&mut regs, PRECISION, h);
                    *self = DistinctSketch::Hll(regs);
                    REGISTERS.saturating_sub(before)
                }
            },
            DistinctSketch::Hll(regs) => {
                hll::add(regs, PRECISION, h);
                0
            }
        }
    }

    /// Union with `other`.
    pub(crate) fn merge(&mut self, other: &DistinctSketch) {
        match other {
            DistinctSketch::Exact(o) => {
                if let DistinctSketch::Exact(v) = self {
                    let mut out = Vec::with_capacity(v.len() + o.len());
                    let (mut i, mut j) = (0, 0);
                    while i < v.len() || j < o.len() {
                        let next = match (v.get(i), o.get(j)) {
                            (Some(a), Some(b)) if a == b => {
                                i += 1;
                                j += 1;
                                *a
                            }
                            (Some(a), Some(b)) if a < b => {
                                i += 1;
                                *a
                            }
                            (Some(_), Some(b)) | (None, Some(b)) => {
                                j += 1;
                                *b
                            }
                            (Some(a), None) => {
                                i += 1;
                                *a
                            }
                            (None, None) => break,
                        };
                        out.push(next);
                    }
                    if out.len() <= EXACT_MAX {
                        *v = out;
                        return;
                    }
                    let mut regs = vec![0u8; REGISTERS].into_boxed_slice();
                    for x in out {
                        hll::add(&mut regs, PRECISION, x);
                    }
                    *self = DistinctSketch::Hll(regs);
                } else if let DistinctSketch::Hll(regs) = self {
                    for &x in o {
                        hll::add(regs, PRECISION, x);
                    }
                }
            }
            DistinctSketch::Hll(o) => match self {
                DistinctSketch::Hll(regs) => hll::merge(regs, o),
                DistinctSketch::Exact(v) => {
                    let mut regs = o.clone();
                    for &x in v.iter() {
                        hll::add(&mut regs, PRECISION, x);
                    }
                    *self = DistinctSketch::Hll(regs);
                }
            },
        }
    }

    /// For a temporary spill file (ADR-0066); not a storage format.
    pub(crate) fn encode(&self, e: &mut Encoder) {
        match self {
            DistinctSketch::Exact(v) => {
                e.put_uvarint(v.len() as u64);
                v.iter().for_each(|h| e.put_u64(*h));
            }
            DistinctSketch::Hll(r) => {
                e.put_uvarint(EXACT_MAX as u64 + 1);
                e.put_raw(r);
            }
        }
    }

    pub(crate) fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let n = d.get_len(EXACT_MAX + 1, 8)?;
        if n > EXACT_MAX {
            return Ok(DistinctSketch::Hll(d.get_raw(REGISTERS)?.into()));
        }
        let v = (0..n).map(|_| d.get_u64()).collect::<Result<Vec<_>>>()?;
        if v.windows(2).any(|w| w[0] >= w[1]) {
            return Err(Error::corruption("distinct sketch", "hashes out of order"));
        }
        Ok(DistinctSketch::Exact(v))
    }

    /// Past the exact phase: [`Self::count`] is an estimate.
    pub(crate) fn is_estimate(&self) -> bool {
        matches!(self, DistinctSketch::Hll(_))
    }

    /// The distinct count: exact in the first phase, else rounded.
    pub(crate) fn count(&self) -> u64 {
        match self {
            DistinctSketch::Exact(v) => v.len() as u64,
            // At least the exact phase's capacity: it was exceeded.
            DistinctSketch::Hll(r) => {
                (hll::estimate(r, PRECISION).round() as u64).max(EXACT_MAX as u64 + 1)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use super::*;
    use proptest::prelude::*;

    fn mix(mut z: u64) -> u64 {
        z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn of(n: u64, salt: u64) -> DistinctSketch {
        let mut s = DistinctSketch::default();
        for i in 0..n {
            s.insert(mix(i ^ (salt << 48)));
        }
        s
    }

    #[test]
    fn a_spilled_sketch_is_the_same_sketch() {
        for n in [0u64, 1, 255, 256, 257, 10_000] {
            let s = of(n, 7);
            let mut e = Encoder::new();
            s.encode(&mut e);
            let b = e.into_inner();
            let mut d = Decoder::new(&b, "sketch");
            assert_eq!(DistinctSketch::decode(&mut d).unwrap(), s);
            assert!(d.is_empty());
            for cut in [0, b.len() / 2, b.len() - 1] {
                let mut d = Decoder::new(&b[..cut], "sketch");
                assert!(DistinctSketch::decode(&mut d).is_err(), "{n} cut at {cut}");
            }
        }
    }

    #[test]
    fn exact_then_approximate() {
        for n in [0u64, 1, 2, 255, 256] {
            let s = of(n, 1);
            assert!(matches!(s, DistinctSketch::Exact(_)));
            assert_eq!(s.count(), n);
        }
        // Repeats do not count.
        let mut s = of(100, 1);
        for i in 0..100 {
            s.insert(mix(i ^ (1 << 48)));
        }
        assert_eq!(s.count(), 100);
        for n in [257u64, 1000, 50_000, 1_000_000] {
            let s = of(n, 2);
            assert!(matches!(s, DistinctSketch::Hll(_)));
            let e = s.count() as f64;
            assert!((e - n as f64).abs() <= n as f64 * 5.0 * RSE, "n={n} e={e}");
        }
    }

    #[test]
    fn growth_is_reported() {
        let mut s = DistinctSketch::default();
        let mut total = 0;
        for i in 0..1000 {
            total += s.insert(mix(i));
        }
        assert_eq!(total, s.heap_bytes(), "every byte of growth reported");
        assert_eq!(s.heap_bytes(), REGISTERS);
    }

    /// Multi-seed accuracy against the exact count (spec IV.66 §11): the
    /// observed relative error matches the stated standard error, with no
    /// material bias, at several cardinalities.
    #[test]
    fn error_matches_the_stated_standard_error() {
        for n in [300u64, 2_000, 20_000, 200_000] {
            let seeds = 24u64;
            let (mut sq, mut sum, mut worst) = (0.0f64, 0.0f64, 0.0f64);
            for seed in 0..seeds {
                let e = (of(n, seed + 10).count() as f64 - n as f64) / n as f64;
                sq += e * e;
                sum += e;
                worst = worst.max(e.abs());
            }
            let rms = (sq / seeds as f64).sqrt();
            let bias = sum / seeds as f64;
            println!("n={n}: rms {rms:.5} bias {bias:+.5} worst {worst:.5} (RSE {RSE})");
            assert!(rms <= 1.5 * RSE, "n={n}: rms {rms}");
            assert!(bias.abs() <= RSE, "n={n}: bias {bias}");
            assert!(worst <= 4.0 * RSE, "n={n}: worst {worst}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        /// Any split into parts and any merge order gives the state a
        /// single sketch of all values has.
        #[test]
        fn merging_is_order_independent(
            vals in proptest::collection::vec(0u64..600, 0..900),
            cuts in proptest::collection::vec(0usize..900, 0..6),
            rev in any::<bool>(),
        ) {
            let mut whole = DistinctSketch::default();
            for &v in &vals {
                whole.insert(mix(v));
            }
            let mut bounds: Vec<usize> = cuts.into_iter().map(|c| c.min(vals.len())).collect();
            bounds.push(0);
            bounds.push(vals.len());
            bounds.sort_unstable();
            let mut parts: Vec<DistinctSketch> = bounds
                .windows(2)
                .map(|w| {
                    let mut s = DistinctSketch::default();
                    for &v in &vals[w[0]..w[1]] {
                        s.insert(mix(v));
                    }
                    s
                })
                .collect();
            if rev {
                parts.reverse();
            }
            let mut acc = DistinctSketch::default();
            for p in &parts {
                acc.merge(p);
            }
            prop_assert_eq!(&acc, &whole);
            let distinct = vals.iter().collect::<std::collections::BTreeSet<_>>().len();
            if distinct <= EXACT_MAX {
                prop_assert_eq!(acc.count(), distinct as u64);
            }
        }
    }
}
