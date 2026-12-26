//! A fast random rotation: sign flips and Walsh-Hadamard transforms.
//!
//! RaBitQ needs a random orthogonal matrix. A dense one takes D^2 floats and D^2
//! multiplications. Three rounds of random signs followed by a normalized
//! Hadamard transform approximate it in O(D log D), and only the sign bits need
//! storing: 96 bytes for 256 dimensions.
//!
//! The transform needs a power of two. Other sizes are cut into power-of-two
//! blocks, largest first, and a fixed permutation mixes the blocks between
//! rounds. This is the "block rotation" of the RaBitQ authors' library.

use coldseek_core::{Error, Result};
use rand::Rng;

const ROUNDS: usize = 3;
/// Codes are compared 64 bits at a time, and 64 is also the smallest useful code:
/// the estimator's error shrinks with the square root of the length.
const ALIGN: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct Rotation {
    padded: usize,
    stride: usize,
    /// `ROUNDS * padded` values of 1.0 or -1.0.
    signs: Vec<f32>,
}

impl Rotation {
    pub fn random(dim: usize, rng: &mut impl Rng) -> Self {
        let bytes: Vec<u8> = (0..Self::stored_len(dim)).map(|_| rng.random()).collect();
        Self::from_signs(dim, &bytes)
    }

    /// The length of a rotated vector: `dim` rounded up to a multiple of 64.
    pub fn padded_dim(dim: usize) -> usize {
        dim.max(1).next_multiple_of(ALIGN)
    }

    pub fn stored_len(dim: usize) -> usize {
        ROUNDS * Self::padded_dim(dim) / 8
    }

    pub fn from_bytes(dim: usize, bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::stored_len(dim) {
            return Err(Error::corrupt("vectors: rotation has the wrong size"));
        }
        Ok(Self::from_signs(dim, bytes))
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let (eights, _) = self.signs.as_chunks::<8>();
        eights.iter().map(|c| c.iter().enumerate().fold(0, |b, (i, s)| b | (u8::from(*s < 0.0) << i))).collect()
    }

    fn from_signs(dim: usize, bytes: &[u8]) -> Self {
        let padded = Self::padded_dim(dim);
        let signs = bytes.iter().flat_map(|b| (0..8).map(move |i| if b >> i & 1 == 1 { -1.0 } else { 1.0 })).collect();
        Self { padded, stride: mixing_stride(padded), signs }
    }

    pub fn memory_bytes(&self) -> usize {
        self.signs.len() * size_of::<f32>()
    }

    /// Pads with zeros, then rotates. Lengths and angles are preserved.
    pub fn apply(&self, input: &[f32]) -> Vec<f32> {
        let mut x = vec![0.0; self.padded];
        for (out, v) in x.iter_mut().zip(input) {
            *out = *v;
        }
        for (round, signs) in self.signs.chunks_exact(self.padded).enumerate() {
            if round > 0 && !self.padded.is_power_of_two() {
                x = (0..self.padded).map(|i| x[i * self.stride % self.padded]).collect();
            }
            x.iter_mut().zip(signs).for_each(|(v, s)| *v *= s);
            hadamard_blocks(&mut x);
        }
        x
    }
}

/// Near the golden ratio, so neighbours land far apart, and coprime, so it is a permutation.
fn mixing_stride(n: usize) -> usize {
    let gcd = |mut a: usize, mut b: usize| {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    let start = (n * 618 / 1000) | 1;
    (start..).step_by(2).find(|s| gcd(*s, n) == 1).unwrap_or(1)
}

fn hadamard_blocks(mut x: &mut [f32]) {
    while !x.is_empty() {
        let size = 1usize << x.len().ilog2();
        let (block, rest) = x.split_at_mut(size);
        hadamard(block);
        x = rest;
    }
}

fn hadamard(x: &mut [f32]) {
    let scale = 1.0 / (x.len() as f32).sqrt();
    let mut half = 1;
    while half < x.len() {
        for pair in x.chunks_exact_mut(2 * half) {
            let (low, high) = pair.split_at_mut(half);
            for (a, b) in low.iter_mut().zip(high) {
                (*a, *b) = (*a + *b, *a - *b);
            }
        }
        half *= 2;
    }
    x.iter_mut().for_each(|v| *v *= scale);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simd::dot_f32;
    use rand::{SeedableRng, rngs::StdRng};

    const DIMS: [usize; 9] = [1, 3, 64, 65, 100, 192, 256, 320, 1000];

    fn vector(dim: usize, seed: u64) -> Vec<f32> {
        let mut rng = StdRng::seed_from_u64(seed);
        (0..dim).map(|_| rng.random_range(-1.0f32..1.0)).collect()
    }

    #[test]
    fn dot_products_survive_the_rotation() {
        for dim in DIMS {
            let r = Rotation::random(dim, &mut StdRng::seed_from_u64(1));
            let (a, b) = (vector(dim, 2), vector(dim, 3));
            let (ra, rb) = (r.apply(&a), r.apply(&b));
            assert_eq!(ra.len(), Rotation::padded_dim(dim));
            assert!((dot_f32(&a, &b) - dot_f32(&ra, &rb)).abs() < 1e-3, "dim {dim}");
            assert!((dot_f32(&a, &a) - dot_f32(&ra, &ra)).abs() < 1e-3, "dim {dim}");
        }
    }

    #[test]
    fn stored_bytes_rebuild_the_same_rotation() {
        for dim in DIMS {
            let r = Rotation::random(dim, &mut StdRng::seed_from_u64(9));
            let bytes = r.to_bytes();
            assert_eq!(bytes.len(), Rotation::stored_len(dim));
            assert_eq!(Rotation::from_bytes(dim, &bytes).unwrap(), r);
        }
        assert!(Rotation::from_bytes(256, &[0; 95]).is_err());
    }

    #[test]
    fn a_single_spike_is_spread_over_every_dimension() {
        // Without mixing between blocks, a spike would stay inside its own block.
        for dim in [256, 320, 448, 1000] {
            let r = Rotation::random(dim, &mut StdRng::seed_from_u64(4));
            let mut spike = vec![0.0; dim];
            spike[dim - 1] = 1.0;
            let out = r.apply(&spike);
            let largest = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            let touched = out.iter().filter(|v| v.abs() > 1e-6).count();
            assert!(largest < 6.0 / (out.len() as f32).sqrt(), "dim {dim}: largest {largest}");
            assert!(touched > out.len() / 2, "dim {dim}: only {touched} dimensions touched");
        }
    }
}
