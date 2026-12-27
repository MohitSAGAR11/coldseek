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
    titles::Titles,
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
    pub(crate) const TITLE_BUCKETS: u32 = 7;
    pub(crate) const TITLES: u32 = 8;
}

/// What one search found, best first in both lists.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TextHits {
    /// By BM25 alone.
    pub ranked: Vec<ScoredRow>,
    /// The documents whose title is the query, or most of it, with the same
    /// scores. They may be in `ranked` as well. See `titles_first`.
    pub titled: Vec<ScoredRow>,
}

/// The in-memory part of the index: the term dictionary, document lengths and titles.
pub struct TextIndex {
    key: String,
    tokens: u64,
    lengths: Bytes,
    dict: Dict,
    titles: Titles,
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
        let titles = Titles::open(hot.section(section::TITLE_BUCKETS)?, hot.section(section::TITLES)?, docs)?;
        Ok(Self { key: file.key.clone(), tokens, lengths, dict, titles, postings, hot_len: file.hot_len as usize })
    }

    /// Everything this index keeps allocated, document lengths included. The
    /// sections are views into one buffer, the hot region as it was read.
    pub fn memory_bytes(&self) -> usize {
        size_of::<Self>() + self.key.capacity() + self.hot_len
    }

    /// Served from the dictionary, without I/O. Terms that occur nowhere are
    /// left out.
    pub fn stats(&self, terms: &[String]) -> CorpusStats {
        // Both tables were read in full when opened, so lookups cannot fail here.
        let frequency = |term: &String| Some((term.clone(), u64::from(self.dict.find(term).ok()??.df)));
        CorpusStats {
            docs: self.lengths.len() as u64,
            tokens: self.tokens,
            doc_freq: terms.iter().filter_map(frequency).collect(),
            title_terms: self.titles.longest(terms).unwrap_or_default(),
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
    ) -> Result<TextHits> {
        if k == 0 || allow.is_some_and(RoaringBitmap::is_empty) {
            return Ok(TextHits::default());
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
        let ranked = top_k(&segment, &mut lists, k, allow)?;
        let permitted = |row: &u32| allow.is_none_or(|allow| allow.contains(*row));
        let titled: RoaringBitmap = self.titles.find(terms, stats.title_terms)?.into_iter().filter(permitted).collect();
        let titled = if titled.is_empty() { Vec::new() } else { top_k(&segment, &mut lists, k, Some(&titled))? };
        Ok(TextHits { ranked, titled })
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
