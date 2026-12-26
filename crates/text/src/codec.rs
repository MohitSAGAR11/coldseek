//! Varints, bit packing and bounds-checked reading. Checksums catch damage in
//! storage. The checks here make sure that even bytes with a valid checksum
//! lead to an error rather than a panic.

use coldseek_core::{Error, Result};

/// Values packed together, and postings per block.
pub(crate) const BLOCK: usize = 128;
const MAX_BITS: u8 = 32;

pub(crate) fn corrupt(what: &str) -> Error {
    Error::corrupt(format!("text: {what}"))
}

pub(crate) fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }
    /// Starts at `at`, which may come from the file.
    pub(crate) fn at(bytes: &'a [u8], at: usize) -> Result<Self> {
        bytes.get(at..).map(Self::new).ok_or_else(|| corrupt("offset out of bounds"))
    }
    pub(crate) fn remaining(&self) -> usize {
        self.rest.len()
    }
    pub(crate) fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(len).ok_or_else(|| corrupt("unexpected end"))?;
        self.rest = tail;
        Ok(head)
    }
    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }
    pub(crate) fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    pub(crate) fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    pub(crate) fn varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(corrupt("varint too long"))
    }
    pub(crate) fn varint32(&mut self) -> Result<u32> {
        u32::try_from(self.varint()?).map_err(|_| corrupt("number too large"))
    }
}

fn bits_for(values: &[u32]) -> u8 {
    (32 - values.iter().fold(0, |all, v| all | v).leading_zeros()) as u8
}

fn packed_len(count: usize, bits: u8) -> usize {
    (count * usize::from(bits)).div_ceil(8)
}

fn pack(out: &mut Vec<u8>, values: &[u32], bits: u8) {
    let (mut pending, mut filled) = (0u64, 0u32);
    for value in values {
        pending |= u64::from(*value) << filled;
        filled += u32::from(bits);
        while filled >= 8 {
            out.push(pending as u8);
            pending >>= 8;
            filled -= 8;
        }
    }
    if filled > 0 {
        out.push(pending as u8);
    }
}

/// `data` holds exactly the packed values, and there are at most `BLOCK`.
fn unpack(data: &[u8], bits: u8, out: &mut [u32]) {
    // Padding lets every value be read as eight bytes, without a special end.
    let mut padded = [0u8; BLOCK * 4 + 8];
    padded[..data.len()].copy_from_slice(data);
    let mask = (1u64 << bits) - 1;
    for (i, value) in out.iter_mut().enumerate() {
        let bit = i * usize::from(bits);
        let mut word = [0; 8];
        word.copy_from_slice(&padded[bit / 8..bit / 8 + 8]);
        *value = ((u64::from_le_bytes(word) >> (bit % 8)) & mask) as u32;
    }
}

/// Bytes of the block at the start of `data`, from its two width bytes.
pub(crate) fn block_len(data: &[u8], count: usize) -> Result<usize> {
    let [row_bits, tf_bits] = Reader::new(data).array()?;
    if row_bits > MAX_BITS || tf_bits > MAX_BITS {
        return Err(corrupt("impossible bit width"));
    }
    Ok(2 + packed_len(count, row_bits) + packed_len(count, tf_bits))
}

/// Writes `row_bits:u8 tf_bits:u8 gaps.. (tf - 1)..`. A gap counts the rows
/// skipped since `next`, the lowest row this block could start with.
pub(crate) fn put_block(out: &mut Vec<u8>, mut next: u32, rows: &[u32], tfs: &[u32]) {
    let mut gaps = [0u32; BLOCK];
    let mut extra = [0u32; BLOCK];
    let count = rows.len();
    for (i, (row, tf)) in rows.iter().zip(tfs).enumerate() {
        gaps[i] = row - next;
        extra[i] = tf - 1;
        next = row + 1;
    }
    let (row_bits, tf_bits) = (bits_for(&gaps[..count]), bits_for(&extra[..count]));
    out.extend_from_slice(&[row_bits, tf_bits]);
    pack(out, &gaps[..count], row_bits);
    pack(out, &extra[..count], tf_bits);
}

/// Fills `rows` and `tfs`, which are both as long as the block. Every row is
/// checked to be below `limit`.
pub(crate) fn read_block(data: &[u8], next: u32, limit: u32, rows: &mut [u32], tfs: &mut [u32]) -> Result<()> {
    let count = rows.len();
    if data.len() < block_len(data, count)? {
        return Err(corrupt("block is cut short"));
    }
    let mut reader = Reader::new(data);
    let [row_bits, tf_bits] = reader.array()?;
    unpack(reader.take(packed_len(count, row_bits))?, row_bits, rows);
    unpack(reader.take(packed_len(count, tf_bits))?, tf_bits, tfs);
    let mut next = u64::from(next);
    for (row, tf) in rows.iter_mut().zip(tfs) {
        next += u64::from(*row);
        if next >= u64::from(limit) {
            return Err(corrupt("row out of bounds"));
        }
        *row = next as u32;
        *tf = tf.saturating_add(1);
        next += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn varints_round_trip_at_the_edges() {
        for value in [0, 1, 127, 128, 16_383, 16_384, u64::from(u32::MAX), u64::MAX] {
            let mut out = Vec::new();
            put_varint(&mut out, value);
            assert_eq!(Reader::new(&out).varint().unwrap(), value);
        }
        assert!(Reader::new(&[0xff; 11]).varint().is_err());
        assert!(Reader::new(&[0x80]).varint().is_err());
    }

    proptest! {
        #[test]
        fn blocks_round_trip(
            gaps in proptest::collection::vec(prop_oneof![0u32..4, 0u32..30_000_000], 1..=BLOCK),
            tfs in proptest::collection::vec(prop_oneof![1u32..4, 1u32..=u32::MAX], BLOCK),
            next in 0u32..100,
        ) {
            let rows: Vec<u32> = gaps.iter().scan(next, |at, gap| {
                let row = *at + gap;
                *at = row + 1;
                Some(row)
            }).collect();
            let tfs = &tfs[..rows.len()];
            let mut out = Vec::new();
            put_block(&mut out, next, &rows, tfs);
            prop_assert_eq!(block_len(&out, rows.len()).unwrap(), out.len());
            let (mut got_rows, mut got_tfs) = (vec![0; rows.len()], vec![0; rows.len()]);
            read_block(&out, next, u32::MAX, &mut got_rows, &mut got_tfs).unwrap();
            prop_assert_eq!(&got_rows, &rows);
            prop_assert_eq!(&got_tfs, tfs);
            let last = rows[rows.len() - 1];
            prop_assert!(read_block(&out, next, last, &mut got_rows, &mut got_tfs).is_err());
        }

        #[test]
        fn garbage_blocks_never_panic(
            data in proptest::collection::vec(any::<u8>(), 0..1100),
            count in 1..=BLOCK, next in any::<u32>(), limit in any::<u32>(),
        ) {
            let (mut rows, mut tfs) = (vec![0; count], vec![0; count]);
            if read_block(&data, next, limit, &mut rows, &mut tfs).is_ok() {
                prop_assert!(rows.iter().all(|row| *row < limit));
            }
        }
    }
}
