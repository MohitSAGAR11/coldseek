use coldseek_core::{BuiltFile, FileRef, MemBlobs, ScoredRow};
use coldseek_text::{TextIndex, build_text, score_docs, tokenize};

pub const KEY: &str = "segment/text";

/// A built file in an in-memory store, with the reference the manifest would hold.
pub fn store(built: &BuiltFile) -> (MemBlobs, FileRef) {
    let blobs = MemBlobs::default();
    blobs.insert(KEY, built.bytes.clone());
    (blobs, FileRef { key: KEY.into(), len: built.bytes.len() as u64, hot_len: built.hot_len })
}

pub async fn text_index(docs: &[(&str, &str)]) -> (MemBlobs, TextIndex) {
    let (blobs, file) = store(&build_text(docs).unwrap());
    let index = TextIndex::open(&blobs, &file).await.unwrap();
    (blobs, index)
}

pub fn terms(query: &str) -> Vec<String> {
    tokenize(query)
}

pub fn as_pairs(docs: &[String]) -> Vec<(&str, &str)> {
    docs.iter().map(|d| ("", d.as_str())).collect()
}

/// The reference answer: score every document, then sort.
pub fn exhaustive(
    terms: &[String],
    stats: &coldseek_text::CorpusStats,
    docs: &[(&str, &str)],
    k: usize,
    keep: impl Fn(u32) -> bool,
) -> Vec<ScoredRow> {
    let mut all: Vec<_> = score_docs(terms, stats, docs).into_iter().filter(|r| keep(r.row)).collect();
    all.sort_by(ScoredRow::best_first);
    all.truncate(k);
    all
}

/// Small deterministic generator, so a failure names a seed that reproduces it.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
    /// Word numbers with a long tail, the way real vocabularies look.
    pub fn zipf(&mut self, vocabulary: u64) -> u64 {
        let span = 1 + self.below(vocabulary);
        self.below(span)
    }
}

/// Documents made of `w<number>` words. Neighbouring documents share a topic
/// word, because segments are ordered by vector cluster and real posting lists
/// are bursty.
pub fn random_docs(rng: &mut Rng, count: usize, vocabulary: u64) -> Vec<String> {
    (0..count)
        .map(|row| {
            let words = rng.below(40);
            let topic = row / 300;
            (0..words)
                .map(
                    |_| {
                        if rng.below(12) == 0 {
                            format!("topic{topic} ")
                        } else {
                            format!("w{} ", rng.zipf(vocabulary))
                        }
                    },
                )
                .collect()
        })
        .collect()
}
