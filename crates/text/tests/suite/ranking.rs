use coldseek_core::ScoredRow;
use coldseek_text::{CorpusStats, MAX_QUERY_TERMS, TITLE_WEIGHT, score_docs};
use proptest::prelude::*;
use roaring::RoaringBitmap;

use crate::common::{as_pairs, exhaustive, terms, text_index};

/// Lengths 3, 2 and 4, so the average is exactly 3.
const PETS: [(&str, &str); 3] = [("", "cat cat dog"), ("", "dog bird"), ("", "cat fish bird whale")];

fn assert_scores(got: &[ScoredRow], want: &[(u32, f64)]) {
    assert_eq!(got.iter().map(|r| r.row).collect::<Vec<_>>(), want.iter().map(|w| w.0).collect::<Vec<_>>());
    for (g, (_, w)) in got.iter().zip(want) {
        assert!((f64::from(g.score) - w).abs() < 1e-6, "got {} want {w}", g.score);
    }
}

#[tokio::test]
async fn matches_a_hand_computed_example() {
    let (blobs, index) = text_index(&PETS).await;
    let query = terms("cat");
    let stats = index.stats(&query);
    assert_eq!(stats, CorpusStats { docs: 3, tokens: 9, doc_freq: [("cat".to_owned(), 2)].into(), title_terms: 0 });

    // idf = ln(1 + (3 - 2 + 0.5) / (2 + 0.5)) = ln 1.6 = 0.4700036292
    // row 0: tf 2, length 3: K = 1.2 * (0.25 + 0.75 * 3/3) = 1.2, idf * 2 * 2.2 / 3.2 = 0.6462549902
    // row 2: tf 1, length 4: K = 1.2 * (0.25 + 0.75 * 4/3) = 1.5, idf * 1 * 2.2 / 2.5 = 0.4136031937
    let want = [(0, 0.646_254_990_2), (2, 0.413_603_193_7)];
    assert_scores(&index.search(&blobs, &query, &stats, 10, None).await.unwrap().ranked, &want);
    assert_scores(&score_docs(&query, &stats, &PETS), &want);
}

#[tokio::test]
async fn a_title_term_counts_as_several_body_terms() {
    let repeated = "cat ".repeat(TITLE_WEIGHT as usize) + "dog";
    let docs = [("cat", "dog"), ("", repeated.as_str()), ("dog", "cat")];
    let (blobs, index) = text_index(&docs).await;
    let query = terms("cat");
    let hits = index.search(&blobs, &query, &index.stats(&query), 10, None).await.unwrap().ranked;
    assert_eq!(hits.iter().map(|h| h.row).collect::<Vec<_>>(), vec![0, 1, 2]);
    assert_eq!(hits[0].score, hits[1].score, "a title is exactly a repeated body");
    assert!(hits[1].score > hits[2].score);
}

#[tokio::test]
async fn a_repeated_query_term_weighs_more_but_is_read_once() {
    let docs: Vec<String> = (0..300).map(|i| format!("cat {}", if i % 3 == 0 { "dog dog" } else { "bird" })).collect();
    let docs = as_pairs(&docs);
    let (blobs, index) = text_index(&docs).await;
    let once = index.stats(&terms("cat"));
    let single = index.search(&blobs, &terms("cat"), &once, 1, None).await.unwrap().ranked[0];
    let single_bytes = blobs.calls().last().unwrap().1;
    let twice = index.search(&blobs, &terms("cat cat"), &once, 1, None).await.unwrap().ranked[0];
    assert_eq!(blobs.calls().last().unwrap().1, single_bytes);
    assert_eq!(single.row, twice.row);
    assert!((twice.score - 2.0 * single.score).abs() < 1e-6);
}

#[tokio::test]
async fn edge_cases_give_empty_results_without_reading() {
    let nobody: [(&str, &str); 0] = [];
    for docs in [&nobody[..], &[("", ""), ("", " ")][..], &PETS[..]] {
        let (blobs, index) = text_index(docs).await;
        let opened = blobs.calls().len();
        for (query, k) in [("", 10), ("unicorn", 10), ("the of", 10), ("cat", 0)] {
            let query = terms(query);
            let hits = index.search(&blobs, &query, &index.stats(&query), k, None).await.unwrap().ranked;
            assert!(hits.is_empty());
        }
        let cat = terms("cat");
        let none = RoaringBitmap::new();
        assert!(index.search(&blobs, &cat, &index.stats(&cat), 5, Some(&none)).await.unwrap().ranked.is_empty());
        assert_eq!(blobs.calls().len(), opened, "nothing to find means nothing to read");
        assert_eq!(index.stats(&[]).docs, docs.len() as u64);
    }
}

