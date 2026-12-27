//! `approx_quantile(x, q)` state (spec IV.66, ARCH-06-012; ADR-0056).
//!
//! - **Definition:** the exact answer is the value at 0-based position
//!   [`rank`]`(q, n)` = ⌊q·(n − 1)⌋ of the `n` numeric values in ascending
//!   order. Null, missing and NaN are skipped; ±∞ are values, at the ends.
//! - **Exact phase:** up to [`EXACT_MAX`] values are kept as they are, so
//!   the result is that exact value.
//! - **Sketch phase:** beyond that, a DDSketch with relative accuracy
//!   [`ALPHA`]: a positive value `x` counts in bin `⌈log_γ x⌉`, with
//!   γ = (1 + α)/(1 − α), negatives likewise by magnitude, zeros and
//!   infinities in their own counters. A bin answers with
//!   `2γ^i / (γ + 1)`, which lies within relative error α of every value
//!   in the bin. So the result is within α of the exact answer (for normal,
//!   non-zero values: zeros and infinities are exact).
//! - **Bounded size:** each sign keeps at most [`MAX_BINS`] bins. Values
//!   spanning more than γ^MAX_BINS ≈ 5.6·10¹⁷ in one sign fold the
//!   smallest magnitudes into the lowest kept bin ("collapsing lowest");
//!   only quantiles that fall in folded bins lose the guarantee.
//!   [`QuantileSketch::collapsed`] reports it.
//! - **Determinism:** the sketch is a function of the multiset of inputs,
//!   whatever the order and however partials are split and merged: bins
//!   are counts, a fold maps bin `i` to `max(i, hi − MAX_BINS + 1)` for
//!   the largest bin `hi` seen (folding twice equals folding once to the
//!   larger `hi`), and the state switches to bins exactly when more than
//!   `EXACT_MAX` values were seen. Parallel and cached results equal the
//!   sequential ones bit for bit.
//! - **Memory:** at most `EXACT_MAX × 8` bytes (2 KiB) in the exact phase,
//!   then at most `2 × MAX_BINS × 8` bytes (32 KiB) of bins plus a fixed
//!   header. Growth is reported to the caller for accounting.

use std::collections::VecDeque;

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::Result;

/// Relative accuracy of the sketch phase (1%).
pub const ALPHA: f64 = 0.01;
/// Values kept exactly before switching to the sketch.
pub const EXACT_MAX: usize = 256;
/// Bins per sign, at most.
pub const MAX_BINS: usize = 2048;

/// γ = (1 + α)/(1 − α).
fn gamma() -> f64 {
    (1.0 + ALPHA) / (1.0 - ALPHA)
}

/// The 0-based position of quantile `q` among `n ≥ 1` sorted values:
/// ⌊q·(n − 1)⌋, computed in `f64` and clamped to the last position.
pub fn rank(q: f64, n: u64) -> u64 {
    let r = (q * n.saturating_sub(1) as f64).floor();
    (r.max(0.0) as u64).min(n.saturating_sub(1))
}

/// Bin of a positive, finite magnitude.
fn index(x: f64) -> i32 {
    // |ln x| ≤ 745 and ln γ ≈ 0.02: within ±37,300.
    (x.ln() / gamma().ln()).ceil() as i32
}

/// The value bin `i` answers with: within relative error α of every
/// magnitude in `(γ^(i−1), γ^i]`.
fn value_of(i: i32) -> f64 {
    let g = gamma();
    (f64::from(i) * g.ln() + (2.0 / (g + 1.0)).ln())
        .exp()
        .min(f64::MAX)
}

/// Counts per bin of one sign, at most [`MAX_BINS`] contiguous bins from
/// `lo`; lower bins are folded into `lo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Store {
    lo: i32,
    counts: VecDeque<u64>,
}

impl Store {
    fn hi(&self) -> i32 {
        self.lo + self.counts.len() as i32 - 1
    }

    fn total(&self) -> u64 {
        self.counts.iter().sum()
    }

