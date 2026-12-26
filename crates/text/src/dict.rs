//! The term dictionary: which terms exist, how common they are and where their
//! postings lie. It stays in memory, so it is built to be small.
//!
//! Terms are sorted and grouped in pages of 16. Within a page each term stores
//! only what differs from the one before it, and postings are laid out in term
//! order, so a page needs one offset and each term just a length.
//!
//! ```text
//! page index: page * { offset:u32 }
//! page:       first_byte:varint first_block:varint, 16 * entry
//! entry:      shared:u8 rest:u8 bytes.. df:varint place
//! place:      row:varint tf:varint         when df = 1, so half the terms need no read
//!             len:varint crc:u32           otherwise
//! block info: { last_row:u32 peak:u16 } per 128 postings, for dense lists
//! ```
//!
//! One checksum covers a term's whole posting list, because a search always
//! reads the list whole.

use std::{cmp::Ordering, ops::Range};

use bytes::Bytes;
use coldseek_core::{Error, Result};

use crate::{
    bm25::Peak,
    codec::{BLOCK, Reader, corrupt, put_varint},
};

const PAGE: usize = 16;
const BLOCK_INFO: usize = 6;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Place {
    /// The only posting, stored in the dictionary itself.
    Inline { row: u32, tf: u32 },
    /// Bytes of the postings section, and the first entry in the block info
    /// (meaningful only for dense lists).
    Cold { bytes: Range<u64>, crc: u32, first_block: u32 },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TermInfo {
    pub(crate) df: u32,
    pub(crate) place: Place,
}

/// Where a block of postings ends, and the best score in it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BlockInfo {
    pub(crate) last_row: u32,
    pub(crate) peak: Peak,
}

/// A list is dense if its blocks span fewer rows than this on average. A sparse
/// one is quicker to decode whole than to skip through, and has no block info.
const DENSE_SPAN: u32 = 4096;

pub(crate) fn is_dense(df: u32, docs: u32) -> bool {
    df.div_ceil(BLOCK as u32) > docs.div_ceil(DENSE_SPAN)
}

pub(crate) struct DictWriter {
    docs: u32,
    index: Vec<u8>,
    pages: Vec<u8>,
    blocks: Vec<u8>,
    previous: Vec<u8>,
    terms: usize,
    /// End of the postings written so far.
    cold: u64,
}

pub(crate) struct DictSections {
    pub(crate) index: Vec<u8>,
    pub(crate) pages: Vec<u8>,
    pub(crate) blocks: Vec<u8>,
}

impl DictWriter {
    pub(crate) fn new(docs: u32) -> Self {
        Self { docs, index: vec![], pages: vec![], blocks: vec![], previous: vec![], terms: 0, cold: 0 }
    }

    /// `term` must sort after every earlier one.
    fn start_entry(&mut self, term: &str, df: u32) -> Result<()> {
        if self.terms.is_multiple_of(PAGE) {
            let offset = u32::try_from(self.pages.len()).map_err(|_| Error::invalid("dictionary exceeds 4 GB"))?;
            self.index.extend_from_slice(&offset.to_le_bytes());
            put_varint(&mut self.pages, self.cold);
            put_varint(&mut self.pages, (self.blocks.len() / BLOCK_INFO) as u64);
            self.previous.clear();
        }
        let shared = self.previous.iter().zip(term.as_bytes()).take_while(|(a, b)| a == b).count();
        let rest = &term.as_bytes()[shared..];
        self.pages.extend_from_slice(&[shared as u8, rest.len() as u8]);
        self.pages.extend_from_slice(rest);
        put_varint(&mut self.pages, u64::from(df));
        self.previous.clear();
        self.previous.extend_from_slice(term.as_bytes());
        self.terms += 1;
        Ok(())
    }

    pub(crate) fn add_inline(&mut self, term: &str, row: u32, tf: u32) -> Result<()> {
        self.start_entry(term, 1)?;
        put_varint(&mut self.pages, u64::from(row));
        put_varint(&mut self.pages, u64::from(tf));
        Ok(())
    }

