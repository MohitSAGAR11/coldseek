//! The readable side of a text file: what is kept in memory, and one search.

use std::ops::Range;

use bytes::Bytes;
use coldseek_core::{BlobReader, FileRef, HotRegion, Result, ScoredRow, container::kind};
use roaring::RoaringBitmap;

use crate::{
    CorpusStats,
    bm25::{Scorer, plan_query},
    build::FORMAT,
    codec::{Reader, corrupt},
    dict::{Dict, Place, TermInfo},
    postings::{PostingList, Segment},
    top_k::top_k,
};

/// Section tags in the container.
pub(crate) mod section {
    /// format:varint docs:varint tokens:varint
    pub(crate) const META: u32 = 1;
    /// One length code per row.
    pub(crate) const LENGTHS: u32 = 2;
    pub(crate) const PAGE_INDEX: u32 = 3;
    pub(crate) const PAGES: u32 = 4;
    pub(crate) const BLOCKS: u32 = 5;
    /// Cold. Posting lists in term order.
    pub(crate) const POSTINGS: u32 = 6;
}

/// The in-memory part of the index: the term dictionary and document lengths.
pub struct TextIndex {
    key: String,
    tokens: u64,
    lengths: Bytes,
    dict: Dict,
    postings: Range<u64>,
    hot_len: usize,
}

impl TextIndex {
    pub async fn open(reader: &dyn BlobReader, file: &FileRef) -> Result<Self> {
        let hot = HotRegion::parse(kind::TEXT, reader.read_range(&file.key, 0..file.hot_len).await?)?;
        let meta = hot.section(section::META)?;
        let mut meta = Reader::new(&meta);
        if meta.varint()? != FORMAT {
            return Err(corrupt("index was built by another version"));
        }
        let (docs, tokens) = (meta.varint32()?, meta.varint()?);
        let lengths = hot.section(section::LENGTHS)?;
        let postings = hot.cold_range(section::POSTINGS)?;
        if lengths.len() != docs as usize || postings.start < file.hot_len || postings.end != file.len {
            return Err(corrupt("sections do not fit the file"));
        }
        let dict = Dict::open(
            hot.section(section::PAGE_INDEX)?,
            hot.section(section::PAGES)?,
            hot.section(section::BLOCKS)?,
            docs,
            postings.end - postings.start,
        )?;
        Ok(Self { key: file.key.clone(), tokens, lengths, dict, postings, hot_len: file.hot_len as usize })
    }

    /// Everything this index keeps allocated, document lengths included. The
    /// sections are views into one buffer, the hot region as it was read.
    pub fn memory_bytes(&self) -> usize {
        size_of::<Self>() + self.key.capacity() + self.hot_len
    }

    /// Served from the dictionary, without I/O. Terms that occur nowhere are
    /// left out.
    pub fn stats(&self, terms: &[String]) -> CorpusStats {
        // `Dict::open` has read every entry, so `find` cannot fail here.
        let frequency = |term: &String| Some((term.clone(), u64::from(self.dict.find(term).ok()??.df)));
        CorpusStats {
            docs: self.lengths.len() as u64,
            tokens: self.tokens,
            doc_freq: terms.iter().filter_map(frequency).collect(),
        }
    }

    /// Best first. At most one `read_ranges` call, for all query terms together,
    /// and none when nothing can match.
    ///
    /// `stats` must cover this segment, as the sum over all segments does. Terms
    /// it lacks are ignored, and only the `MAX_QUERY_TERMS` rarest are used.
    pub async fn search(
        &self,
        reader: &dyn BlobReader,
        terms: &[String],
        stats: &CorpusStats,
        k: usize,
        allow: Option<&RoaringBitmap>,
    ) -> Result<Vec<ScoredRow>> {
        if k == 0 || allow.is_some_and(RoaringBitmap::is_empty) {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for planned in plan_query(terms, stats) {
            if let Some(info) = self.dict.find(planned.term)? {
                found.push((planned.weight, info));
            }
        }
        let data = self.fetch(reader, found.iter().map(|(_, info)| info)).await?;
        let segment = Segment {
            dict: &self.dict,
            lengths: &self.lengths,
            scorer: Scorer::new(stats.docs, stats.tokens),
            own: Scorer::new(self.lengths.len() as u64, self.tokens),
        };
        let mut lists = found
            .iter()
            .zip(data)
            .map(|((weight, info), data)| PostingList::open(&segment, info, *weight, data))
            .collect::<Result<Vec<_>>>()?;
        top_k(&segment, &mut lists, k, allow)
    }

    /// The posting list of each term, verified. Empty for inline postings.
    async fn fetch(&self, reader: &dyn BlobReader, terms: impl Iterator<Item = &TermInfo>) -> Result<Vec<Bytes>> {
        let mut out = Vec::new();
        let mut wanted = Vec::new();
        for (slot, info) in terms.enumerate() {
            out.push(Bytes::new());
            if let Place::Cold { bytes, crc, .. } = &info.place {
                wanted.push((slot, self.postings.start + bytes.start..self.postings.start + bytes.end, *crc));
            }
        }
        if wanted.is_empty() {
            return Ok(out);
        }
        let ranges: Vec<_> = wanted.iter().map(|(_, range, _)| range.clone()).collect();
        let read = reader.read_ranges(&self.key, &ranges).await?;
        if read.len() != ranges.len() {
            return Err(corrupt("reader returned the wrong number of ranges"));
        }
        for ((slot, range, crc), data) in wanted.into_iter().zip(read) {
            if data.len() as u64 != range.end - range.start || crc32fast::hash(&data) != crc {
                return Err(corrupt("posting list checksum mismatch"));
            }
            out[slot] = data;
        }
        Ok(out)
    }
}
