//! 1-bit RaBitQ codes and their distance estimator (Gao and Long, SIGMOD 2024).
//!
//! For a stored vector `x` in a cluster with centroid `c`, let `r = |x - c|` and
//! let `o = (x - c) / r`. The code holds the signs of the rotated `o`. Read back,
//! the signs are a unit vector `u` near `o`, and for a query `q` (section 3.2)
//!
//! ```text
//! <o, q - c>  is estimated without bias by  <u, q - c> / <u, o>
//! ```
//!
//! Expanding `<x, q>` around `c` (footnote 8) moves everything that involves the
//! centroid into one number per row:
//!
//! ```text
//! <x, q> ~ <c, q> + add + rescale * <u, q>
//! add = <x - c, c> - rescale * <u, c>       rescale = r / <u, o>
//! ```
//!
//! So the query is rotated and quantized once, not once per probed cluster.
//!
//! Two deliberate differences from the paper. The query is rounded to the nearest
//! step instead of at random, so a search always returns the same result. And its
//! levels are symmetric around zero, which lets one XOR and popcount per bit plane
//! do the work, without storing each code's own popcount.

use crate::rotation::Rotation;
use crate::simd::{dot_f32, weighted_hamming};

/// Bits per dimension of the quantized query. The paper finds 4 enough for a query
/// relative to its centroid, but this quantizes the whole, longer query. At 256
/// dimensions the error bound below then holds for 93.2% of estimates with 4 bits
/// and 94.2% with 5, where theory promises 94.3%.
const QUERY_BITS: usize = 5;
const TOP_LEVEL: f32 = ((1 << QUERY_BITS) - 1) as f32;

/// The paper's confidence parameter, called epsilon_0 there.
const CONFIDENCE: f32 = 1.9;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Factors {
    pub add: f32,
    pub rescale: f32,
    /// Times `|q - c|`, this bounds the estimate's error with high probability.
    pub error: f32,
}

/// Encodes the rows of one cluster.
pub struct Encoder<'a> {
    rotation: &'a Rotation,
    centroid: &'a [f32],
    rotated_centroid: Vec<f32>,
}

impl<'a> Encoder<'a> {
    pub fn new(rotation: &'a Rotation, centroid: &'a [f32]) -> Self {
        Self { rotation, centroid, rotated_centroid: rotation.apply(centroid) }
    }

    /// Appends the code of `x`: one bit per rotated dimension, set when negative.
    /// Also returns the rotated residual the code was made from.
    pub fn encode(&self, x: &[f32], codes: &mut Vec<u8>) -> (Factors, Vec<f32>) {
        let residual: Vec<f32> = x.iter().zip(self.centroid).map(|(x, c)| x - c).collect();
        let rotated = self.rotation.apply(&residual);
        let factors = self.factors(&residual, &rotated);
        let (eights, _) = rotated.as_chunks::<8>();
        codes.extend(eights.iter().map(|c| c.iter().enumerate().fold(0, |b, (i, v)| b | (u8::from(*v < 0.0) << i))));
        (factors, rotated)
    }

    fn factors(&self, residual: &[f32], rotated: &[f32]) -> Factors {
        let norm = dot_f32(residual, residual).sqrt();
        let dims = rotated.len() as f32;
        // <u, o>, with u = signs / sqrt(dims).
        let alignment = rotated.iter().map(|v| v.abs()).sum::<f32>() / (dims.sqrt() * norm);
        if !alignment.is_normal() {
            // The row is its centroid, so <c, q> is already the exact answer.
            return Factors::default();
        }
        let sign_sum: f32 =
            rotated.iter().zip(&self.rotated_centroid).map(|(v, c)| if *v < 0.0 { -c } else { *c }).sum();
        let rescale = norm / alignment;
        Factors {
            add: dot_f32(residual, self.centroid) - rescale * sign_sum / dims.sqrt(),
            rescale,
            error: CONFIDENCE * rescale * (1.0 - alignment * alignment).max(0.0).sqrt() / (dims - 1.0).sqrt(),
        }
    }
}

/// A rotated query, quantized and cut into bit planes.
pub struct QueryCode {
    planes: Vec<u8>,
    base: f32,
    step: f32,
}

impl QueryCode {
    pub fn new(rotated: &[f32]) -> Self {
        let largest = rotated.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        // Levels are the odd multiples of `unit` from -TOP_LEVEL to TOP_LEVEL.
        let unit = (largest / TOP_LEVEL).max(f32::MIN_POSITIVE);
        let levels: Vec<u8> =
            rotated.iter().map(|v| ((v / unit + TOP_LEVEL) / 2.0).round().clamp(0.0, TOP_LEVEL) as u8).collect();
        let mut planes = Vec::with_capacity(QUERY_BITS * levels.len() / 8);
        for bit in 0..QUERY_BITS {
            let (eights, _) = levels.as_chunks::<8>();
            // Stored codes mark negative dimensions, so planes mark clear bits.
            planes
                .extend(eights.iter().map(|c| c.iter().enumerate().fold(0u8, |b, (i, l)| b | ((!l >> bit & 1) << i))));
        }
        let dims = rotated.len() as f32;
        Self { planes, base: unit * TOP_LEVEL * dims.sqrt(), step: 2.0 * unit / dims.sqrt() }
    }

