//! HyperLogLog register arithmetic, shared by the persisted per-segment
//! sketches (precision 10, ADR-0049) and query-time distinct counts
//! (precision 12, ADR-0050).
//!
//! - **Registers:** a 64-bit hash's top `p` bits pick one of `2^p`
//!   registers. The register keeps the largest rank seen: the position of
//!   the first set bit in the remaining `64 - p` bits, or `65 - p` when they
//!   are all zero.
//! - **Estimate:** Ertl's improved raw estimator ("New cardinality
//!   estimation algorithms for HyperLogLog sketches", 2017). It needs no
//!   empirical bias tables and is accurate from 0 to 2^64; the relative
//!   standard error is about `1.04 / sqrt(2^p)`.
//!
//! Callers must feed well-mixed hashes (every bit uniform).

/// Largest register value at precision `p`.
pub fn max_rank(p: u32) -> u8 {
    (64 - p + 1) as u8
}

/// Register index and rank of hash `h` at precision `p` (4 ≤ p ≤ 18).
pub fn index_rank(h: u64, p: u32) -> (usize, u8) {
    let idx = (h >> (64 - p)) as usize;
    let w = h << p;
    let rank = (w.leading_zeros() + 1).min(u32::from(max_rank(p))) as u8;
    (idx, rank)
}

/// Fold hash `h` into `regs` (length `2^p`).
pub fn add(regs: &mut [u8], p: u32, h: u64) {
    let (idx, rank) = index_rank(h, p);
    if let Some(r) = regs.get_mut(idx) {
        if *r < rank {
            *r = rank;
        }
    }
}

/// Union: register-wise maximum (equal lengths).
pub fn merge(dst: &mut [u8], src: &[u8]) {
    for (a, b) in dst.iter_mut().zip(src) {
        *a = (*a).max(*b);
    }
}

/// Estimated number of distinct hashes folded into `regs` (length `2^p`).
pub fn estimate(regs: &[u8], p: u32) -> f64 {
    let q = usize::from(max_rank(p)) - 1;
    let mut c = vec![0u32; q + 2];
    for &r in regs {
        if let Some(x) = c.get_mut(usize::from(r)) {
            *x += 1;
        }
    }
    let m = regs.len() as f64;
    if m == 0.0 {
        return 0.0;
    }
    let mut z = m * tau(1.0 - f64::from(c[q + 1]) / m);
    for k in (1..=q).rev() {
        z = 0.5 * (z + f64::from(c[k]));
    }
    z += m * sigma(f64::from(c[0]) / m);
    if z.is_infinite() {
        return 0.0; // all registers zero
    }
    let alpha_inf = 1.0 / (2.0 * std::f64::consts::LN_2);
    alpha_inf * m * m / z
}

fn sigma(mut x: f64) -> f64 {
    if x >= 1.0 {
        return f64::INFINITY;
    }
    let (mut y, mut z) = (1.0, x);
    loop {
        x *= x;
        let prev = z;
        z += x * y;
        y += y;
        if z == prev {
            return z;
        }
    }
}

fn tau(mut x: f64) -> f64 {
    if x <= 0.0 || x >= 1.0 {
        return 0.0;
    }
    let (mut y, mut z) = (1.0, 1.0 - x);
    loop {
        x = x.sqrt();
        let prev = z;
        y *= 0.5;
        z -= (1.0 - x).powi(2) * y;
        if z == prev {
            return z / 3.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix(mut z: u64) -> u64 {
        z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    #[test]
    fn accurate_at_several_precisions() {
        for p in [10u32, 12, 14] {
            let m = 1usize << p;
            let rse = 1.04 / (m as f64).sqrt();
            for n in [0u64, 1, 100, 10_000, 300_000] {
                let mut regs = vec![0u8; m];
                for i in 0..n {
                    add(&mut regs, p, mix(i ^ (u64::from(p) << 50)));
                }
                let e = estimate(&regs, p);
                let tol = (n as f64 * 4.0 * rse).max(1.0);
                assert!((e - n as f64).abs() <= tol, "p={p} n={n} e={e}");
            }
        }
    }

    #[test]
    fn ranks_saturate() {
        assert_eq!(index_rank(0, 12), (0, 53));
        assert_eq!(index_rank(u64::MAX, 12), (4095, 1));
        assert_eq!(max_rank(10), 55);
        let mut a = vec![0u8, 3, 1];
        merge(&mut a, &[2, 1, 1]);
        assert_eq!(a, vec![2, 3, 1]);
        assert_eq!(estimate(&[], 4), 0.0);
    }
}
