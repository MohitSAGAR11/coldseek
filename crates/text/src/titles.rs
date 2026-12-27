//! Finds documents by their whole title.
//!
//! Someone who types a title wants that document. BM25 often ranks it low if the
//! title is short and made of common words, because other documents say those
//! words more often. So the index also has a hash of every title. The table stays
//! in memory, about 8.5 bytes per document, so asking it costs no read.
//!
//! Entries are sorted by hash and cut into buckets by its highest bits. That
//! leaves only the next 32 bits to store:
//!
//! ```text
//! buckets: { first_entry:u32 } * (count + 1), where count is a power of two
//! entries: { hash:u32 row:u32 } per title
//! ```
//!
//! A bucket holds 16 titles at most on average. Something that is no title is
//! therefore taken for one about once in 270 million times (2^32 / 16).
//!
//! A title with a few words added is recognized too, by looking up parts of the
//! query. See `parts`.

use bytes::Bytes;
use coldseek_core::Result;

use crate::{
    codec::{Reader, corrupt},
    tokenize::for_each_term,
};

const MAX_MEAN_BUCKET: usize = 16;
const ENTRY: usize = 8;

/// People add these to a title to say that they want the paper.
const NOT_IN_TITLE: [&str; 3] = ["arxiv", "paper", "pdf"];
/// How many other terms a query may add to a title, and how long the title must
/// then be. Shorter ones tend to be topics: whoever asks for "large language
/// models" and one more word doesn't mean the paper with that name. Of 52,000
/// arXiv titles with up to 8 terms, 283 contain another title by this rule, and
/// in a sample of them it was always on the same subject.
const MAX_ADDED: usize = 2;
const MIN_PART: usize = 4;

/// Hashes a title term by term. This is 64-bit FNV-1a with a final mix.
struct TitleHash {
    state: u64,
    terms: usize,
}

impl TitleHash {
    fn new() -> Self {
        Self { state: 0xcbf2_9ce4_8422_2325, terms: 0 }
    }