    /// Add `n` at bin `i`; true when bins were folded.
    fn add(&mut self, i: i32, n: u64) -> bool {
        const SPAN: i32 = MAX_BINS as i32 - 1;
        if self.counts.is_empty() {
            self.lo = i;
            self.counts.push_back(n);
            return false;
        }
        let mut folded = false;
        if i > self.hi() {
            // Bins below `i - SPAN` fold into it.
            let floor = i - SPAN;
            if self.lo < floor {
                folded = true;
                let k = ((floor - self.lo) as usize).min(self.counts.len());
                let sum: u64 = self.counts.drain(..k).sum();
                self.lo = floor;
                if self.counts.is_empty() {
                    self.counts.push_back(sum);
                } else {
                    // The remaining bins start at `lo + k`, which is
                    // `floor` when they exist.
                    self.counts[0] += sum;
                }
            }
            let len = (i - self.lo + 1) as usize;
            self.counts.resize(len, 0);
            if let Some(last) = self.counts.back_mut() {
                *last += n;
            }
        } else if i < self.lo {
            let target = i.max(self.hi() - SPAN);
            folded = target > i;
            for _ in target..self.lo {
                self.counts.push_front(0);
            }
            self.lo = target;
            self.counts[0] += n;
        } else {
            let at = (i - self.lo) as usize;
            self.counts[at] += n;
        }
        folded
    }

    fn heap_bytes(&self) -> usize {
        self.counts.capacity() * 8
    }

    fn encode(&self, e: &mut Encoder) {
        e.put_uvarint(self.counts.len() as u64);
        e.put_ivarint(i64::from(self.lo));
        self.counts.iter().for_each(|c| e.put_uvarint(*c));
    }

    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let n = d.get_len(MAX_BINS, 1)?;
        let lo = i32::try_from(d.get_ivarint()?).unwrap_or_default();
        let counts = (0..n).map(|_| d.get_uvarint()).collect::<Result<_>>()?;
        Ok(Self { lo, counts })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Bins {
    /// Negative values, by magnitude.
    neg: Store,
    pos: Store,
    zero: u64,
    neg_inf: u64,
    pos_inf: u64,
    collapsed: bool,
}

impl Bins {
    /// Count `x` in its bin if that is held already: nothing grows or
    /// folds. False, with nothing changed, for any other value.
    #[inline]
    fn count_held(&mut self, x: f64) -> bool {
        let (store, magnitude) = if x > 0.0 {
            (&mut self.pos, x)
        } else {
            (&mut self.neg, -x)
        };
        // Not zeros, infinities or NaN.
        if !(magnitude > 0.0 && magnitude < f64::INFINITY) {
            return false;
        }
        let at = usize::try_from(index(magnitude) - store.lo).ok();
        match at.and_then(|at| store.counts.get_mut(at)) {
            Some(n) => {
                *n += 1;
                true
            }
            None => false,
        }
    }

    fn add(&mut self, x: f64, n: u64) {
        if x == f64::INFINITY {
            self.pos_inf += n;
        } else if x == f64::NEG_INFINITY {
            self.neg_inf += n;
        } else if x == 0.0 {
            self.zero += n;
        } else if x > 0.0 {
            self.collapsed |= self.pos.add(index(x), n);
        } else {
            self.collapsed |= self.neg.add(index(-x), n);
        }
    }

    fn merge(&mut self, o: &Bins) {
        self.zero += o.zero;
        self.neg_inf += o.neg_inf;
        self.pos_inf += o.pos_inf;
        self.collapsed |= o.collapsed;
        for (k, &c) in o.pos.counts.iter().enumerate() {
            if c > 0 {
                self.collapsed |= self.pos.add(o.pos.lo + k as i32, c);
            }
        }
        for (k, &c) in o.neg.counts.iter().enumerate() {
            if c > 0 {
                self.collapsed |= self.neg.add(o.neg.lo + k as i32, c);
            }
        }
    }

    fn count(&self) -> u64 {
        self.neg_inf + self.neg.total() + self.zero + self.pos.total() + self.pos_inf
    }

