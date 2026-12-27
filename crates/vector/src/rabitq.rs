//! RaBitQ codes and their distance estimator (Gao and Long, SIGMOD 2024), with the
//! extension to several bits per dimension (Gao et al., SIGMOD 2025).
//!
//! For a stored vector `x` in a cluster with centroid `c`, let `o = x - c`, rotated.
//! The code holds a vector `u` near the direction of `o` whose entries are odd
//! numbers from `-(2^CODE_BITS - 1)` to `2^CODE_BITS - 1`. With one bit those are
//! just the signs. For a query `q` (section 3.2)
//!
//! ```text
//! <o, q - c>  is estimated without bias by  <u, q - c> * |o|^2 / <u, o>
//! ```
//!
//! Expanding `<x, q>` around `c` (footnote 8) moves everything that involves the
//! centroid into one number per row:
//!
//! ```text
//! <x, q> ~ <c, q> + add + rescale * <u, q>
//! add = <x - c, c> - rescale * <u, c>       rescale = |o|^2 / <u, o>
//! ```
//!
//! So the query is rotated and quantized once, not once per probed cluster.
//!
//! An odd number of up to CODE_BITS bits is a weighted sum of signs, `sum of 2^b *
//! s_b`. A code is therefore stored as CODE_BITS one-bit codes, highest first, and
//! read with the same XOR and popcount.
//!
//! Two deliberate differences from the paper. The query is rounded to the nearest
//! step instead of at random, so a search always returns the same result. And its
//! levels are symmetric around zero, which lets one XOR and popcount per bit plane
//! do the work, without storing each code's own popcount.

use crate::rotation::Rotation;
use crate::simd::{dot_f32, weighted_hamming};

/// Bits per dimension of a stored code.
///
/// Sharper estimates leave fewer rows to rerank, and those are scattered reads. On
/// 100k papers with 32 clusters probed, reranking 200 rows by 1-bit codes, 40 by
/// 2-bit codes or 20 by 3-bit codes all gave a recall@10 of 0.96. That took 37, 22
/// and 20 requests for 1.6, 1.0 and 1.1 MB. The third bit would also add half again
/// to the codes, which compete for the block cache.
pub const CODE_BITS: usize = 2;
/// Step sizes tried for each row when CODE_BITS is above 1.
const STEP_TRIES: usize = 16;

/// Bits per dimension of the quantized query. The paper finds 4 enough for a query
/// relative to its centroid, but this quantizes the whole, longer query. At 256
/// dimensions the error bound below then holds for 91.2% of estimates with 4 bits
/// and 93.5% with 5, where theory promises 94.3%.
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

    /// Appends the code of `x`. Also returns the rotated residual it was made from.
    pub fn encode(&self, x: &[f32], codes: &mut Vec<u8>) -> (Factors, Vec<f32>) {
        let residual: Vec<f32> = x.iter().zip(self.centroid).map(|(x, c)| x - c).collect();
        let rotated = self.rotation.apply(&residual);
        let levels = quantize(&rotated);
        for bit in (0..CODE_BITS).rev() {
            // Set bits stand for -1.
            let (eights, _) = levels.as_chunks::<8>();
            codes.extend(eights.iter().map(|c| c.iter().enumerate().fold(0, |b, (i, l)| b | ((!l >> bit & 1) << i))));
        }
        (self.factors(&residual, &rotated, &levels), rotated)
    }

    fn factors(&self, residual: &[f32], rotated: &[f32], levels: &[u8]) -> Factors {
        let code: Vec<f32> = levels.iter().map(|l| odd(*l)).collect();
        let squared = dot_f32(residual, residual);
        let overlap = dot_f32(&code, rotated);
        if !(squared.is_normal() && overlap.is_normal()) {
            // The row is its centroid, so <c, q> is already the exact answer.
            return Factors::default();
        }
        // Cosine of the angle between the code and the residual.
        let alignment = overlap / (squared * dot_f32(&code, &code)).sqrt();
        let spread = (1.0 - alignment * alignment).max(0.0).sqrt() / (rotated.len() as f32 - 1.0).sqrt();
        let rescale = squared / overlap;
        Factors {
            add: dot_f32(residual, self.centroid) - rescale * dot_f32(&code, &self.rotated_centroid),
            rescale,
            error: CONFIDENCE * squared.sqrt() / alignment * spread,
        }
    }
}

/// The odd number a level stands for.
fn odd(level: u8) -> f32 {
    f32::from(2 * i16::from(level) - ((1 << CODE_BITS) - 1))
}