#[tokio::test]
async fn empty_documents_keep_their_row_numbers() {
    let docs = [("", ""), ("", "cat"), ("", ""), ("", "cat dog"), ("", "")];
    let (blobs, index) = text_index(&docs).await;
    let query = terms("cat");
    let hits = index.search(&blobs, &query, &index.stats(&query), 1000, None).await.unwrap().ranked;
    assert_eq!(hits.iter().map(|h| h.row).collect::<Vec<_>>(), vec![1, 3], "k may exceed the matches");
}

#[tokio::test]
async fn all_terms_are_read_in_one_call() {
    let docs: Vec<String> = (0..2000).map(|i| format!("alpha w{} w{} w{}", i % 7, i % 11, i % 500)).collect();
    let (blobs, index) = text_index(&as_pairs(&docs)).await;
    assert_eq!(blobs.calls().len(), 1, "opening is one read");
    let query = terms("alpha w1 w2 w3 w400 missing");
    index.search(&blobs, &query, &index.stats(&query), 10, None).await.unwrap();
    assert_eq!(blobs.calls().len(), 2, "one search is one read");
}

#[tokio::test]
async fn long_queries_keep_their_rarest_terms_everywhere() {
    // Word n appears in every document whose number is a multiple of n + 1.
    let docs: Vec<String> =
        (0..400u32).map(|i| (0..40).filter(|n| i % (n + 1) == 0).map(|n| format!("w{n} ")).collect()).collect();
    let docs = as_pairs(&docs);
    let (blobs, index) = text_index(&docs).await;
    let all: Vec<String> = (0..40).map(|n| format!("w{n}")).collect();
    let rarest = &all[40 - MAX_QUERY_TERMS..];
    let stats = index.stats(&all);
    let long = index.search(&blobs, &all, &stats, 400, None).await.unwrap().ranked;
    let long_bytes = blobs.calls().last().unwrap().1;
    let short = index.search(&blobs, rarest, &stats, 400, None).await.unwrap().ranked;
    assert_eq!(long, short);
    assert_eq!(long_bytes, blobs.calls().last().unwrap().1, "dropped terms are not fetched");
    assert_eq!(long, exhaustive(&all, &stats, &docs, 400, |_| true), "the tail drops the same terms");
}

#[tokio::test]
async fn statistics_add_up_across_segments_and_the_tail() {
    let query = terms("cat bird unicorn");
    let (_, first) = text_index(&PETS[..1]).await;
    let (_, second) = text_index(&PETS[1..2]).await;
    let summed = first.stats(&query).merge(&second.stats(&query)).merge(&CorpusStats::of_docs(&query, &PETS[2..]));
    assert_eq!(summed, CorpusStats::of_docs(&query, &PETS));
    assert_eq!(summed, text_index(&PETS).await.1.stats(&query));
    assert_eq!(CorpusStats::default().merge(&summed), summed);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_document_scores_the_same_in_the_index_and_in_the_tail(
        docs in proptest::collection::vec(("[a-f]{1,2}( [a-f]{1,2}){0,3}", "([a-f]{1,2} ){0,120}"), 1..40),
        query in "[a-f]{1,2}( [a-f]{1,2}){0,5}",
        extra_docs in 0u64..10_000,
        extra_tokens in 0u64..1_000_000,
    ) {
        let docs: Vec<(&str, &str)> = docs.iter().map(|(t, b)| (t.as_str(), b.as_str())).collect();
        let query = terms(&query);
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let (blobs, index) = text_index(&docs).await;
            let own = index.stats(&query);
            prop_assert_eq!(&own, &CorpusStats::of_docs(&query, &docs));
            let stats = own.merge(&CorpusStats { docs: extra_docs, tokens: extra_tokens, ..Default::default() });
            let indexed = index.search(&blobs, &query, &stats, docs.len(), None).await.unwrap().ranked;
            // Bit for bit, not approximately.
            prop_assert_eq!(indexed, exhaustive(&query, &stats, &docs, docs.len(), |_| true));
            Ok(())
        })?;
    }
}
