//! Bytes on disk. All numbers are little-endian.
//!
//! ```text
//! hot   META       version, dim, rows, clusters: u32 each
//!       ROTATION   sign bits
//!       CENTROIDS  clusters * dim * f32
//!       CLUSTERS   clusters * { rows, guests, crc of its code block: u32 each }
//! cold  CODES      one block per cluster, in cluster order
//!       INT8       one record per row, in row order
//!
//! code block   add_min, add_step, rescale_step, error_step: f32 each
//!              (rows + guests) * code
//!              (rows + guests) * { add, rescale, error: u16 }
//!              guests * row: u32
//! int8 record  scale: f32, rotated residual: i8 each, crc: u32
//! ```
//!
//! A cluster's rows are numbered consecutively. Its guests are rows of other
//! clusters that have a second code here, so theirs are listed.
//!
//! Every position follows from the row counts, so no offsets are stored that could
//! disagree with them.
//!
//! A code block's checksum is hot, at 4 bytes per cluster. An int8 record carries
//! its own, because a million of them would not fit in memory. Reranked rows are
//! scattered, so larger records would mostly fetch unwanted neighbours, while one
//! checksum per row adds only 1.5% at 256 dimensions. It also covers the row
//! number, or a record read from the wrong place would look intact.
//!
//! The int8 values are the rotated residual, not the vector itself. Residuals are
//! shorter, and rotation evens out large single dimensions, which would otherwise
//! set a coarse step for the whole row. On 10k test rows that raised the best
//! recall@10 int8 can reach from 0.974 to 0.993.

use std::borrow::Cow;

use coldseek_core::{Error, Result};

use crate::rabitq::{CODE_BITS, Factors};
use crate::rotation::Rotation;
use crate::simd::{as_i8, dot_i8};

pub const TAG_META: u32 = 1;
pub const TAG_ROTATION: u32 = 2;
pub const TAG_CENTROIDS: u32 = 3;
pub const TAG_CLUSTERS: u32 = 4;
pub const TAG_CODES: u32 = 5;
pub const TAG_INT8: u32 = 6;

/// Raised whenever the bytes change meaning. Version 1 had no version number and no
/// guests.
const VERSION: u32 = 2;

/// Largest supported dimension. It keeps int8 dot products inside an i32: see
/// `RerankQuery`.
pub const MAX_DIM: usize = 4096;

const CODE_HEADER: usize = 16;
const FACTORS: usize = 6;
const ROW: usize = 4;
const SCALE: usize = 4;
const CRC: usize = 4;
const U16_MAX: f32 = u16::MAX as f32;

pub fn corrupt(what: &str) -> Error {
    Error::corrupt(format!("vectors: {what}"))
}

/// Everything needed to compute where a block starts and how long it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    pub dim: usize,
    pub rows: usize,
    pub clusters: usize,
}

impl Shape {
    pub fn to_bytes(self) -> Vec<u8> {
        let counts = [self.dim, self.rows, self.clusters].map(|v| v as u32);
        [VERSION].iter().chain(&counts).flat_map(|v| v.to_le_bytes()).collect()
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let [VERSION, dim, rows, clusters] = u32s(bytes)[..] else {
            return Err(corrupt(&format!("not in format version {VERSION}, so the index must be rebuilt")));
        };
        let shape = Self { dim: dim as usize, rows: rows as usize, clusters: clusters as usize };
        let sensible = shape.dim <= MAX_DIM
            && (shape.dim > 0 || shape.rows == 0)
            && shape.clusters <= shape.rows
            && (shape.clusters > 0 || shape.rows == 0);
        if sensible { Ok(shape) } else { Err(corrupt("impossible header")) }
    }

    pub fn code_len(&self) -> usize {
        Rotation::padded_dim(self.dim) / 8 * CODE_BITS
    }

    pub fn code_block_len(&self, rows: usize, guests: usize) -> usize {
        CODE_HEADER + (rows + guests) * (self.code_len() + FACTORS) + guests * ROW
    }