    /// The value at position `r` in ascending order.
    fn at(&self, r: u64) -> f64 {
        let mut seen = self.neg_inf;
        if r < seen {
            return f64::NEG_INFINITY;
        }
        // Most negative first: largest magnitude bin first.
        for (k, &c) in self.neg.counts.iter().enumerate().rev() {
            seen += c;
            if r < seen {
                return -value_of(self.neg.lo + k as i32);
            }
        }
        seen += self.zero;
        if r < seen {
            return 0.0;
        }
        for (k, &c) in self.pos.counts.iter().enumerate() {
            seen += c;
            if r < seen {
                return value_of(self.pos.lo + k as i32);
            }
        }
        f64::INFINITY
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum QuantileSketch {
    /// Every value seen (no NaN), in arrival order.
    Exact(Vec<f64>),
    Bins(Box<Bins>),
}

impl Default for QuantileSketch {
    fn default() -> Self {
        QuantileSketch::Exact(Vec::new())
    }
}

impl QuantileSketch {
    /// Heap bytes held.
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            QuantileSketch::Exact(v) => v.capacity() * 8,
            QuantileSketch::Bins(b) => {
                std::mem::size_of::<Bins>() + b.neg.heap_bytes() + b.pos.heap_bytes()
            }
        }
    }

    /// Add one value (NaN is skipped); returns the heap growth in bytes.
    #[inline]
    pub(crate) fn insert(&mut self, x: f64) -> usize {
        if let QuantileSketch::Bins(b) = self {
            if b.count_held(x) {
                return 0;
            }
        }
        self.insert_new(x)
    }

    fn insert_new(&mut self, x: f64) -> usize {
        if x.is_nan() {
            return 0;
        }
        let before = self.heap_bytes();
        match self {
            QuantileSketch::Exact(v) if v.len() < EXACT_MAX => v.push(x),
            QuantileSketch::Exact(v) => {
                let mut b = Box::<Bins>::default();
                for &y in v.iter() {
                    b.add(y, 1);
                }
                b.add(x, 1);
                *self = QuantileSketch::Bins(b);
            }
            QuantileSketch::Bins(b) => b.add(x, 1),
        }
        self.heap_bytes().saturating_sub(before)
    }

    /// Combine with `other`: the result is the sketch of both inputs.
    pub(crate) fn merge(&mut self, other: &QuantileSketch) {
        match (&mut *self, other) {
            (QuantileSketch::Exact(a), QuantileSketch::Exact(b))
                if a.len() + b.len() <= EXACT_MAX =>
            {
                a.extend_from_slice(b);
            }
            (QuantileSketch::Bins(a), QuantileSketch::Bins(b)) => a.merge(b),
            (QuantileSketch::Bins(a), QuantileSketch::Exact(b)) => {
                for &y in b {
                    a.add(y, 1);
                }
            }
            (QuantileSketch::Exact(a), _) => {
                let mut bins = Box::<Bins>::default();
                for &y in a.iter() {
                    bins.add(y, 1);
                }
                match other {
                    QuantileSketch::Exact(b) => {
                        for &y in b {
                            bins.add(y, 1);
                        }
                    }
                    QuantileSketch::Bins(b) => bins.merge(b),
                }
                *self = QuantileSketch::Bins(bins);
            }
        }
    }

    /// For a temporary spill file (ADR-0066); not a storage format.
    pub(crate) fn encode(&self, e: &mut Encoder) {
        match self {
            QuantileSketch::Exact(v) => {
                e.put_uvarint(v.len() as u64);
                v.iter().for_each(|x| e.put_f64(*x));
            }
            QuantileSketch::Bins(b) => {
                e.put_uvarint(EXACT_MAX as u64 + 1);
                for n in [b.zero, b.neg_inf, b.pos_inf, u64::from(b.collapsed)] {
                    e.put_uvarint(n);
                }
                b.neg.encode(e);
                b.pos.encode(e);
            }
        }
    }

    pub(crate) fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let n = d.get_len(EXACT_MAX + 1, 0)?;
        if n <= EXACT_MAX {
            let v = (0..n).map(|_| d.get_f64()).collect::<Result<_>>()?;
            return Ok(QuantileSketch::Exact(v));
        }
        Ok(QuantileSketch::Bins(Box::new(Bins {
            zero: d.get_uvarint()?,
            neg_inf: d.get_uvarint()?,
            pos_inf: d.get_uvarint()?,
            collapsed: d.get_uvarint()? != 0,
            neg: Store::decode(d)?,
            pos: Store::decode(d)?,
        })))
    }