/// Picks the level of every dimension: 0 for the most negative odd number, and
/// `2^CODE_BITS - 1` for the largest. Of a few step sizes, takes the one whose code
/// points closest to `v`.
fn quantize(v: &[f32]) -> Vec<u8> {
    const HALF: i32 = 1 << (CODE_BITS - 1);
    // How many whole steps of two units a value is away from zero.
    let magnitude = |x: f32, unit: f32| ((x.abs() / (2.0 * unit)) as i32).min(HALF - 1);
    let largest = v.iter().fold(0.0f32, |m, x| m.max(x.abs())).max(f32::MIN_POSITIVE);
    let coarsest = largest / (2 * HALF - 1) as f32;
    // Beyond a fifth of the coarsest step nearly every value would be at the top level.
    let units = (0..STEP_TRIES).map(|i| coarsest * (1.0 - 0.8 * i as f32 / STEP_TRIES as f32));
    let alignment = |unit: f32| {
        let (mut overlap, mut squared) = (0.0f32, 0.0f32);
        for x in v {
            let odd = (2 * magnitude(*x, unit) + 1) as f32;
            overlap += odd * x.abs();
            squared += odd * odd;
        }
        overlap / squared.sqrt()
    };
    let unit = if CODE_BITS == 1 {
        coarsest
    } else {
        units.map(|u| (u, alignment(u))).max_by(|a, b| a.1.total_cmp(&b.1)).map_or(coarsest, |best| best.0)
    };
    v.iter()
        .map(|x| {
            let m = magnitude(*x, unit);
            (if *x < 0.0 { HALF - 1 - m } else { HALF + m }) as u8
        })
        .collect()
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
        // The sum over every sign and every plane when nothing differs, and what each
        // unit of weighted distance takes off it.
        let signs = ((1 << CODE_BITS) - 1) as f32;
        Self { planes, base: signs * unit * TOP_LEVEL * rotated.len() as f32, step: 2.0 * unit }
    }

    /// `<u, q>` for the vector `u` that each code stands for.
    pub fn project(&self, codes: &[u8]) -> Vec<f32> {
        let distances = weighted_hamming(codes, self.planes.len() / QUERY_BITS, &self.planes);
        let (codes, _) = distances.as_chunks::<CODE_BITS>();
        codes.iter().map(|c| self.base - self.step * c.iter().fold(0, |sum, d| 2 * sum + d) as f32).collect()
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
        assert_eq!(code.len(), 128 / 8 * CODE_BITS);
        let projection = QueryCode::new(&rotation.apply(&q)).project(&code)[0];
        assert_eq!(factors.estimate(dot_f32(&x, &q), projection), dot_f32(&x, &q));
    }

    /// Reads a code back, one bit at a time.
    fn decode(code: &[u8]) -> Vec<f32> {
        let plane = code.len() / CODE_BITS;
        let sign = |b: usize, i: usize| if code[b * plane + i / 8] >> (i % 8) & 1 == 1 { -1.0 } else { 1.0 };
        (0..plane * 8).map(|i| (0..CODE_BITS).fold(0.0, |sum, b| 2.0 * sum + sign(b, i))).collect()
    }

    #[test]
    fn projection_matches_the_dot_product_with_the_code() {
        let mut rng = StdRng::seed_from_u64(2);
        let q = unit(256, &mut rng);
        let codes: Vec<u8> = (0..3 * 32 * CODE_BITS).map(|_| rng.random()).collect();
        let found = QueryCode::new(&q).project(&codes);
        assert_eq!(found.len(), 3);
        for (code, found) in codes.as_chunks::<{ 32 * CODE_BITS }>().0.iter().zip(found) {
            let truth = dot_f32(&decode(code), &q);
            assert!((found - truth).abs() < 0.3, "{found} against {truth}");
        }
    }

    #[test]
    fn codes_point_the_same_way_as_the_vector() {
        let mut rng = StdRng::seed_from_u64(4);
        let (x, zero) = (unit(256, &mut rng), vec![0.0; 256]);
        let rotation = Rotation::random(256, &mut rng);
        let mut code = Vec::new();
        let (_, rotated) = Encoder::new(&rotation, &zero).encode(&x, &mut code);
        let code = decode(&code);
        let cosine = dot_f32(&code, &rotated) / dot_f32(&code, &code).sqrt();
        // For normally distributed values, signs alone reach 0.80 and two bits 0.94.
        let expected = if CODE_BITS == 1 { 0.78 } else { 0.92 };
        assert!(cosine > expected, "{cosine}");
    }

    #[test]
    fn a_zero_query_projects_to_nearly_nothing() {
        assert!(QueryCode::new(&[0.0; 64]).project(&[0xa5; 8 * CODE_BITS])[0].abs() < 1e-30);
    }
}
