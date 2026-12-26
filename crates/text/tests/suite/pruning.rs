//! Skipping work must never change an answer.

use coldseek_text::{CorpusStats, TextIndex};
use roaring::RoaringBitmap;

use crate::common::{Rng, as_pairs, exhaustive, random_docs, text_index};

fn random_query(rng: &mut Rng, vocabulary: u64) -> Vec<String> {
    (0..1 + rng.below(6))
        .map(
            |_| {
                if rng.below(4) == 0 { format!("topic{}", rng.below(20)) } else { format!("w{}", rng.zipf(vocabulary)) }
            },
        )
        .collect()
}

/// Statistics of a corpus this segment is a small, untypical part of.
fn foreign_stats(rng: &mut Rng, own: &CorpusStats) -> CorpusStats {
    let docs = 1 + rng.below(1_000_000);
    let average = [1, 5, 20, 500][rng.below(4) as usize];
    let doc_freq = own.doc_freq.keys().map(|t| (t.clone(), rng.below(docs))).collect();
    own.clone().merge(&CorpusStats { docs, tokens: docs * average, doc_freq })
}

fn random_allow(rng: &mut Rng, rows: u32) -> Option<RoaringBitmap> {
    let one_in = [0, 2, 50, 3000][rng.below(4) as usize];
    if one_in == 0 {
        return None;
    }
    Some((0..rows).filter(|_| rng.below(one_in) == 0).collect())
}

async fn compare(rng: &mut Rng, seed: u64, docs: &[(&str, &str)], blobs: &coldseek_core::MemBlobs, index: &TextIndex) {
    let query = random_query(rng, 400);
    let own = index.stats(&query);
    let stats = if rng.below(2) == 0 { foreign_stats(rng, &own) } else { own };
    let allow = random_allow(rng, docs.len() as u32);
    let k = [1, 10, 100, 5000][rng.below(4) as usize];
    let reads = blobs.calls().len();
    let pruned = index.search(blobs, &query, &stats, k, allow.as_ref()).await.unwrap();
    assert!(blobs.calls().len() <= reads + 1, "at most one read per search");
    let full = exhaustive(&query, &stats, docs, k, |row| allow.as_ref().is_none_or(|a| a.contains(row)));
    assert_eq!(pruned, full, "seed {seed} query {query:?} k {k} allow {:?}", allow.map(|a| a.len()));
}

#[tokio::test]
async fn pruned_results_equal_exhaustive_results() {
    for seed in 0..6 {
        let mut rng = Rng::new(seed + 1);
        let count = [200, 1000, 3000, 6000][rng.below(4) as usize];
        let docs = random_docs(&mut rng, count, 400);
        let docs = as_pairs(&docs);
        let (blobs, index) = text_index(&docs).await;
        for _ in 0..40 {
            compare(&mut rng, seed, &docs, &blobs, &index).await;
        }
    }
}

/// Thousands of equal scores: only the row number decides who is in the top k.
#[tokio::test]
async fn ties_at_the_cutoff_go_to_the_lowest_rows() {
    let docs: Vec<String> = (0..9000).map(|i| if i % 2 == 0 { "cat dog".into() } else { "cat bird".into() }).collect();
    let docs = as_pairs(&docs);
    let (blobs, index) = text_index(&docs).await;
    for query in [vec!["cat".to_owned()], vec!["cat".to_owned(), "dog".to_owned()]] {
        let stats = index.stats(&query);
        let hits = index.search(&blobs, &query, &stats, 7, None).await.unwrap();
        assert_eq!(hits, exhaustive(&query, &stats, &docs, 7, |_| true));
    }
}

/// A term frequency too large for its one-byte summary must still bound its block.
#[tokio::test]
async fn huge_term_frequencies_are_not_pruned_away() {
    let docs: Vec<String> =
        (0..4000).map(|i| if i == 3777 { "cat ".repeat(5000) } else { "cat dog ".repeat(3) }).collect();
    let docs = as_pairs(&docs);
    let (blobs, index) = text_index(&docs).await;
    let query = vec!["cat".to_owned(), "dog".to_owned()];
    let own = index.stats(&query);
    for stats in [own.clone(), CorpusStats { tokens: own.docs * 100_000, ..own }] {
        let hits = index.search(&blobs, &query, &stats, 3, None).await.unwrap();
        assert_eq!(hits, exhaustive(&query, &stats, &docs, 3, |_| true));
    }
}