    /// The result is an estimate (more than `EXACT_MAX` values).
    pub(crate) fn is_estimate(&self) -> bool {
        matches!(self, QuantileSketch::Bins(_))
    }

    /// Bins were folded: quantiles among the smallest magnitudes of a sign
    /// may exceed the α bound.
    pub(crate) fn collapsed(&self) -> bool {
        matches!(self, QuantileSketch::Bins(b) if b.collapsed)
    }

    /// Values counted.
    pub(crate) fn count(&self) -> u64 {
        match self {
            QuantileSketch::Exact(v) => v.len() as u64,
            QuantileSketch::Bins(b) => b.count(),
        }
    }

    /// The `q` quantile; `None` without values.
    pub(crate) fn quantile(&self, q: f64) -> Option<f64> {
        let n = self.count();
        if n == 0 {
            return None;
        }
        let r = rank(q, n);
        Some(match self {
            QuantileSketch::Exact(v) => {
                let mut s = v.clone();
                s.sort_by(f64::total_cmp);
                s[r as usize]
            }
            QuantileSketch::Bins(b) => b.at(r),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use proptest::prelude::*;

    use super::*;

    fn exact(values: &[f64], q: f64) -> Option<f64> {
        let mut v: Vec<f64> = values.iter().copied().filter(|x| !x.is_nan()).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(f64::total_cmp);
        Some(v[rank(q, v.len() as u64) as usize])
    }

    fn sketch(values: &[f64]) -> QuantileSketch {
        let mut s = QuantileSketch::default();
        for &x in values {
            s.insert(x);
        }
        s
    }

    /// Within relative error α (plus float rounding at bin edges).
    fn within(got: f64, want: f64) -> bool {
        if want == 0.0 || want.is_infinite() {
            return got == want;
        }
        (got - want).abs() <= ALPHA * want.abs() * (1.0 + 1e-9)
    }

    const QS: [f64; 9] = [0.0, 0.01, 0.1, 0.25, 0.5, 0.75, 0.9, 0.99, 1.0];

    #[test]
    fn rank_is_the_lower_position() {
        assert_eq!(rank(0.0, 10), 0);
        assert_eq!(rank(1.0, 10), 9);
        assert_eq!(rank(0.5, 10), 4); // 4.5 → 4
        assert_eq!(rank(0.5, 11), 5);
        assert_eq!(rank(0.99, 1), 0);
    }

    #[test]
    fn a_spilled_sketch_is_the_same_sketch() {
        let wide = |n: usize| -> Vec<f64> {
            (0..n)
                .map(|i| match i % 7 {
                    0 => 0.0,
                    1 => f64::INFINITY,
                    2 => f64::NEG_INFINITY,
                    k => (1.0 - 2.0 * (k % 2) as f64) * 10f64.powi(i as i32 % 40 - 20),
                })
                .collect()
        };
        for n in [0, 1, EXACT_MAX, EXACT_MAX + 1, 5000] {
            let s = sketch(&wide(n));
            let mut e = Encoder::new();
            s.encode(&mut e);
            let b = e.into_inner();
            let mut d = Decoder::new(&b, "sketch");
            assert_eq!(QuantileSketch::decode(&mut d).unwrap(), s);
            assert!(d.is_empty());
            for cut in [0, b.len() / 2, b.len() - 1] {
                let mut d = Decoder::new(&b[..cut], "sketch");
                assert!(QuantileSketch::decode(&mut d).is_err(), "{n} cut at {cut}");
            }
        }
        assert!(sketch(&wide(5000)).collapsed());
    }

    #[test]
    fn small_inputs_are_exact() {
        let v: Vec<f64> = (0..EXACT_MAX)
            .map(|i| ((i * 7919) % 1000) as f64 - 300.0)
            .collect();
        let s = sketch(&v);
        assert!(!s.is_estimate());
        for q in QS {
            assert_eq!(s.quantile(q), exact(&v, q), "q {q}");
        }
        assert_eq!(QuantileSketch::default().quantile(0.5), None);
        // NaN is skipped; infinities are values.
        let s = sketch(&[f64::NAN, 3.0, f64::INFINITY, f64::NEG_INFINITY]);
        assert_eq!(s.count(), 3);
        assert_eq!(s.quantile(0.0), Some(f64::NEG_INFINITY));
        assert_eq!(s.quantile(0.5), Some(3.0));
        assert_eq!(s.quantile(1.0), Some(f64::INFINITY));
    }

    #[test]
    fn the_sketch_switches_after_exact_max() {
        let v: Vec<f64> = (1..=EXACT_MAX as u64 + 1).map(|i| i as f64).collect();
        let s = sketch(&v[..EXACT_MAX]);
        assert!(!s.is_estimate());
        let s = sketch(&v);
        assert!(s.is_estimate());
        assert_eq!(s.count(), EXACT_MAX as u64 + 1);
        for q in QS {
            assert!(
                within(s.quantile(q).unwrap(), exact(&v, q).unwrap()),
                "q {q}"
            );
        }
    }

    #[test]
    fn bin_values_are_within_alpha_of_their_bin() {
        // Every magnitude across the normal range, including bin edges.
        let g = gamma();
        for e in [-300i32, -20, -1, 0, 1, 7, 50, 300] {
            let base = 10f64.powi(e);
            for x in [
                base,
                base * g,
                base * g.powi(3),
                base / g,
                base * 1.000_000_1,
            ] {
                let got = value_of(index(x));
                assert!(within(got, x), "{x}: {got}");
            }
        }
        assert!(within(value_of(index(f64::MAX)), f64::MAX));
        assert!(within(
            value_of(index(f64::MIN_POSITIVE)),
            f64::MIN_POSITIVE
        ));
    }

    #[test]
    fn folding_keeps_the_top_and_is_flagged() {
        // One sign spanning far more than γ^MAX_BINS: the small values fold.
        let mut v: Vec<f64> = (0..400).map(|i| 1e-200 * (1.0 + i as f64)).collect();
        v.extend((0..400).map(|i| 1e200 * (1.0 + i as f64)));
        let s = sketch(&v);
        assert!(s.collapsed());
        if let QuantileSketch::Bins(b) = &s {
            assert!(b.pos.counts.len() <= MAX_BINS);
            assert_eq!(b.count(), 800);
        }
        // The upper half is unaffected.
        for q in [0.6, 0.75, 0.99, 1.0] {
            assert!(
                within(s.quantile(q).unwrap(), exact(&v, q).unwrap()),
                "q {q}"
            );
        }
        assert!(s.heap_bytes() <= std::mem::size_of::<Bins>() + 2 * MAX_BINS * 8 * 2);
        // A narrow input never folds.
        let narrow: Vec<f64> = (0..5000).map(|i| 1.0 + i as f64).collect();
        assert!(!sketch(&narrow).collapsed());
    }

    #[test]
    fn merges_at_the_exact_boundary_and_keep_the_fold_flag() {
        // 128 + 128 = EXACT_MAX values: still exact, as in one pass.
        let v: Vec<f64> = (0..EXACT_MAX).map(|i| i as f64 * 1.5).collect();
        let half = EXACT_MAX / 2;
        let mut a = sketch(&v[..half]);
        a.merge(&sketch(&v[half..]));
        assert!(!a.is_estimate());
        assert_eq!(a.quantile(0.5), sketch(&v).quantile(0.5));
        // One more value: bins, in both orders.
        let mut b = sketch(&v[..half]);
        b.merge(&sketch(&[1e9]));
        b.merge(&sketch(&v[half..]));
        let mut w = v.clone();
        w.push(1e9);
        assert!(b.is_estimate());
        assert_eq!(b, sketch(&w));
        // A folded partial merged into an unfolded sketch whose values lie
        // inside the folded one's kept bins (10¹⁴⁰ against bins up to
        // 10¹⁴⁹), so nothing folds again: the result is still flagged.
        let wide: Vec<f64> = (-150..150).map(|e| 10f64.powi(e)).collect();
        let folded = sketch(&wide);
        assert!(folded.collapsed());
        let mut plain = sketch(&vec![1e140; EXACT_MAX + 1]);
        assert!(plain.is_estimate() && !plain.collapsed());
        plain.merge(&folded);
        assert!(plain.collapsed());
        let mut exact_first = sketch(&[1e140]);
        exact_first.merge(&folded);
        assert!(exact_first.collapsed());
    }

    #[test]
    fn memory_is_bounded_whatever_the_input() {
        // Every bin of both signs used, many times over.
        let mut s = QuantileSketch::default();
        let mut grown = 0;
        for k in 0..200_000u64 {
            let x = (1.0 + ALPHA * 2.0).powi((k % 6000) as i32) * 1e-30;
            grown += s.insert(if k % 2 == 0 { x } else { -x });
        }
        let bound = std::mem::size_of::<Bins>() + 2 * (2 * MAX_BINS) * 8;
        assert!(s.heap_bytes() <= bound, "{} > {bound}", s.heap_bytes());
        // Reported growth adds up to what is held.
        assert_eq!(grown, s.heap_bytes());
    }

    fn arb_value() -> impl Strategy<Value = f64> {
        prop_oneof![
            8 => -1e6f64..1e6,
            // 16 decades (10⁻⁸..10⁸): wide, but inside the no-fold span of
            // γ^MAX_BINS ≈ 5.6·10¹⁷ (folding has its own test).
            3 => (0.0f64..16.0).prop_map(|e| 10f64.powf(e - 8.0)),
            2 => (0.0f64..16.0).prop_map(|e| -(10f64.powf(e - 8.0))),
            1 => Just(0.0),
            1 => Just(-0.0),
            1 => Just(f64::INFINITY),
            1 => Just(f64::NEG_INFINITY),
            1 => Just(f64::NAN),
            1 => (1u32..5).prop_map(f64::from), // ties
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Every quantile is within α of the exact answer (exact up to
        /// EXACT_MAX values), as long as nothing folded.
        #[test]
        fn quantiles_are_within_alpha(values in prop::collection::vec(arb_value(), 0..3000)) {
            let s = sketch(&values);
            prop_assert!(!s.collapsed());
            for q in QS {
                match (s.quantile(q), exact(&values, q)) {
                    (None, None) => {}
                    (Some(got), Some(want)) if !s.is_estimate() => {
                        prop_assert_eq!(got.to_bits(), want.to_bits(), "q {}", q);
                    }
                    (Some(got), Some(want)) => {
                        prop_assert!(within(got, want), "q {}: {} vs {}", q, got, want);
                    }
                    other => prop_assert!(false, "q {}: {:?}", q, other),
                }
            }
        }

        /// Any split into partials, merged in any order, gives the state of
        /// one sequential pass: identical bins, identical answers.
        #[test]
        fn merging_partials_equals_one_pass(
            values in prop::collection::vec(arb_value(), 0..1500),
            cuts in prop::collection::vec(any::<prop::sample::Index>(), 0..6),
            reverse in any::<bool>(),
        ) {
            let mut at: Vec<usize> = cuts.iter().map(|c| c.index(values.len() + 1)).collect();
            at.push(0);
            at.push(values.len());
            at.sort_unstable();
            let mut parts: Vec<QuantileSketch> =
                at.windows(2).map(|w| sketch(&values[w[0]..w[1]])).collect();
            if reverse {
                parts.reverse();
            }
            let mut merged = QuantileSketch::default();
            for p in &parts {
                merged.merge(p);
            }
            let one = sketch(&values);
            prop_assert_eq!(merged.is_estimate(), one.is_estimate());
            prop_assert_eq!(merged.count(), one.count());
            if let (QuantileSketch::Bins(a), QuantileSketch::Bins(b)) = (&merged, &one) {
                prop_assert_eq!(a, b);
            }
            for q in QS {
                prop_assert_eq!(
                    merged.quantile(q).map(f64::to_bits),
                    one.quantile(q).map(f64::to_bits),
                    "q {}", q
                );
            }
        }

        /// Folding too is order independent: wide inputs, split and merged.
        #[test]
        fn folded_sketches_merge_deterministically(
            exps in prop::collection::vec(-300i32..300, 300..1200),
            cut in any::<prop::sample::Index>(),
        ) {
            let values: Vec<f64> = exps.iter().map(|&e| 10f64.powi(e)).collect();
            let c = cut.index(values.len());
            let mut a = sketch(&values[c..]);
            a.merge(&sketch(&values[..c]));
            let one = sketch(&values);
            prop_assert!(one.collapsed());
            prop_assert_eq!(a, one);
        }
    }
}
