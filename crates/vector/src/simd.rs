//! Distance kernels, and the only unsafe code in this crate.
//!
//! Every kernel has a portable version. The AVX2 one is chosen at run time, so a
//! single binary works on any x86-64 server and on ARM.
//!
//! The integer kernels return exactly the same value either way. The `f32` one
//! adds in a different order, so its last bits can differ between CPUs.
#![allow(unsafe_code)]

/// Most bit planes `weighted_hamming` takes. A byte sums `popcount << plane`,
/// which reaches 8 * (2^5 - 1) = 248 and would overflow with a sixth.
pub const MAX_PLANES: usize = 5;

/// Panics if the lengths differ.
pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len(), "vectors must have the same length");
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
        // SAFETY: the CPU has every feature the function is compiled for.
        return unsafe { avx2::dot_f32(a, b) };
    }
    scalar::dot_f32(a, b)
}

/// Stored int8 values against a query widened to i16, so that rounding the query
/// adds almost no error. Wraps on overflow, which cannot happen while
/// `sum(|a * b|)` stays below 2^31. Panics if the lengths differ.
pub fn dot_i8(a: &[i8], b: &[i16]) -> i32 {
    assert_eq!(a.len(), b.len(), "vectors must have the same length");
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has every feature the function is compiled for.
        return unsafe { avx2::dot_i8(a, b) };
    }
    scalar::dot_i8(a, b)
}

/// For every `code_len` bytes of `codes`: the sum over j of
/// `2^j * popcount(code ^ planes[j])`, with the planes laid end to end, lowest bit
/// first. Takes many codes at once so that choosing a kernel and preparing the
/// planes happens once per cluster. Panics unless codes are whole and there are
/// 1..=MAX_PLANES whole planes.
pub fn weighted_hamming(codes: &[u8], code_len: usize, planes: &[u8]) -> Vec<u32> {
    let count = planes.len().checked_div(code_len).unwrap_or(0);
    assert!((1..=MAX_PLANES).contains(&count) && planes.len() == count * code_len, "bad bit planes");
    assert!(codes.len().is_multiple_of(code_len), "codes must be whole");
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("popcnt") {
        // SAFETY: the CPU has every feature the function is compiled for.
        return unsafe { avx2::weighted_hamming(codes, code_len, planes) };
    }
    codes.chunks_exact(code_len).map(|code| scalar::weighted_hamming(code, planes, 0)).collect()
}

/// Reinterprets stored bytes as two's complement int8.
pub fn as_i8(bytes: &[u8]) -> &[i8] {
    // SAFETY: u8 and i8 have the same size and alignment, every bit pattern is
    // valid for both, and the result borrows the same memory for as long.
    unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<i8>(), bytes.len()) }
}

mod scalar {
    const LANES: usize = 8;

    /// Eight independent sums, which the compiler can vectorize on any target.
    pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
        let ((a, a_tail), (b, b_tail)) = (a.as_chunks::<LANES>(), b.as_chunks::<LANES>());
        let mut sums = [0.0f32; LANES];
        for (x, y) in a.iter().zip(b) {
            for i in 0..LANES {
                sums[i] += x[i] * y[i];
            }
        }
        let tail: f32 = a_tail.iter().zip(b_tail).map(|(x, y)| x * y).sum();
        sums.iter().sum::<f32>() + tail
    }

    pub fn dot_i8(a: &[i8], b: &[i16]) -> i32 {
        a.iter().zip(b).fold(0i32, |sum, (x, y)| sum.wrapping_add(i32::from(*x) * i32::from(*y)))
    }

    /// Covers bytes `from..` of the code, so the AVX2 version can use it for its tail.
    #[inline]
    pub fn weighted_hamming(code: &[u8], planes: &[u8], from: usize) -> u32 {
        planes.chunks_exact(code.len()).enumerate().map(|(j, plane)| hamming(&code[from..], &plane[from..]) << j).sum()
    }

    #[inline]
    fn hamming(a: &[u8], b: &[u8]) -> u32 {
        let ((a, a_tail), (b, b_tail)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
        let words = a.iter().zip(b).map(|(x, y)| (u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y)).count_ones());
        let tail = a_tail.iter().zip(b_tail).map(|(x, y)| (x ^ y).count_ones());
        words.sum::<u32>() + tail.sum::<u32>()
    }
}

