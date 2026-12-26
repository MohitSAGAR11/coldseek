//! BM25 full-text index, attribute bitmaps and rank fusion.

use std::collections::HashMap;

use coldseek_core::{Attrs, BlobReader, BuiltFile, FileRef, Filter, Result, ScoredRow};
use roaring::RoaringBitmap;

/// Lowercased terms in order, duplicates kept. The one tokenizer used for
/// documents and queries alike.
pub fn tokenize(_text: &str) -> Vec<String> {
    todo!("worker 3")
}

/// `(title, text)` per row, already in segment order.
pub fn build_text(_docs: &[(&str, &str)]) -> Result<BuiltFile> {
    todo!("worker 3")
}

/// Statistics BM25 needs, summed over all segments and the WAL tail, so scores
/// from different segments are comparable.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CorpusStats {
    pub docs: u64,
    pub tokens: u64,
    pub doc_freq: HashMap<String, u64>,
}

impl CorpusStats {
    #[must_use]
    pub fn merge(self, _other: &Self) -> Self {
        todo!("worker 3")
    }
    /// Statistics of unindexed documents, restricted to `terms`.
    pub fn of_docs(_terms: &[String], _docs: &[(&str, &str)]) -> Self {
        todo!("worker 3")
    }
}

/// The in-memory part of the index: the term dictionary.
pub struct TextIndex {}

impl TextIndex {
    pub async fn open(_reader: &dyn BlobReader, _file: &FileRef) -> Result<Self> {
        todo!("worker 3")
    }
    pub fn memory_bytes(&self) -> usize {
        todo!("worker 3")
    }
    /// Served from the dictionary, without I/O.
    pub fn stats(&self, _terms: &[String]) -> CorpusStats {
        todo!("worker 3")
    }
    /// At most one `read_ranges` call, for all query terms together.
    pub async fn search(
        &self,
        _reader: &dyn BlobReader,
        _terms: &[String],
        _stats: &CorpusStats,
        _k: usize,
        _allow: Option<&RoaringBitmap>,
    ) -> Result<Vec<ScoredRow>> {
        todo!("worker 3")
    }
}

/// Scores unindexed documents with the same formula. `row` is the slice position.
pub fn score_docs(_terms: &[String], _stats: &CorpusStats, _docs: &[(&str, &str)]) -> Vec<ScoredRow> {
    todo!("worker 3")
}

/// Attributes per row, already in segment order.
pub fn build_filters(_attrs: &[Attrs]) -> Result<BuiltFile> {
    todo!("worker 3")
}

/// Attribute bitmaps, fully in memory.
pub struct FilterIndex {}

impl FilterIndex {
    pub async fn open(_reader: &dyn BlobReader, _file: &FileRef) -> Result<Self> {
        todo!("worker 3")
    }
    pub fn memory_bytes(&self) -> usize {
        todo!("worker 3")
    }
    /// Must agree with `Filter::matches` for every row.
    pub fn eval(&self, _filter: &Filter) -> RoaringBitmap {
        todo!("worker 3")
    }
}

/// Reciprocal rank fusion: `sum(1 / (60 + rank))` over 1-based ranks. Best
/// first, ties broken by key.
pub fn fuse<K: Clone + Eq + std::hash::Hash + Ord>(_lists: &[Vec<K>]) -> Vec<(K, f32)> {
    todo!("worker 3")
}