    /// Where a row's int8 record starts. The next row's start is its end.
    pub fn record_start(&self, row: usize) -> u64 {
        row as u64 * (SCALE + Rotation::padded_dim(self.dim) + CRC) as u64
    }
}

pub fn u32s(bytes: &[u8]) -> Vec<u32> {
    bytes.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect()
}

pub fn f32s(bytes: &[u8]) -> Vec<f32> {
    bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
}

/// Maps the factors of one cluster onto u16. The rounding error is hundreds of
/// times smaller than the estimator's own, and it saves 6 bytes per row.
struct FactorScale {
    add_min: f32,
    add_step: f32,
    rescale_step: f32,
    error_step: f32,
}

impl FactorScale {
    fn fit(factors: &[Factors]) -> Self {
        let largest = |f: fn(&Factors) -> f32| factors.iter().map(f).fold(f32::NEG_INFINITY, f32::max);
        let add_min = factors.iter().map(|f| f.add).fold(f32::INFINITY, f32::min);
        Self {
            add_min,
            add_step: (largest(|f| f.add) - add_min) / U16_MAX,
            rescale_step: largest(|f| f.rescale) / U16_MAX,
            error_step: largest(|f| f.error) / U16_MAX,
        }
    }

    fn encode(&self, f: &Factors) -> [u8; FACTORS] {
        // A step of zero means every value is the same, so any level will do.
        let level = |v: f32, step: f32| if step > 0.0 { v / step } else { 0.0 };
        let add = level(f.add - self.add_min, self.add_step).round() as u16;
        let rescale = level(f.rescale, self.rescale_step).round() as u16;
        // Rounded up, so the stored bound is never tighter than the real one.
        let error = level(f.error, self.error_step).ceil() as u16;
        let ([a, b], [c, d], [e, f]) = (add.to_le_bytes(), rescale.to_le_bytes(), error.to_le_bytes());
        [a, b, c, d, e, f]
    }

    #[inline]
    fn decode(&self, &[a, b, c, d, e, f]: &[u8; FACTORS]) -> Factors {
        let value = |low, high, step: f32| f32::from(u16::from_le_bytes([low, high])) * step;
        Factors {
            add: self.add_min + value(a, b, self.add_step),
            rescale: value(c, d, self.rescale_step),
            error: value(e, f, self.error_step),
        }
    }
}

/// `codes` and `factors` hold the cluster's own rows first, then its guests.
pub fn write_code_block(codes: &[u8], factors: &[Factors], guests: &[u32]) -> Vec<u8> {
    let scale = FactorScale::fit(factors);
    let mut out = Vec::with_capacity(CODE_HEADER + codes.len() + factors.len() * FACTORS + guests.len() * ROW);
    for v in [scale.add_min, scale.add_step, scale.rescale_step, scale.error_step] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(codes);
    factors.iter().for_each(|f| out.extend_from_slice(&scale.encode(f)));
    guests.iter().for_each(|row| out.extend_from_slice(&row.to_le_bytes()));
    out
}

/// A checked view of one cluster's codes. Positions count its own rows first, then
/// its guests.
pub struct CodeBlock<'a> {
    scale: FactorScale,
    codes: &'a [u8],
    code_len: usize,
    factors: &'a [[u8; FACTORS]],
    guests: &'a [[u8; ROW]],
}

impl<'a> CodeBlock<'a> {
    pub fn parse(bytes: &'a [u8], shape: &Shape, crc: u32, rows: usize, guests: usize) -> Result<Self> {
        if bytes.len() != shape.code_block_len(rows, guests) || crc32fast::hash(bytes) != crc {
            return Err(corrupt("code block checksum mismatch"));
        }
        let code_len = shape.code_len();
        let (header, body) = bytes.split_at(CODE_HEADER);
        let (codes, body) = body.split_at((rows + guests) * code_len);
        let (factors, guests) = body.split_at((rows + guests) * FACTORS);
        let [add_min, add_step, rescale_step, error_step] = f32s(header)[..] else {
            return Err(corrupt("code block header"));
        };
        let scale = FactorScale { add_min, add_step, rescale_step, error_step };
        let block = Self { scale, codes, code_len, factors: factors.as_chunks().0, guests: guests.as_chunks().0 };
        if block.guests().any(|row| row as usize >= shape.rows) {
            return Err(corrupt("a code belongs to a row that does not exist"));
        }
        Ok(block)
    }