/// Only pointer reads are unsafe in here. The arithmetic intrinsics are safe
/// inside a function that enables their target feature.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2,fma")]
    pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
        let ((a, a_tail), (b, b_tail)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
        let ((a4, a), (b4, b)) = (a.as_chunks::<4>(), b.as_chunks::<4>());
        // Four sums hide the latency of the fused multiply-add.
        let mut sums = [_mm256_setzero_ps(); 4];
        for (x, y) in a4.iter().zip(b4) {
            for i in 0..4 {
                sums[i] = _mm256_fmadd_ps(load_ps(&x[i]), load_ps(&y[i]), sums[i]);
            }
        }
        for (x, y) in a.iter().zip(b) {
            sums[0] = _mm256_fmadd_ps(load_ps(x), load_ps(y), sums[0]);
        }
        let total = _mm256_add_ps(_mm256_add_ps(sums[0], sums[1]), _mm256_add_ps(sums[2], sums[3]));
        let tail: f32 = a_tail.iter().zip(b_tail).map(|(x, y)| x * y).sum();
        horizontal_sum(total) + tail
    }

    #[target_feature(enable = "avx2")]
    fn horizontal_sum(v: __m256) -> f32 {
        let four = _mm_add_ps(_mm256_castps256_ps128(v), _mm256_extractf128_ps::<1>(v));
        let two = _mm_add_ps(four, _mm_movehl_ps(four, four));
        _mm_cvtss_f32(_mm_add_ss(two, _mm_shuffle_ps::<0b01>(two, two)))
    }

    #[target_feature(enable = "avx2")]
    pub fn dot_i8(a: &[i8], b: &[i16]) -> i32 {
        let ((a, a_tail), (b, b_tail)) = (a.as_chunks::<16>(), b.as_chunks::<16>());
        let mut sums = _mm256_setzero_si256();
        for (x, y) in a.iter().zip(b) {
            // SAFETY: `x` is 16 bytes and `y` is 32, exactly what these unaligned loads read.
            let (x, y) = unsafe { (_mm_loadu_si128(x.as_ptr().cast()), _mm256_loadu_si256(y.as_ptr().cast())) };
            sums = _mm256_add_epi32(sums, _mm256_madd_epi16(_mm256_cvtepi8_epi16(x), y));
        }
        let mut lanes = [0i32; 8];
        // SAFETY: `lanes` is 32 bytes, exactly what this unaligned store writes.
        unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), sums) };
        lanes.iter().fold(super::scalar::dot_i8(a_tail, b_tail), |sum, x| sum.wrapping_add(*x))
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub fn weighted_hamming(codes: &[u8], code_len: usize, planes: &[u8]) -> Vec<u32> {
        // Transposed, so one step through the code sees its slice of every plane.
        let steps = code_len / 32;
        let slices: Vec<__m256i> = (0..steps)
            .flat_map(|i| planes.chunks_exact(code_len).rev().map(move |p| &p.as_chunks::<32>().0[i]))
            .map(|chunk| load_bytes(chunk))
            .collect();
        let count = planes.len() / code_len;
        let rows = codes.chunks_exact(code_len);
        rows.map(|code| {
            let mut sums = _mm256_setzero_si256();
            for (chunk, slices) in code.as_chunks::<32>().0.iter().zip(slices.chunks_exact(count)) {
                let x = load_bytes(chunk);
                let mut weighted = _mm256_setzero_si256();
                // Highest plane first, doubling as we go. MAX_PLANES keeps the bytes from overflowing.
                for plane in slices {
                    let bits = popcount_bytes(_mm256_xor_si256(x, *plane));
                    weighted = _mm256_add_epi8(_mm256_add_epi8(weighted, weighted), bits);
                }
                sums = _mm256_add_epi64(sums, _mm256_sad_epu8(weighted, _mm256_setzero_si256()));
            }
            let mut lanes = [0u64; 4];
            // SAFETY: `lanes` is 32 bytes, exactly what this unaligned store writes.
            unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), sums) };
            let tail =
                if steps * 32 < code_len { super::scalar::weighted_hamming(code, planes, steps * 32) } else { 0 };
            lanes.iter().sum::<u64>() as u32 + tail
        })
        .collect()
    }

    /// Counts bits by looking up each half byte with a shuffle (Mula's method).
    #[target_feature(enable = "avx2")]
    fn popcount_bytes(v: __m256i) -> __m256i {
        let counts = _mm256_setr_epi8(
            0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4, 0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4,
        );
        let low = _mm256_set1_epi8(0x0f);
        let low_half = _mm256_shuffle_epi8(counts, _mm256_and_si256(v, low));
        let high_half = _mm256_shuffle_epi8(counts, _mm256_and_si256(_mm256_srli_epi16::<4>(v), low));
        _mm256_add_epi8(low_half, high_half)
    }

    #[target_feature(enable = "avx2")]
    fn load_ps(x: &[f32; 8]) -> __m256 {
        // SAFETY: `x` is 32 readable bytes, and this load needs no alignment.
        unsafe { _mm256_loadu_ps(x.as_ptr()) }
    }

    #[target_feature(enable = "avx2")]
    fn load_bytes(x: &[u8; 32]) -> __m256i {
        // SAFETY: `x` is 32 readable bytes, and this load needs no alignment.
        unsafe { _mm256_loadu_si256(x.as_ptr().cast()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    fn naive_hamming(code: &[u8], planes: &[u8]) -> u32 {
        let mut total = 0;
        for (i, p) in planes.iter().enumerate() {
            total += (code[i % code.len()] ^ p).count_ones() << (i / code.len());
        }
        total
    }

    fn pairs<A: Arbitrary + Clone, B: Arbitrary + Clone>() -> impl Strategy<Value = Vec<(A, B)>> {
        proptest::collection::vec(any::<(A, B)>(), 0..300)
    }

    #[test]
    fn whole_numbers_give_exact_dot_products_at_every_length() {
        for n in 0..=130 {
            let a: Vec<f32> = (0..n).map(|i| (i % 7) as f32 - 3.0).collect();
            let b: Vec<f32> = (0..n).map(|i| (i % 5) as f32 - 1.0).collect();
            let truth: i64 = (0..n).map(|i| (i % 7 - 3) * (i % 5 - 1)).sum();
            assert_eq!(dot_f32(&a, &b), truth as f32, "length {n}");
            assert_eq!(scalar::dot_f32(&a, &b), truth as f32, "length {n}, scalar");
        }
    }

    #[test]
    fn extreme_int8_products_do_not_saturate() {
        // `maddubs`-style kernels clip here. Widening to 16 bits first does not.
        for n in [15, 16, 17, 256, 4096] {
            let truth = 128 * 4095 * n as i32;
            assert_eq!(dot_i8(&vec![-128; n], &vec![-4095; n]), truth, "length {n}");
        }
    }

    #[test]
    fn every_bit_set_at_the_most_planes_does_not_overflow() {
        for len in [8, 32, 40, 512] {
            let truth = 8 * len as u32 * ((1 << MAX_PLANES) - 1);
            assert_eq!(weighted_hamming(&vec![0; 2 * len], len, &vec![0xff; len * MAX_PLANES]), vec![truth; 2]);
        }
    }

    #[test]
    fn empty_input_is_zero() {
        assert_eq!(dot_f32(&[], &[]), 0.0);
        assert_eq!(dot_i8(&[], &[]), 0);
        assert!(weighted_hamming(&[], 8, &[0; 8]).is_empty());
    }

    #[test]
    #[should_panic(expected = "same length")]
    fn mismatched_lengths_panic_instead_of_reading_out_of_bounds() {
        dot_f32(&[1.0; 16], &[1.0; 8]);
    }

    #[test]
    #[should_panic(expected = "bad bit planes")]
    fn a_partial_plane_panics_instead_of_reading_out_of_bounds() {
        weighted_hamming(&[0; 32], 32, &[0; 40]);
    }

    #[test]
    #[should_panic(expected = "codes must be whole")]
    fn a_partial_code_panics_instead_of_being_dropped() {
        weighted_hamming(&[0; 33], 32, &[0; 32]);
    }

    proptest! {
        #[test]
        fn simd_f32_agrees_with_scalar(v in proptest::collection::vec((-10.0f32..10.0, -10.0f32..10.0), 0..300)) {
            let (a, b): (Vec<f32>, Vec<f32>) = v.into_iter().unzip();
            let size: f32 = a.iter().zip(&b).map(|(x, y)| (x * y).abs()).sum();
            // Rounding error grows with the sum of magnitudes, not with the result.
            prop_assert!((dot_f32(&a, &b) - scalar::dot_f32(&a, &b)).abs() <= 1e-5 * size + 1e-6);
        }

        #[test]
        fn simd_int8_equals_scalar(v in pairs::<i8, i16>()) {
            let (a, b): (Vec<i8>, Vec<i16>) = v.into_iter().unzip();
            prop_assert_eq!(dot_i8(&a, &b), scalar::dot_i8(&a, &b));
        }

        #[test]
        fn hamming_equals_the_definition(
            code_len in 1usize..150,
            rows in 0usize..4,
            planes in 1..=MAX_PLANES,
            seed in any::<u64>(),
        ) {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut bytes = |n: usize| (0..n).map(|_| rng.random()).collect::<Vec<u8>>();
            let (codes, planes) = (bytes(rows * code_len), bytes(planes * code_len));
            let truth: Vec<u32> = codes.chunks_exact(code_len).map(|c| naive_hamming(c, &planes)).collect();
            let scalar: Vec<u32> =
                codes.chunks_exact(code_len).map(|c| scalar::weighted_hamming(c, &planes, 0)).collect();
            prop_assert_eq!(&weighted_hamming(&codes, code_len, &planes), &truth);
            prop_assert_eq!(&scalar, &truth);
        }

        #[test]
        fn bytes_reinterpret_as_twos_complement(v in proptest::collection::vec(any::<u8>(), 0..50)) {
            let expected: Vec<i8> = v.iter().map(|b| *b as i8).collect();
            prop_assert_eq!(as_i8(&v), &expected[..]);
        }
    }
}