    fn push(&mut self, term: &str) {
        // No term contains a space, so "ab c" and "a bc" differ.
        for byte in term.bytes().chain(*b" ") {
            self.state = (self.state ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
        self.terms += 1;
    }

    /// `None` without any terms, since nothing can be found by such a title.
    fn finish(self) -> Option<u64> {
        let mixed = (self.state ^ (self.state >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
        (self.terms > 0).then_some(mixed ^ (mixed >> 33))
    }
}

pub(crate) fn hash_title(title: &str) -> Option<u64> {
    let mut hash = TitleHash::new();
    for_each_term(title, |term| hash.push(term));
    hash.finish()
}

/// Equals `hash_title` of a text that has these terms.
fn hash_terms(terms: &[&str]) -> Option<u64> {
    let mut hash = TitleHash::new();
    terms.iter().for_each(|term| hash.push(term));
    hash.finish()
}

/// What to look up for a query: all its terms, then the runs of them that could
/// be a title with words added. Longest first, and never more than seven.
pub(crate) fn parts(terms: &[String]) -> Vec<Vec<&str>> {
    let all: Vec<&str> = terms.iter().map(String::as_str).collect();
    let named: Vec<&str> = all.iter().copied().filter(|term| !NOT_IN_TITLE.contains(term)).collect();
    let lengths = (named.len().saturating_sub(MAX_ADDED)..=named.len()).rev();
    let runs = lengths
        .filter(|len| *len >= MIN_PART || (*len == named.len() && *len > 0))
        .flat_map(|len| named.windows(len).map(<[&str]>::to_vec));
    let runs: Vec<_> = runs.filter(|run| *run != all).collect();
    [all].into_iter().chain(runs).collect()
}

/// Splits a hash into its bucket, out of `2^bits`, and the part that is stored.
fn split(hash: u64, bits: u32) -> (usize, u32) {
    let bucket = hash.checked_shr(u64::BITS - bits).unwrap_or(0);
    (bucket as usize, ((hash << bits) >> 32) as u32)
}

pub(crate) struct TitleSections {
    pub(crate) buckets: Vec<u8>,
    pub(crate) entries: Vec<u8>,
}

/// `titles` are pairs of hash and row.
pub(crate) fn build_titles(mut titles: Vec<(u64, u32)>) -> TitleSections {
    titles.sort_unstable();
    let count = titles.len().div_ceil(MAX_MEAN_BUCKET).next_power_of_two();
    let bits = count.trailing_zeros();
    let mut buckets = Vec::with_capacity((count + 1) * 4);
    let mut entries = Vec::with_capacity(titles.len() * ENTRY);
    for bucket in 0..=count {
        let start = titles.partition_point(|(hash, _)| split(*hash, bits).0 < bucket);
        buckets.extend_from_slice(&(start as u32).to_le_bytes());
    }
    for (hash, row) in titles {
        entries.extend_from_slice(&split(hash, bits).1.to_le_bytes());
        entries.extend_from_slice(&row.to_le_bytes());
    }
    TitleSections { buckets, entries }
}

pub(crate) struct Titles {
    bits: u32,
    buckets: Bytes,
    entries: Bytes,
}

impl Titles {
    /// Checks every number once, so that later lookups cannot fail.
    pub(crate) fn open(buckets: Bytes, entries: Bytes, docs: u32) -> Result<Self> {
        let count = (buckets.len() / 4).saturating_sub(1);
        if !buckets.len().is_multiple_of(4) || !count.is_power_of_two() || !entries.len().is_multiple_of(ENTRY) {
            return Err(corrupt("title table has an impossible size"));
        }
        let titles = Self { bits: count.trailing_zeros(), buckets, entries };
        let mut end = 0;
        for bucket in 0..=count {
            let start = titles.first_entry(bucket)?;
            if start < end || (bucket == 0 && start != 0) {
                return Err(corrupt("title buckets are out of order"));
            }
            end = start;
        }
        if end * ENTRY != titles.entries.len() {
            return Err(corrupt("title buckets do not match their entries"));
        }
        if titles.entries.as_chunks::<ENTRY>().0.iter().any(|entry| row_of(entry) >= docs) {
            return Err(corrupt("title of a row out of bounds"));
        }
        Ok(titles)
    }

    fn first_entry(&self, bucket: usize) -> Result<usize> {
        Ok(Reader::at(&self.buckets, bucket * 4)?.u32()? as usize)
    }

    /// How many terms the longest part of the query has that is a title here.
    /// 0 if none is.
    pub(crate) fn longest(&self, terms: &[String]) -> Result<usize> {
        for part in parts(terms) {
            if !self.rows(&part)?.is_empty() {
                return Ok(part.len());
            }
        }
        Ok(0)
    }

    /// Rows of the documents whose title is a part of the query with `len` terms.
    pub(crate) fn find(&self, terms: &[String], len: usize) -> Result<Vec<u32>> {
        let mut rows = Vec::new();
        for part in parts(terms).iter().filter(|part| part.len() == len) {
            rows.extend(self.rows(part)?);
        }
        Ok(rows)
    }

    /// Rows of the documents whose title has exactly these terms.
    fn rows(&self, terms: &[&str]) -> Result<Vec<u32>> {
        let Some(hash) = hash_terms(terms) else { return Ok(Vec::new()) };
        let (bucket, wanted) = split(hash, self.bits);
        let (start, end) = (self.first_entry(bucket)?, self.first_entry(bucket + 1)?);
        let entries = &self.entries.as_chunks::<ENTRY>().0[start..end];
        Ok(entries.iter().filter(|entry| entry[..4] == wanted.to_le_bytes()).map(row_of).collect())
    }
}

fn row_of(entry: &[u8; ENTRY]) -> u32 {
    u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]])
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn numbered(count: u32) -> TitleSections {
        build_titles((0..count).filter_map(|row| Some((hash_title(&format!("title {row}"))?, row))).collect())
    }

    fn open(s: TitleSections, docs: u32) -> Result<Titles> {
        Titles::open(s.buckets.into(), s.entries.into(), docs)
    }

    fn find(titles: &Titles, title: &str) -> Vec<u32> {
        let terms = crate::tokenize(title);
        titles.find(&terms, terms.len()).unwrap()
    }

    #[test]
    fn every_title_is_found_at_any_size_and_no_other() {
        for count in [0, 1, 2, 16, 17, 1000, 50_000] {
            let sections = numbered(count);
            assert!(sections.buckets.len() + sections.entries.len() <= 9 * count as usize + 8, "{count}");
            let titles = open(sections, count).unwrap();
            for row in (0..count).step_by(count.div_ceil(500).max(1) as usize) {
                assert_eq!(find(&titles, &format!("Title {row}")), [row]);
            }
            for other in count..count + 1000 {
                assert_eq!(find(&titles, &format!("title {other}")), [0; 0]);
            }
        }
    }

    /// The table outlives the program that wrote it.
    #[test]
    fn hashes_never_change() {
        assert_eq!(hash_title("Attention Is All You Need"), Some(7_675_529_150_466_338_813));
        assert_eq!(hash_title("the of"), None);
    }

    #[test]
    fn long_queries_cost_only_a_few_lookups() {
        let query = |len: usize| (0..len).map(|n| format!("w{n}")).collect::<Vec<_>>();
        assert_eq!([0, 1, 3, 4, 5, 6, 500].map(|len| parts(&query(len)).len()), [1, 1, 1, 1, 3, 6, 6]);
        let lengths: Vec<usize> = parts(&query(9)).iter().map(Vec::len).collect();
        assert_eq!(lengths, [9, 8, 8, 7, 7, 7]);
    }

    proptest! {
        #[test]
        fn a_malformed_table_never_panics(
            count in 0u32..60, in_buckets in any::<bool>(), at in any::<prop::sample::Index>(), value in any::<u8>(),
            cut in 0usize..12, query in 0u32..60,
        ) {
            let mut sections = numbered(count);
            let target = if in_buckets { &mut sections.buckets } else { &mut sections.entries };
            if !target.is_empty() {
                let at = at.index(target.len());
                target[at] = value;
                target.truncate(target.len() - cut.min(target.len()));
            }
            if let Ok(titles) = open(sections, count) {
                let query = ["title".into(), query.to_string()];
                prop_assert!(titles.longest(&query).unwrap() <= 2);
                prop_assert!(titles.find(&query, 2).unwrap().iter().all(|row| *row < count));
            }
        }
    }
}