    pub fn guests(&self) -> impl Iterator<Item = u32> + use<'a> {
        self.guests.iter().map(|b| u32::from_le_bytes(*b))
    }

    pub fn guest(&self, i: usize) -> u32 {
        u32::from_le_bytes(self.guests[i])
    }

    /// The codes at the given positions, end to end. `None` means all of them.
    pub fn codes(&self, positions: Option<&[u32]>) -> Cow<'a, [u8]> {
        let code = |i: &u32| &self.codes[*i as usize * self.code_len..(*i as usize + 1) * self.code_len];
        match positions {
            None => Cow::Borrowed(self.codes),
            Some(positions) => Cow::Owned(positions.iter().flat_map(code).copied().collect()),
        }
    }

    #[inline]
    pub fn factors(&self, i: usize) -> Factors {
        self.scale.decode(&self.factors[i])
    }
}

/// Appends the int8 record of one row, given its rotated residual.
pub fn write_record(row: u32, residual: &[f32], out: &mut Vec<u8>) {
    let start = out.len();
    let scale = residual.iter().fold(0.0f32, |m, v| m.max(v.abs())) / 127.0;
    out.extend_from_slice(&scale.to_le_bytes());
    // `as` saturates, and turns the NaN that a zero residual produces into 0.
    out.extend(residual.iter().map(|v| (v / scale).round() as i8 as u8));
    let crc = record_crc(row, &out[start..]);
    out.extend_from_slice(&crc.to_le_bytes());
}

fn record_crc(row: u32, bytes: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&row.to_le_bytes());
    hasher.update(bytes);
    hasher.finalize()
}

/// The rotated query as i16, so rounding it adds far less error than rounding the
/// rows did.
///
/// 127 * 4095 * MAX_DIM is below 2^31, so the integer sum cannot overflow.
pub struct RerankQuery {
    levels: Vec<i16>,
    scale: f32,
}

impl RerankQuery {
    const TOP: f32 = 4095.0;

    pub fn new(query: &[f32]) -> Self {
        let scale = query.iter().fold(0.0f32, |m, v| m.max(v.abs())) / Self::TOP;
        Self { levels: query.iter().map(|v| (v / scale).round() as i16).collect(), scale }
    }

