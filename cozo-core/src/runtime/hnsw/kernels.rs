/*
 * Copyright 2026, Shan Rizvi (mnestic fork).
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 */

//! The one set of HNSW distance kernels (mnestic fork; write-path plan, D1).
//!
//! Every HNSW distance — incremental insert, search, repair, exact scan and
//! the flat bulk builder — goes through these functions, so a graph built in
//! bulk and a graph maintained row by row compare vectors with the same
//! arithmetic. Each kernel sums into eight independent accumulators of the
//! element type, a shape the compiler vectorises without fast-math. The
//! previous incremental kernel widened every `f32` to `f64` and summed into
//! one accumulator, a serial dependency chain that could not vectorise.
//!
//! Precision: `f32` vectors are summed in `f32`, as the bulk builder always
//! did. The squared norm of a vector is the same sum as its dot product with
//! itself, lane for lane, so the cosine distance of a vector to itself is
//! exactly zero and every kernel is symmetric in its arguments.

/// Eight-accumulator unrolled reduction of `f(a[i], b[i])` over two slices of
/// equal length. Iterating fixed eight-element chunks leaves no bounds checks
/// in the loop body, so the eight lanes vectorise.
macro_rules! unrolled {
    ($a:expr, $b:expr, $t:ty, $f:expr) => {{
        let a = $a;
        let b = $b;
        debug_assert_eq!(a.len(), b.len());
        let n = a.len().min(b.len());
        let (a, b) = (&a[..n], &b[..n]);
        let mut acc: [$t; 8] = [0.0; 8];
        let ca = a.chunks_exact(8);
        let cb = b.chunks_exact(8);
        let (ta, tb) = (ca.remainder(), cb.remainder());
        for (x, y) in ca.zip(cb) {
            let x: &[$t; 8] = x.try_into().unwrap();
            let y: &[$t; 8] = y.try_into().unwrap();
            for j in 0..8 {
                acc[j] += $f(x[j], y[j]);
            }
        }
        let mut sum: $t = 0.0;
        for v in &acc {
            sum += *v;
        }
        for (x, y) in ta.iter().zip(tb) {
            sum += $f(*x, *y);
        }
        sum
    }};
}

#[inline]
pub(crate) fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    unrolled!(a, b, f32, |x: f32, y: f32| x * y)
}

#[inline]
pub(crate) fn dot_f64(a: &[f64], b: &[f64]) -> f64 {
    unrolled!(a, b, f64, |x: f64, y: f64| x * y)
}

#[inline]
pub(crate) fn l2_sq_f32(a: &[f32], b: &[f32]) -> f32 {
    unrolled!(a, b, f32, |x: f32, y: f32| (x - y) * (x - y))
}

#[inline]
pub(crate) fn l2_sq_f64(a: &[f64], b: &[f64]) -> f64 {
    unrolled!(a, b, f64, |x: f64, y: f64| (x - y) * (x - y))
}

/// `(dot(a, b), dot(b, b))` in one pass. Each result is bit-identical to the
/// corresponding single kernel: the two sums use separate accumulators of the
/// same shape and the same reduction order.
macro_rules! dot_and_norm {
    ($name:ident, $t:ty) => {
        #[inline]
        pub(crate) fn $name(a: &[$t], b: &[$t]) -> ($t, $t) {
            debug_assert_eq!(a.len(), b.len());
            let n = a.len().min(b.len());
            let (a, b) = (&a[..n], &b[..n]);
            let mut dot: [$t; 8] = [0.0; 8];
            let mut norm: [$t; 8] = [0.0; 8];
            let ca = a.chunks_exact(8);
            let cb = b.chunks_exact(8);
            let (ta, tb) = (ca.remainder(), cb.remainder());
            for (x, y) in ca.zip(cb) {
                let x: &[$t; 8] = x.try_into().unwrap();
                let y: &[$t; 8] = y.try_into().unwrap();
                for j in 0..8 {
                    dot[j] += x[j] * y[j];
                    norm[j] += y[j] * y[j];
                }
            }
            let (mut d, mut m): ($t, $t) = (0.0, 0.0);
            for j in 0..8 {
                d += dot[j];
                m += norm[j];
            }
            for (x, y) in ta.iter().zip(tb) {
                d += x * y;
                m += y * y;
            }
            (d, m)
        }
    };
}

dot_and_norm!(dot_and_norm_f32, f32);
dot_and_norm!(dot_and_norm_f64, f64);

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(dim: usize, seed: u64) -> (Vec<f32>, Vec<f32>) {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 40) as f32 / (1u64 << 24) as f32 - 0.5
        };
        (
            (0..dim).map(|_| next()).collect(),
            (0..dim).map(|_| next()).collect(),
        )
    }

    fn reference_dot(a: &[f32], b: &[f32]) -> f64 {
        a.iter().zip(b).map(|(&x, &y)| x as f64 * y as f64).sum()
    }

    #[test]
    fn f32_kernels_match_an_f64_reference_at_every_tail_length() {
        for dim in [1, 7, 8, 9, 15, 16, 17, 383, 384, 385, 1536] {
            let (a, b) = vecs(dim, dim as u64);
            let exact = reference_dot(&a, &b);
            let scale: f64 = a
                .iter()
                .zip(&b)
                .map(|(&x, &y)| (x as f64 * y as f64).abs())
                .sum();
            let got = dot_f32(&a, &b) as f64;
            assert!(
                (got - exact).abs() <= 5e-5 * scale.max(1.0),
                "dim {dim}: {got} vs {exact}"
            );
            let l2_exact: f64 = a
                .iter()
                .zip(&b)
                .map(|(&x, &y)| (x as f64 - y as f64).powi(2))
                .sum();
            let l2 = l2_sq_f32(&a, &b) as f64;
            assert!((l2 - l2_exact).abs() <= 5e-5 * l2_exact.max(1.0), "dim {dim}");
            let (d, n) = dot_and_norm_f32(&a, &b);
            assert_eq!(d.to_bits(), dot_f32(&a, &b).to_bits(), "dim {dim}");
            assert_eq!(n.to_bits(), dot_f32(&b, &b).to_bits(), "dim {dim}");
        }
    }

    #[test]
    fn kernels_are_symmetric_and_self_consistent() {
        let (a, b) = vecs(1536, 3);
        assert_eq!(dot_f32(&a, &b).to_bits(), dot_f32(&b, &a).to_bits());
        assert_eq!(l2_sq_f32(&a, &b).to_bits(), l2_sq_f32(&b, &a).to_bits());
        let (d, n) = dot_and_norm_f32(&a, &a);
        assert_eq!(d.to_bits(), n.to_bits());
        assert_eq!(l2_sq_f32(&a, &a), 0.0);
        let a64: Vec<f64> = a.iter().map(|&x| x as f64).collect();
        let b64: Vec<f64> = b.iter().map(|&x| x as f64).collect();
        assert_eq!(dot_f64(&a64, &b64).to_bits(), dot_f64(&b64, &a64).to_bits());
        let (d, n) = dot_and_norm_f64(&a64, &a64);
        assert_eq!(d.to_bits(), n.to_bits());
        assert_eq!(l2_sq_f64(&a64, &a64), 0.0);
    }
}
