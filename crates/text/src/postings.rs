//! One query term's posting list, decoded a block at a time.

use bytes::Bytes;
use coldseek_core::Result;

use crate::{
    bm25::{Points, Scorer},
    codec::{BLOCK, block_len, corrupt, read_block},
    dict::{Dict, Place, TermInfo},
};

/// What every list of one search shares.
pub(crate) struct Segment<'a> {
    pub(crate) dict: &'a Dict,
    /// One length code per row.
    pub(crate) lengths: &'a [u8],
    pub(crate) scorer: Scorer,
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
    blocks: Vec<Block>,
    /// The block `rows` and `tfs` currently hold.
    loaded: Option<usize>,
    rows: [u32; BLOCK],
    tfs: [u32; BLOCK],
    /// Blocks decoded so far, for tests of how much pruning saves.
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
            rows: [0; BLOCK],
            tfs: [0; BLOCK],
            #[cfg(test)]
            decoded: 0,
        };
        match &info.place {
            Place::Inline { row, tf } => {
                (list.rows[0], list.tfs[0]) = (*row, *tf);
                list.set_only_block(segment)?;
            }
            Place::Cold { .. } if df <= BLOCK => {
                if block_len(&list.data, df)? != list.data.len() {
                    return Err(corrupt("posting list has the wrong length"));
                }
                read_block(&list.data, 0, segment.rows(), &mut list.rows[..df], &mut list.tfs[..df])?;
                list.set_only_block(segment)?;
            }
            Place::Cold { first_block, .. } => list.index_blocks(segment, *first_block)?,
        }
        Ok(list)
    }

    /// A list of one block is decoded up front, so its bound can be exact.
    fn set_only_block(&mut self, segment: &Segment) -> Result<()> {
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
            let max_tf = if info.max_tf == u8::MAX { u32::MAX } else { info.max_tf.into() };
            let bound = segment.scorer.points(self.weight, max_tf, info.min_length);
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

    /// Postings in a block. All but the last are full.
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
            self.decoded += 1;
        }
        Ok(())
    }

    /// Rows of the loaded block.
    pub(crate) fn rows(&self) -> &[u32] {
        self.loaded.map_or(&[], |block| &self.rows[..self.count(block)])
    }

    /// Points of the posting at `i` in the loaded block.
    pub(crate) fn points(&self, segment: &Segment, i: usize) -> Points {
        segment.scorer.points(self.weight, self.tfs[i], segment.lengths[self.rows[i] as usize])
    }
}
