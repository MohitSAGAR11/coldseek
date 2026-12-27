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
    own.clone().merge(&CorpusStats { docs, tokens: docs * average, doc_freq, title_terms: 0 })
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
    let pruned = index.search(blobs, &query, &stats, k, allow.as_ref()).await.unwrap().ranked;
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

/// Every document has four words, so a block's bound is the exact score of its
/// best posting, and any bound that is even slightly too low loses a result.
/// Few distinct scores also mean ties at nearly every cutoff, across windows
/// that are not visited in row order.
#[tokio::test]
async fn tight_bounds_and_ties_across_many_windows() {
    for seed in 0..3 {
        let mut rng = Rng::new(seed + 100);
        let docs: Vec<String> =
            (0..30_000).map(|_| (0..4).map(|_| format!("w{} ", rng.zipf(60))).collect::<String>()).collect();
        let docs = as_pairs(&docs);
        let (blobs, index) = text_index(&docs).await;
        for _ in 0..25 {
            let query: Vec<String> = (0..1 + rng.below(4)).map(|_| format!("w{}", rng.zipf(60))).collect();
            let own = index.stats(&query);
            let stats = if rng.below(2) == 0 { foreign_stats(&mut rng, &own) } else { own };
            let k = 1 + rng.below(60) as usize;
            let hits = index.search(&blobs, &query, &stats, k, None).await.unwrap().ranked;
            assert_eq!(hits, exhaustive(&query, &stats, &docs, k, |_| true), "seed {seed} query {query:?} k {k}");
        }
    }
}

/// Both long documents look the same in the one-byte block summary. The better
/// one comes second, so it is found only if the summary counts as "any more".
#[tokio::test]
async fn huge_term_frequencies_are_not_pruned_away() {
    let repeats = |row| [(100, 1000), (9000, 5000)].iter().find(|(r, _)| *r == row).map_or(1, |(_, n)| *n);
    let docs: Vec<String> = (0..10_000).map(|row| "cat ".repeat(repeats(row))).collect();
    let docs = as_pairs(&docs);
    let (blobs, index) = text_index(&docs).await;
    let query = vec!["cat".to_owned()];
    let own = index.stats(&query);
    let stats = CorpusStats { tokens: own.docs * 100_000, ..own };
    let hits = index.search(&blobs, &query, &stats, 1, None).await.unwrap().ranked;
    assert_eq!(hits[0].row, 9000);
    assert_eq!(hits, exhaustive(&query, &stats, &docs, 1, |_| true));
}