    /// `postings` must be appended to the postings section right after those of
    /// the previous term.
    pub(crate) fn add_cold(&mut self, term: &str, df: u32, postings: &[u8], blocks: &[BlockInfo]) -> Result<()> {
        self.start_entry(term, df)?;
        put_varint(&mut self.pages, postings.len() as u64);
        self.pages.extend_from_slice(&crc32fast::hash(postings).to_le_bytes());
        self.cold += postings.len() as u64;
        if is_dense(df, self.docs) {
            for block in blocks {
                self.blocks.extend_from_slice(&block.last_row.to_le_bytes());
                self.blocks.extend_from_slice(&block.peak.0.to_le_bytes());
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> DictSections {
        DictSections { index: self.index, pages: self.pages, blocks: self.blocks }
    }
}

pub(crate) struct Dict {
    docs: u32,
    index: Bytes,
    pages: Bytes,
    blocks: Bytes,
}

/// Running position while walking a page.
struct PageWalk<'a> {
    docs: u32,
    reader: Reader<'a>,
    cold: u64,
    block: u32,
    term: Vec<u8>,
}

impl PageWalk<'_> {
    /// Reads the next entry. Its term is left in `self.term`.
    fn next(&mut self) -> Result<TermInfo> {
        let [shared, rest] = self.reader.array()?;
        if usize::from(shared) > self.term.len() {
            return Err(corrupt("term prefix is longer than the term before"));
        }
        self.term.truncate(shared.into());
        self.term.extend_from_slice(self.reader.take(rest.into())?);
        let df = self.reader.varint32()?;
        let place = match df {
            0 => return Err(corrupt("term without postings")),
            1 => Place::Inline { row: self.reader.varint32()?, tf: self.reader.varint32()? },
            _ => self.cold_place(df)?,
        };
        Ok(TermInfo { df, place })
    }

    fn cold_place(&mut self, df: u32) -> Result<Place> {
        let len = self.reader.varint()?;
        let crc = self.reader.u32()?;
        let (start, first_block) = (self.cold, self.block);
        self.cold = start.checked_add(len).ok_or_else(|| corrupt("posting offset overflow"))?;
        if is_dense(df, self.docs) {
            let blocks = df.div_ceil(BLOCK as u32);
            self.block = first_block.checked_add(blocks).ok_or_else(|| corrupt("block offset overflow"))?;
        }
        Ok(Place::Cold { bytes: start..self.cold, crc, first_block })
    }
}

impl Dict {
    /// Walks every entry once, so that later lookups cannot fail.
    pub(crate) fn open(index: Bytes, pages: Bytes, blocks: Bytes, docs: u32, cold_len: u64) -> Result<Self> {
        let dict = Self { docs, index, pages, blocks };
        if !dict.index.len().is_multiple_of(4) || !dict.blocks.len().is_multiple_of(BLOCK_INFO) {
            return Err(corrupt("dictionary section has a partial entry"));
        }
        let mut previous = Vec::new();
        let mut end = (0u64, 0u32);
        for page in 0..dict.page_count() {
            let mut walk = dict.page(page)?;
            if (walk.cold, walk.block) != end {
                return Err(corrupt("dictionary page does not continue the one before"));
            }
            for slot in 0..PAGE {
                if walk.reader.remaining() == 0 && slot > 0 && page + 1 == dict.page_count() {
                    break;
                }
                let info = walk.next()?;
                if (page, slot) != (0, 0) && walk.term <= previous {
                    return Err(corrupt("dictionary is not sorted"));
                }
                if info.df > docs || matches!(info.place, Place::Inline { row, tf } if row >= docs || tf == 0) {
                    return Err(corrupt("impossible posting count"));
                }
                previous.clone_from(&walk.term);
            }
            if walk.reader.remaining() != 0 {
                return Err(corrupt("dictionary page has trailing bytes"));
            }
            end = (walk.cold, walk.block);
        }
        if end != (cold_len, (dict.blocks.len() / BLOCK_INFO) as u32) {
            return Err(corrupt("dictionary does not match its postings"));
        }
        Ok(dict)
    }

    fn page_count(&self) -> usize {
        self.index.len() / 4
    }

    fn page_offset(&self, page: usize) -> Result<usize> {
        Ok(Reader::at(&self.index, page * 4)?.u32()? as usize)
    }

    fn page(&self, page: usize) -> Result<PageWalk<'_>> {
        let start = self.page_offset(page)?;
        let end = if page + 1 < self.page_count() { self.page_offset(page + 1)? } else { self.pages.len() };
        let bytes = self.pages.get(start..end).ok_or_else(|| corrupt("dictionary page out of bounds"))?;
        let mut reader = Reader::new(bytes);
        let (cold, block) = (reader.varint()?, reader.varint32()?);
        Ok(PageWalk { docs: self.docs, reader, cold, block, term: Vec::new() })
    }

