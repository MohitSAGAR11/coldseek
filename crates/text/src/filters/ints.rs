//! Integer attributes as a bit-sliced index (O'Neil and Quass, 1997).
//!
//! Each distinct value gets a rank in sorted order, and there is one bitmap per
//! bit of the rank. A range then takes a few bitmap operations per bit, so 20
//! bits cover a million distinct timestamps, where one bitmap per value would
//! mean combining up to a million of them.
//!
//! ```text
//! count:varint, count * value:i64, (1 + bits) * { len:varint rows }
//! ```
//!
//! The first bitmap holds the rows that have an integer at all, the rest the
//! bits of the rank, lowest first.

use std::ops::Range;

use bytes::Bytes;
use coldseek_core::Result;
use roaring::RoaringBitmap;

use super::rows::{put_rows, read_rows};
use crate::codec::{Reader, corrupt, put_varint};

fn rank_bits(distinct: usize) -> u32 {
    usize::BITS - distinct.saturating_sub(1).leading_zeros()
}

/// `values` holds `(row, value)` with ascending rows.
pub(super) fn put_ints(out: &mut Vec<u8>, values: &[(u32, i64)]) {
    let mut distinct: Vec<i64> = values.iter().map(|(_, value)| *value).collect();
    distinct.sort_unstable();
    distinct.dedup();
    put_varint(out, distinct.len() as u64);
    out.extend(distinct.iter().flat_map(|value| value.to_le_bytes()));

    let mut slices = vec![Vec::new(); 1 + rank_bits(distinct.len()) as usize];
    for (row, value) in values {
        let rank = distinct.partition_point(|v| v < value);
        slices[0].push(*row);
        for (bit, slice) in slices[1..].iter_mut().enumerate() {
            if rank >> bit & 1 == 1 {
                slice.push(*row);
            }
        }
    }
    for rows in slices {
        let mut encoded = Vec::new();
        put_rows(&mut encoded, &rows);
        put_varint(out, encoded.len() as u64);
        out.extend_from_slice(&encoded);
    }
}

pub(super) struct Ints {
    values: Bytes,
    present: RoaringBitmap,
    bits: Vec<RoaringBitmap>,
}

impl Ints {
    /// Takes an integer index off the front of `data`.
    pub(super) fn open(data: &mut Bytes, row_limit: u32) -> Result<Self> {
        let mut reader = Reader::new(data);
        let count = reader.varint32()? as usize;
        let start = data.len() - reader.remaining();
        let len = reader.take(count * 8)?.len();
        let mut bitmap = || {
            let len = reader.varint32()? as usize;
            read_rows(reader.take(len)?, row_limit)
        };
        let present = bitmap()?;
        let bits = (0..rank_bits(count)).map(|_| bitmap()).collect::<Result<_>>()?;
        let end = data.len() - reader.remaining();
        let ints = Self { values: data.slice(start..start + len), present, bits };
        if (1..count).any(|i| ints.value(i - 1) >= ints.value(i)) {
            return Err(corrupt("integer values are not sorted"));
        }
        *data = data.slice(end..);
        Ok(ints)
    }

    /// Memory beyond the file itself. Stored and live bitmaps have the same
    /// layout, apart from a small header per 65,536 rows.
    pub(super) fn heap_bytes(&self) -> usize {
        self.bits.iter().chain([&self.present]).map(|b| size_of::<RoaringBitmap>() + b.serialized_size()).sum()
    }

    fn count(&self) -> usize {
        self.values.len() / 8
    }

    fn value(&self, rank: usize) -> i64 {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&self.values[rank * 8..rank * 8 + 8]);
        i64::from_le_bytes(bytes)
    }

    /// How many values, from the lowest, satisfy `before`.
    fn rank(&self, before: impl Fn(i64) -> bool) -> usize {
        let (mut low, mut high) = (0, self.count());
        while low < high {
            let middle = low.midpoint(high);
            if before(self.value(middle)) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// Rows whose value lies in the inclusive range.
    pub(super) fn range(&self, gte: Option<i64>, lte: Option<i64>) -> RoaringBitmap {
        let start = gte.map_or(0, |gte| self.rank(|v| v < gte));
        let end = lte.map_or(self.count(), |lte| self.rank(|v| v <= lte));
        self.ranks(start..end)
    }

    /// Rows whose value is any of `values`. Neighbouring values are looked up
    /// as one range, so a run of years costs about the same as one year.
    pub(super) fn any_of(&self, values: impl Iterator<Item = i64>) -> RoaringBitmap {
        let exact = |value| {
            let rank = self.rank(|v| v < value);
            (rank < self.count() && self.value(rank) == value).then_some(rank)
        };
        let mut ranks: Vec<usize> = values.filter_map(exact).collect();
        ranks.sort_unstable();
        ranks.dedup();
        let runs = ranks.chunk_by(|a, b| a + 1 == *b).map(|run| run[0]..run[0] + run.len());
        runs.fold(RoaringBitmap::new(), |all, run| all | self.ranks(run))
    }

    fn ranks(&self, ranks: Range<usize>) -> RoaringBitmap {
        if ranks.is_empty() {
            RoaringBitmap::new()
        } else if ranks.len() == 1 {
            self.exactly(ranks.start)
        } else {
            self.below(ranks.end) - self.below(ranks.start)
        }
    }

    fn exactly(&self, rank: usize) -> RoaringBitmap {
        let bits = self.bits.iter().enumerate();
        bits.fold(
            self.present.clone(),
            |rows, (bit, slice)| {
                if rank >> bit & 1 == 1 { rows & slice } else { rows - slice }
            },
        )
    }

    /// Rows ranked below `rank`, comparing bit by bit from the highest.
    fn below(&self, rank: usize) -> RoaringBitmap {
        if rank == 0 {
            return RoaringBitmap::new();
        }
        if rank >= self.count() {
            return self.present.clone();
        }
        let mut less = RoaringBitmap::new();
        let mut equal = self.present.clone();
        for (bit, slice) in self.bits.iter().enumerate().rev() {
            if rank >> bit & 1 == 1 {
                less |= &equal - slice;
                equal &= slice;
            } else {
                equal -= slice;
            }
        }
        less
    }
}
