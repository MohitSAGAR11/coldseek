//! Statistics and scores of documents that are not in a segment yet.

use std::collections::HashMap;

use coldseek_core::ScoredRow;

use crate::{
    bm25::{Scorer, encode_length, for_each_weighted_term, plan_query, to_score},
    titles::parts,
    tokenize,
};

/// Statistics BM25 needs, summed over all segments and the WAL tail, so scores
/// from different segments are comparable.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CorpusStats {
    pub docs: u64,
    /// Sum of the document lengths, with title terms weighted as in scoring.
    pub tokens: u64,
    pub doc_freq: HashMap<String, u64>,
    /// How many terms the longest part of the query has that is the title of a
    /// document. Every segment looks for titles of this length only, so that a
    /// shorter match in one cannot compete with a longer one in another.
    pub title_terms: usize,
}

impl CorpusStats {
    #[must_use]
    pub fn merge(self, other: &Self) -> Self {
        let mut doc_freq = self.doc_freq;
        for (term, count) in &other.doc_freq {
            *doc_freq.entry(term.clone()).or_default() += count;
        }
        Self {
            docs: self.docs + other.docs,
            tokens: self.tokens + other.tokens,
            doc_freq,
            title_terms: self.title_terms.max(other.title_terms),
        }
    }

    /// Statistics of unindexed documents, restricted to `terms`.
    pub fn of_docs(terms: &[String], docs: &[(&str, &str)]) -> Self {
        let mut counter = TermCounter::new(terms.iter().map(String::as_str));
        let is_title = |part: &Vec<&str>| !part.is_empty() && docs.iter().any(|(title, _)| tokenize(title) == *part);
        let title_terms = parts(terms).into_iter().find(is_title).map_or(0, |part| part.len());
        let mut stats = Self { docs: docs.len() as u64, title_terms, ..Self::default() };
        for doc in docs {
            stats.tokens += u64::from(counter.count(*doc));
            for (term, slot) in &counter.slots {
                if counter.counts[*slot] > 0 {
                    *stats.doc_freq.entry((*term).to_owned()).or_default() += 1;
                }
            }
        }
        stats
    }
}

/// Scores unindexed documents with the same formula. `row` is the slice
/// position. Best first, and only documents that contain a query term.
pub fn score_docs(terms: &[String], stats: &CorpusStats, docs: &[(&str, &str)]) -> Vec<ScoredRow> {
    let plan = plan_query(terms, stats);
    let mut counter = TermCounter::new(plan.iter().map(|planned| planned.term));
    let scorer = Scorer::new(stats.docs, stats.tokens);
    let mut out = Vec::new();
    for (doc, row) in docs.iter().zip(0u32..) {
        let length = encode_length(counter.count(*doc));
        let matched = plan.iter().zip(&counter.counts).filter(|(_, tf)| **tf > 0);
        let mut points = matched.map(|(planned, tf)| scorer.points(planned.weight, *tf, length)).peekable();
        if points.peek().is_some() {
            out.push(ScoredRow { row, score: to_score(points.sum()) });
        }
    }
    out.sort_unstable_by(ScoredRow::best_first);
    out
}

/// Counts chosen terms in one document at a time.
struct TermCounter<'a> {
    slots: HashMap<&'a str, usize>,
    counts: Vec<u32>,
}

impl<'a> TermCounter<'a> {
    fn new(terms: impl Iterator<Item = &'a str>) -> Self {
        let mut slots = HashMap::new();
        for term in terms {
            let next = slots.len();
            slots.entry(term).or_insert(next);
        }
        Self { counts: vec![0; slots.len()], slots }
    }

    /// Fills `counts` for `doc` and returns its weighted length.
    fn count(&mut self, doc: (&str, &str)) -> u32 {
        let Self { slots, counts } = self;
        counts.fill(0);
        for_each_weighted_term(doc, |term, weight| {
            if let Some(slot) = slots.get(term) {
                counts[*slot] = counts[*slot].saturating_add(weight);
            }
        })
    }
}