    pub(crate) fn find(&self, term: &str) -> Result<Option<TermInfo>> {
        let term = term.as_bytes();
        // The last page whose first term is not after the one wanted.
        let (mut low, mut high) = (0, self.page_count());
        while low < high {
            let middle = low.midpoint(high);
            let mut walk = self.page(middle)?;
            walk.next()?;
            if walk.term.as_slice() <= term { low = middle + 1 } else { high = middle }
        }
        let Some(page) = low.checked_sub(1) else { return Ok(None) };
        let mut walk = self.page(page)?;
        while walk.reader.remaining() > 0 {
            let info = walk.next()?;
            match walk.term.as_slice().cmp(term) {
                Ordering::Less => {}
                Ordering::Equal => return Ok(Some(info)),
                Ordering::Greater => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Block summaries of a list with `df` postings, starting at `first_block`.
    pub(crate) fn blocks(&self, first_block: u32, df: u32) -> Result<impl Iterator<Item = BlockInfo> + '_> {
        let start = first_block as usize * BLOCK_INFO;
        let len = (df as usize).div_ceil(BLOCK) * BLOCK_INFO;
        let bytes = self.blocks.get(start..start + len).ok_or_else(|| corrupt("block info out of bounds"))?;
        Ok(bytes.as_chunks::<BLOCK_INFO>().0.iter().map(|b| BlockInfo {
            last_row: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            peak: Peak(u16::from_le_bytes([b[4], b[5]])),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sample(terms: &[String]) -> (DictSections, u64) {
        let mut writer = DictWriter::new(1000);
        let blocks = [BlockInfo { last_row: 9, peak: Peak(7) }; 2];
        let mut cold = 0;
        for (i, term) in terms.iter().enumerate() {
            match i % 3 {
                0 => writer.add_inline(term, i as u32, 2).unwrap(),
                1 => writer.add_cold(term, 5, b"postings", &[]).unwrap(),
                _ => writer.add_cold(term, 200, b"longer postings", &blocks).unwrap(),
            }
            cold += [0, 8, 15][i % 3];
        }
        (writer.finish(), cold)
    }

    fn open(s: DictSections, cold: u64) -> Result<Dict> {
        Dict::open(s.index.into(), s.pages.into(), s.blocks.into(), 1000, cold)
    }

    proptest! {
        #[test]
        fn every_term_is_found_and_no_other(
            terms in proptest::collection::btree_set("[a-c]{1,5}", 0..120), other in "[a-d]{0,6}",
        ) {
            let terms: Vec<String> = terms.into_iter().collect();
            let (sections, cold) = sample(&terms);
            let dict = open(sections, cold).unwrap();
            for (i, term) in terms.iter().enumerate() {
                let info = dict.find(term).unwrap().unwrap();
                prop_assert_eq!(info.df, [1, 5, 200][i % 3]);
                if let Place::Cold { bytes, first_block, .. } = &info.place {
                    prop_assert_eq!(bytes.start, (i / 3 * 23 + if i % 3 == 2 { 8 } else { 0 }) as u64);
                    if info.df == 200 {
                        prop_assert_eq!(*first_block as usize, i / 3 * 2);
                        prop_assert_eq!(dict.blocks(*first_block, 200).unwrap().count(), 2);
                    }
                }
            }
            prop_assert_eq!(dict.find(&other).unwrap().is_some(), terms.contains(&other));
        }

        /// The checksum is intact here, so only the structural checks can object.
        #[test]
        fn a_malformed_dictionary_never_panics(
            count in 0usize..60, section in 0usize..3, at in any::<prop::sample::Index>(), value in any::<u8>(),
            query in "t[0-9]{0,2}",
        ) {
            let terms: Vec<String> = (0..count).map(|i| format!("t{i:03}")).collect();
            let (mut sections, cold) = sample(&terms);
            let target = match section {
                0 => &mut sections.index,
                1 => &mut sections.pages,
                _ => &mut sections.blocks,
            };
            if !target.is_empty() {
                let at = at.index(target.len());
                target[at] = value;
            }
            if let Ok(dict) = open(sections, cold) {
                prop_assert!(dict.find(&query).is_ok(), "open must reject what find cannot read");
            }
        }
    }
}
