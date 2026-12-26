//! Keyword index over the unindexed tail, built once per snapshot.
//!
//! Scoring raw text would tokenize every tail document again on every query. The
//! ordinary index gives bit-identical scores and does that work only once.

use std::ops::Range;

use async_trait::async_trait;
use bytes::Bytes;
use coldseek_core::{BlobReader, Error, FileRef, Result};
use coldseek_text::TextIndex;

pub struct TailText {
    pub index: TextIndex,
    pub file: InMemory,
}

impl TailText {
    pub async fn build(docs: &[(&str, &str)]) -> Result<Self> {
        let built = coldseek_text::build_text(docs)?;
        let meta = FileRef { key: "tail".into(), len: built.bytes.len() as u64, hot_len: built.hot_len };
        let file = InMemory(built.bytes);
        Ok(Self { index: TextIndex::open(&file, &meta).await?, file })
    }
}

/// One file held in memory, whatever key is asked for.
pub struct InMemory(Bytes);

#[async_trait]
impl BlobReader for InMemory {
    async fn read_ranges(&self, _key: &str, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        let slice = |r: &Range<u64>| {
            let valid = r.start <= r.end && r.end <= self.0.len() as u64;
            valid
                .then(|| self.0.slice(r.start as usize..r.end as usize))
                .ok_or_else(|| Error::corrupt("tail: range outside index"))
        };
        ranges.iter().map(slice).collect()
    }
}
