//! One query term's posting list, decoded a block at a time.

use bytes::Bytes;
use coldseek_core::Result;

use crate::{
    bm25::{Points, Scorer},
    codec::{BLOCK, block_len, corrupt, read_block},
    dict::{Dict, Place, TermInfo, is_dense},
};

/// What every list of one search shares.
pub(crate) struct Segment<'a> {
    pub(crate) dict: &'a Dict,
    /// One length code per row.
    pub(crate) lengths: &'a [u8],
    /// Scores under the statistics of the whole corpus.
    pub(crate) scorer: Scorer,
    /// Scores under this segment's own, which the block peaks refer to.
    pub(crate) own: Scorer,
}

impl Segment<'_> {
    pub(crate) fn rows(&self) -> u32 {
        self.lengths.len() as u32
    }
}

struct Block {
    last_row: u32,
    offset: u32,
    /// No posting in the block is worth more.
    bound: Points,
}

pub(crate) struct PostingList {
    weight: f64,
    df: usize,
    data: Bytes,
    /// A sparse list is decoded once, as a single block of any size. Otherwise
    /// a block holds `BLOCK` postings and is decoded when needed.
    blocks: Vec<Block>,
    /// The block `rows` and `tfs` currently hold.
    loaded: Option<usize>,
    rows: Vec<u32>,
    tfs: Vec<u32>,
    /// Postings decoded so far, for tests of how much pruning saves.
    #[cfg(test)]
    pub(crate) decoded: usize,
}

impl PostingList {
    /// `data` is the term's checksum-verified posting list, empty if inline.
    pub(crate) fn open(segment: &Segment, info: &TermInfo, weight: f64, data: Bytes) -> Result<Self> {
        let df = info.df as usize;
        let mut list = Self {
            weight,
            df,
            data,
            blocks: vec![],
            loaded: None,
            rows: vec![],
            tfs: vec![],
            #[cfg(test)]
            decoded: 0,
        };
        match &info.place {
            Place::Inline { row, tf } => {
                (list.rows, list.tfs) = (vec![*row], vec![*tf]);
                list.become_one_block(segment)?;
            }
            Place::Cold { .. } if !is_dense(info.df, segment.rows()) => {
                list.decode_all(segment)?;
                list.become_one_block(segment)?;
            }
            Place::Cold { first_block, .. } => {
                (list.rows, list.tfs) = (vec![0; BLOCK], vec![0; BLOCK]);
                list.index_blocks(segment, *first_block)?;
            }
        }
        Ok(list)
    }

    fn decode_all(&mut self, segment: &Segment) -> Result<()> {
        (self.rows, self.tfs) = (vec![0; self.df], vec![0; self.df]);
        let mut data = &self.data[..];
        let mut next = 0;
        for (rows, tfs) in self.rows.chunks_mut(BLOCK).zip(self.tfs.chunks_mut(BLOCK)) {
            read_block(data, next, segment.rows(), rows, tfs)?;
            data = &data[block_len(data, rows.len())?..];
            next = rows[rows.len() - 1] + 1;
        }
        if !data.is_empty() {
            return Err(corrupt("posting list has the wrong length"));
        }
        #[cfg(test)]
        {
            self.decoded += self.df;
        }
        Ok(())
    }

    /// For a list held decoded, whose bound can therefore be exact.
    fn become_one_block(&mut self, segment: &Segment) -> Result<()> {
        let last_row = self.rows[self.df - 1];
        if last_row >= segment.rows() {
            return Err(corrupt("row out of bounds"));
        }
        let bound = (0..self.df).map(|i| self.points(segment, i)).max().unwrap_or_default();
        self.blocks = vec![Block { last_row, offset: 0, bound }];
        self.loaded = Some(0);
        Ok(())
    }

    fn index_blocks(&mut self, segment: &Segment, first_block: u32) -> Result<()> {
        self.blocks.reserve_exact(self.df.div_ceil(BLOCK));
        let mut offset = 0;
        for info in segment.dict.blocks(first_block, self.df as u32)? {
            if self.blocks.last().is_some_and(|b| b.last_row >= info.last_row) || info.last_row >= segment.rows() {
                return Err(corrupt("blocks are out of order"));
            }
            let bound = segment.scorer.bound(self.weight, info.peak, &segment.own);
            let start = u32::try_from(offset).map_err(|_| corrupt("posting list too long"))?;
            self.blocks.push(Block { last_row: info.last_row, offset: start, bound });
            let rest = self.data.get(offset..).ok_or_else(|| corrupt("posting list is cut short"))?;
            offset += block_len(rest, self.count(self.blocks.len() - 1))?;
        }
        if offset != self.data.len() {
            return Err(corrupt("posting list has the wrong length"));
        }
        Ok(())
    }

