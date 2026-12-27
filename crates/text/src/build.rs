//! Turns documents into the text file of a segment.

use std::collections::HashMap;

use coldseek_core::{BuiltFile, ContainerWriter, Error, Result, container::kind};

use crate::{
    bm25::{Scorer, encode_length, for_each_weighted_term},
    codec::{BLOCK, Reader, put_block, put_varint},
    dict::{BlockInfo, DictWriter},
    index::section,
    titles::{build_titles, hash_title},
};

/// Changes whenever the tokenizer or a section does. An index read with other
/// rules than it was written with would silently miss matches.
pub(crate) const FORMAT: u64 = 2;

/// `(title, text)` per row, already in segment order.
pub fn build_text(docs: &[(&str, &str)]) -> Result<BuiltFile> {
    u32::try_from(docs.len()).map_err(|_| Error::invalid("too many documents for one segment"))?;
    let mut inverter = Inverter::default();
    for (doc, row) in docs.iter().zip(0u32..) {
        inverter.add(row, *doc);
    }
    inverter.finish()
}

/// Postings of one term as varints, about two bytes each, because building
/// holds the postings of every document in memory at once.
#[derive(Default)]
struct Growing {
    df: u32,
    /// The lowest row the next posting can have.
    next: u32,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Inverter {
    ids: HashMap<String, u32>,
    postings: Vec<Growing>,
    /// Occurrences in the current document by term id, zero between documents.
    counts: Vec<u32>,
    lengths: Vec<u8>,
    tokens: u64,
    /// Hash and row of every title.
    titles: Vec<(u64, u32)>,
}

impl Inverter {
    fn add(&mut self, row: u32, doc: (&str, &str)) {
        self.titles.extend(hash_title(doc.0).map(|hash| (hash, row)));
        let Self { ids, postings, counts, lengths, tokens, .. } = self;
        let mut seen = Vec::new();
        let length = for_each_weighted_term(doc, |term, weight| {
            let id = ids.get(term).copied().unwrap_or_else(|| {
                let id = counts.len() as u32;
                ids.insert(term.to_owned(), id);
                counts.push(0);
                postings.push(Growing::default());
                id
            });
            let count = &mut counts[id as usize];
            if *count == 0 {
                seen.push(id);
            }
            *count = count.saturating_add(weight);
        });
        for id in seen {
            let list = &mut postings[id as usize];
            put_varint(&mut list.bytes, u64::from(row - list.next));
            put_varint(&mut list.bytes, u64::from(std::mem::take(&mut counts[id as usize])));
            list.df += 1;
            list.next = row + 1;
        }
        lengths.push(encode_length(length));
        *tokens += u64::from(length);
    }

    fn finish(mut self) -> Result<BuiltFile> {
        let mut terms: Vec<(String, u32)> = std::mem::take(&mut self.ids).into_iter().collect();
        terms.sort_unstable();
        let scorer = Scorer::new(self.lengths.len() as u64, self.tokens);
        let mut dict = DictWriter::new(self.lengths.len() as u32);
        let mut cold = Vec::new();
        for (term, id) in terms {
            let list = std::mem::take(&mut self.postings[id as usize]);
            let summarize = |rows: &[u32], tfs: &[u32]| BlockInfo {
                last_row: rows.last().copied().unwrap_or_default(),
                peak: scorer.peak(tfs.iter().copied().zip(rows.iter().map(|row| self.lengths[*row as usize]))),
            };
            write_list(&mut dict, &mut cold, &term, &list, summarize)?;
        }
        let mut meta = Vec::new();
        for value in [FORMAT, self.lengths.len() as u64, self.tokens] {
            put_varint(&mut meta, value);
        }
        let dict = dict.finish();
        let titles = build_titles(self.titles);
        Ok(ContainerWriter::new(kind::TEXT)
            .hot(section::META, meta)
            .hot(section::LENGTHS, self.lengths)
            .hot(section::PAGE_INDEX, dict.index)
            .hot(section::PAGES, dict.pages)
            .hot(section::BLOCKS, dict.blocks)
            .hot(section::TITLE_BUCKETS, titles.buckets)
            .hot(section::TITLES, titles.entries)
            .cold(section::POSTINGS, cold)
            .finish())
    }
}

fn write_list(
    dict: &mut DictWriter,
    cold: &mut Vec<u8>,
    term: &str,
    list: &Growing,
    summarize: impl Fn(&[u32], &[u32]) -> BlockInfo,
) -> Result<()> {
    let start = cold.len();
    let mut reader = Reader::new(&list.bytes);
    let (mut rows, mut tfs) = (Vec::with_capacity(BLOCK), Vec::with_capacity(BLOCK));
    let mut blocks = Vec::new();
    let mut next = 0;
    for i in 1..=list.df {
        let row = rows.last().map_or(next, |last| last + 1) + reader.varint32()?;
        rows.push(row);
        tfs.push(reader.varint32()?);
        if list.df == 1 {
            return dict.add_inline(term, row, tfs[0]);
        }
        if rows.len() == BLOCK || i == list.df {
            put_block(cold, next, &rows, &tfs);
            blocks.push(summarize(&rows, &tfs));
            next = row + 1;
            rows.clear();
            tfs.clear();
        }
    }
    dict.add_cold(term, list.df, &cold[start..], &blocks)
}