    /// `<residual, query>` from a row's record, after checking it.
    pub fn dot(&self, row: u32, record: &[u8]) -> Result<f32> {
        let Some((body, crc)) = record.split_last_chunk::<CRC>() else {
            return Err(corrupt("int8 record is too short"));
        };
        let Some((scale, values)) = body.split_first_chunk::<SCALE>() else {
            return Err(corrupt("int8 record is too short"));
        };
        if values.len() != self.levels.len() || record_crc(row, body) != u32::from_le_bytes(*crc) {
            return Err(corrupt("int8 record checksum mismatch"));
        }
        Ok(dot_i8(as_i8(values), &self.levels) as f32 * f32::from_le_bytes(*scale) * self.scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn factors() -> impl Strategy<Value = Vec<Factors>> {
        let one = (-2.0f32..2.0, 0.0f32..3.0, 0.0f32..0.5);
        proptest::collection::vec(one.prop_map(|(add, rescale, error)| Factors { add, rescale, error }), 1..40)
    }

    proptest! {
        #[test]
        fn code_blocks_round_trip(factors in factors(), guests in 0usize..40) {
            let guests: Vec<u32> = (0..guests.min(factors.len()) as u32).map(|i| i * 7).collect();
            let rows = factors.len() - guests.len();
            let shape = Shape { dim: 64, rows: 1_000, clusters: 1 };
            let len = shape.code_len();
            let codes: Vec<u8> = (0..factors.len() * len).map(|i| i as u8).collect();
            let bytes = write_code_block(&codes, &factors, &guests);
            let block = CodeBlock::parse(&bytes, &shape, crc32fast::hash(&bytes), rows, guests.len()).unwrap();
            prop_assert_eq!(&block.codes(None)[..], &codes[..]);
            prop_assert_eq!(block.guests().collect::<Vec<_>>(), guests);
            for (i, f) in factors.iter().enumerate() {
                let read = block.factors(i);
                prop_assert_eq!(&block.codes(Some(&[i as u32]))[..], &codes[i * len..(i + 1) * len]);
                prop_assert!((read.add - f.add).abs() < 1e-4);
                prop_assert!((read.rescale - f.rescale).abs() < 1e-4);
                prop_assert!(read.error >= f.error - 1e-6 && read.error < f.error + 1e-4);
            }
        }

        #[test]
        fn record_scores_are_close_to_the_real_dot_product(
            pairs in proptest::collection::vec((-1.0f32..1.0, -1.0f32..1.0), 1..200)
        ) {
            let (row, query): (Vec<f32>, Vec<f32>) = pairs.into_iter().unzip();
            let mut record = Vec::new();
            write_record(3, &row, &mut record);
            let truth: f32 = row.iter().zip(&query).map(|(a, b)| a * b).sum();
            let limit = 0.005 * row.len() as f32 + 1e-3;
            prop_assert!((RerankQuery::new(&query).dot(3, &record).unwrap() - truth).abs() < limit);
        }

        #[test]
        fn headers_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..20)) {
            let _ = Shape::from_bytes(&bytes);
        }
    }

    #[test]
    fn records_have_the_size_the_reader_expects() {
        for dim in [1, 64, 100, 256] {
            let shape = Shape { dim, rows: 9, clusters: 1 };
            let mut record = Vec::new();
            write_record(0, &vec![0.1; Rotation::padded_dim(dim)], &mut record);
            assert_eq!(shape.record_start(5) - shape.record_start(4), record.len() as u64);
        }
    }

    #[test]
    fn a_guest_beyond_the_last_row_is_rejected() {
        let shape = |rows| Shape { dim: 64, rows, clusters: 1 };
        let bytes = write_code_block(&vec![0; 2 * shape(51).code_len()], &[Factors::default(); 2], &[50]);
        let parse = |rows| CodeBlock::parse(&bytes, &shape(rows), crc32fast::hash(&bytes), 1, 1);
        assert!(parse(51).is_ok());
        assert!(matches!(parse(50).err(), Some(Error::Corrupt(_))));
    }

    #[test]
    fn damaged_or_misplaced_records_are_rejected() {
        let mut record = Vec::new();
        write_record(7, &[0.6, 0.8], &mut record);
        let query = RerankQuery::new(&[0.6, 0.8]);
        assert!((query.dot(7, &record).unwrap() - 1.0).abs() < 0.01);
        assert!(matches!(query.dot(8, &record), Err(Error::Corrupt(_))));
        for keep in 0..record.len() {
            assert!(matches!(query.dot(7, &record[..keep]), Err(Error::Corrupt(_))));
        }
    }

    #[test]
    fn a_zero_residual_scores_zero() {
        let mut record = Vec::new();
        write_record(0, &[0.0; 64], &mut record);
        assert_eq!(RerankQuery::new(&[0.125; 64]).dot(0, &record).unwrap(), 0.0);
    }

    #[test]
    fn the_largest_dimension_cannot_overflow_the_integer_sum() {
        assert!(127 * RerankQuery::TOP as i64 * (MAX_DIM as i64) < i64::from(i32::MAX));
    }
}