    /// Whether the whole list is decoded.
    pub(crate) fn is_whole(&self) -> bool {
        self.blocks.len() == 1
    }

    /// Postings in a block of a dense list. All but the last are full.
    fn count(&self, block: usize) -> usize {
        (self.df - block * BLOCK).min(BLOCK)
    }

    pub(crate) fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// The lowest row `block` could contain.
    pub(crate) fn first_row(&self, block: usize) -> u32 {
        block.checked_sub(1).map_or(0, |before| self.blocks[before].last_row + 1)
    }

    pub(crate) fn last_row(&self, block: usize) -> u32 {
        self.blocks[block].last_row
    }

    pub(crate) fn bound(&self, block: usize) -> Points {
        self.blocks[block].bound
    }

    /// The only block that could contain `row`, if any.
    pub(crate) fn block_of(&self, row: u32) -> Option<usize> {
        if let Some(block) = self.loaded
            && (self.first_row(block)..=self.last_row(block)).contains(&row)
        {
            return Some(block);
        }
        let block = self.blocks.partition_point(|b| b.last_row < row);
        (block < self.blocks.len()).then_some(block)
    }

    pub(crate) fn is_loaded(&self, block: usize) -> bool {
        self.loaded == Some(block)
    }

    pub(crate) fn load(&mut self, block: usize) -> Result<()> {
        if self.is_loaded(block) {
            return Ok(());
        }
        let count = self.count(block);
        let (next, limit) = (self.first_row(block), self.last_row(block) + 1);
        self.loaded = None;
        let data = &self.data[self.blocks[block].offset as usize..];
        read_block(data, next, limit, &mut self.rows[..count], &mut self.tfs[..count])?;
        self.loaded = Some(block);
        #[cfg(test)]
        {
            self.decoded += count;
        }
        Ok(())
    }

    /// Rows of the loaded block.
    pub(crate) fn rows(&self) -> &[u32] {
        match self.loaded {
            Some(_) if self.is_whole() => &self.rows,
            Some(block) => &self.rows[..self.count(block)],
            None => &[],
        }
    }

    /// Points of the posting at `i` in the loaded block.
    pub(crate) fn points(&self, segment: &Segment, i: usize) -> Points {
        segment.scorer.points(self.weight, self.tfs[i], segment.lengths[self.rows[i] as usize])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bm25::Peak,
        codec::put_block,
        dict::{BlockInfo, DictWriter},
    };
    use proptest::prelude::*;

    const ROWS: u32 = 3000;

    proptest! {
        /// The checksum is not consulted here, so only the structural checks
        /// stand between damaged bytes and a panic.
        #[test]
        fn damaged_postings_never_panic(
            df in prop_oneof![Just(100u32), Just(1000u32)], at in any::<prop::sample::Index>(), value in any::<u8>(),
            cut in 0usize..3,
        ) {
            let rows: Vec<u32> = (0..df).map(|i| i * 2).collect();
            let (mut data, mut blocks, mut next) = (Vec::new(), Vec::new(), 0);
            for block in rows.chunks(BLOCK) {
                put_block(&mut data, next, block, &vec![2; block.len()]);
                next = block[block.len() - 1] + 1;
                blocks.push(BlockInfo { last_row: next - 1, peak: Peak(u16::MAX) });
            }
            let mut writer = DictWriter::new(ROWS);
            writer.add_cold("t", df, &data, &blocks).unwrap();
            let s = writer.finish();
            let dict = Dict::open(s.index.into(), s.pages.into(), s.blocks.into(), ROWS, data.len() as u64).unwrap();
            let info = dict.find("t").unwrap().unwrap();
            let lengths = [9; ROWS as usize];
            let scorer = || Scorer::new(1, 9);
            let segment = Segment { dict: &dict, lengths: &lengths, scorer: scorer(), own: scorer() };

            let at = at.index(data.len());
            data[at] = value;
            data.truncate(data.len() - cut);
            if let Ok(mut list) = PostingList::open(&segment, &info, 1.0, data.into()) {
                for block in 0..list.block_count() {
                    if list.load(block).is_ok() {
                        prop_assert!(list.rows().iter().all(|row| *row < ROWS));
                    }
                }
            }
        }
    }
}
