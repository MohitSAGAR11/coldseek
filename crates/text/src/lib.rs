//! BM25 full-text index, attribute bitmaps and rank fusion.

mod bm25;
mod build;
mod codec;
mod dict;
mod filters;
mod fuse;
mod index;
mod latex;
mod postings;
mod stem;
mod tail;
mod titles;
mod tokenize;
mod top_k;

pub use bm25::{B, K1, MAX_QUERY_TERMS, TITLE_WEIGHT};
pub use build::build_text;
pub use filters::{FilterIndex, build_filters};
pub use fuse::{TEXT_SHARE, fuse_scores, titles_first};
pub use index::{TextHits, TextIndex};
pub use tail::{CorpusStats, score_docs};
pub use tokenize::tokenize;