    /// `<u, q>` for the unit vector `u` that each code stands for.
    pub fn project(&self, codes: &[u8]) -> Vec<f32> {
        let code_len = self.planes.len() / QUERY_BITS;
        weighted_hamming(codes, code_len, &self.planes).iter().map(|d| self.base - self.step * *d as f32).collect()
    }
}

impl Factors {
    /// The estimate of `<x, q>`, given `<c, q>` for the centroid of `x`, and
    /// `<u, q>` for its code.
    #[inline]
    pub fn estimate(&self, centroid_dot: f32, projection: f32) -> f32 {
        centroid_dot + self.add + self.rescale * projection
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    fn unit(dim: usize, rng: &mut StdRng) -> Vec<f32> {
        let v: Vec<f32> = (0..dim).map(|_| rng.random_range(-1.0f32..1.0)).collect();
        let norm = dot_f32(&v, &v).sqrt();
        v.iter().map(|x| x / norm).collect()
    }

    /// `amount` parts of `towards`, the rest random, at unit length.
    fn near(towards: &[f32], amount: f32, rng: &mut StdRng) -> Vec<f32> {
        let v: Vec<f32> = unit(towards.len(), rng).iter().zip(towards).map(|(n, t)| n + amount * t).collect();
        let norm = dot_f32(&v, &v).sqrt();
        v.iter().map(|x| x / norm).collect()
    }

    fn distance(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum::<f32>().sqrt()
    }

    /// `(estimate - truth, claimed bound)` over fresh rotations, vectors and queries.
    fn errors(dim: usize, trials: usize) -> Vec<(f32, f32)> {
        let mut rng = StdRng::seed_from_u64(dim as u64);
        let mut out = Vec::new();
        while out.len() < trials {
            let rotation = Rotation::random(dim, &mut rng);
            let center: Vec<f32> = unit(dim, &mut rng).iter().map(|x| x * 0.7).collect();
            let encoder = Encoder::new(&rotation, &center);
            for _ in 0..20 {
                let (x, q) = (near(&center, 1.0, &mut rng), near(&center, 1.5, &mut rng));
                let mut code = Vec::new();
                let (factors, _) = encoder.encode(&x, &mut code);
                let projection = QueryCode::new(&rotation.apply(&q)).project(&code)[0];
                let estimate = factors.estimate(dot_f32(&center, &q), projection);
                out.push((estimate - dot_f32(&x, &q), factors.error * distance(&q, &center)));
            }
        }
        out
    }

    #[test]
    fn the_error_bound_holds_and_is_not_loose() {
        for dim in [64, 100, 256, 320, 768] {
            let errors = errors(dim, 4_000);
            let share =
                |scale: f32| errors.iter().filter(|(e, b)| e.abs() <= b * scale).count() as f64 / errors.len() as f64;
            let (held, held_at_half) = (share(1.0), share(0.5));
            println!("dim {dim}: bound held {:.2}%, half the bound {:.2}%", held * 100.0, held_at_half * 100.0);
            // 1.9 standard deviations of a normal distribution cover 94.3%.
            assert!(held > 0.92, "dim {dim}: held for {held}");
            assert!(held_at_half < 0.80, "dim {dim}: half the bound already covers {held_at_half}");
        }
    }

    #[test]
    fn estimates_are_unbiased() {
        for dim in [100, 256] {
            let errors = errors(dim, 8_000);
            let n = errors.len() as f64;
            let mean = errors.iter().map(|(e, _)| f64::from(*e)).sum::<f64>() / n;
            let variance = errors.iter().map(|(e, _)| (f64::from(*e) - mean).powi(2)).sum::<f64>() / n;
            let standard_error = (variance / n).sqrt();
            assert!(mean.abs() < 4.0 * standard_error, "dim {dim}: mean error {mean}, one sigma is {standard_error}");
        }
    }

    #[test]
    fn a_row_equal_to_its_centroid_is_scored_exactly() {
        let mut rng = StdRng::seed_from_u64(1);
        let rotation = Rotation::random(100, &mut rng);
        let (x, q) = (unit(100, &mut rng), unit(100, &mut rng));
        let mut code = Vec::new();
        let (factors, _) = Encoder::new(&rotation, &x).encode(&x, &mut code);
        assert_eq!(code.len(), 128 / 8);
        let projection = QueryCode::new(&rotation.apply(&q)).project(&code)[0];
        assert_eq!(factors.estimate(dot_f32(&x, &q), projection), dot_f32(&x, &q));
    }

    #[test]
    fn projection_matches_the_dot_product_with_the_signs() {
        let mut rng = StdRng::seed_from_u64(2);
        let q = unit(256, &mut rng);
        let code: Vec<u8> = (0..32).map(|_| rng.random()).collect();
        let truth: f32 = q.iter().enumerate().map(|(i, v)| if code[i / 8] >> (i % 8) & 1 == 1 { -v } else { *v }).sum();
        let found = QueryCode::new(&q).project(&code)[0];
        assert!((found - truth / 16.0).abs() < 0.01, "{found} against {}", truth / 16.0);
    }

    #[test]
    fn a_zero_query_projects_to_nearly_nothing() {
        assert!(QueryCode::new(&[0.0; 64]).project(&[0xa5; 8])[0].abs() < 1e-30);
    }
}
