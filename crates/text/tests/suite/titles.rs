//! A query that is the title of a document finds that document.

use coldseek_core::MemBlobs;
use coldseek_text::{MAX_QUERY_TERMS, TextIndex};
use proptest::prelude::*;
use roaring::RoaringBitmap;

use crate::common::{terms, text_index};

const FAMOUS: &str = "Generative Adversarial Networks";

/// The famous paper hardly uses the words of its title. Many others do.
fn library() -> Vec<(String, String)> {
    let abstract_text = "we propose a framework for estimating models in which two of them compete ".repeat(6);
    let follower = |i: usize| {
        let title = format!("Generative adversarial networks: networks number{i}");
        (title, "generative adversarial networks ".repeat(4))
    };
    let mut docs: Vec<(String, String)> = (0..500).map(follower).collect();
    docs[321] = (FAMOUS.into(), abstract_text);
    docs
}

fn pairs(docs: &[(String, String)]) -> Vec<(&str, &str)> {
    docs.iter().map(|(title, body)| (title.as_str(), body.as_str())).collect()
}

async fn titled(blobs: &MemBlobs, index: &TextIndex, query: &str, allow: Option<&RoaringBitmap>) -> Vec<u32> {
    let query = terms(query);
    let hits = index.search(blobs, &query, &index.stats(&query), 10, allow).await.unwrap();
    hits.titled.iter().map(|h| h.row).collect()
}

#[tokio::test]
async fn a_title_is_found_where_its_words_alone_would_not_do() {
    let docs = library();
    let (blobs, index) = text_index(&pairs(&docs)).await;
    let query = terms(FAMOUS);

    let hits = index.search(&blobs, &query, &index.stats(&query), 100, None).await.unwrap();

    assert!(!hits.ranked.iter().any(|h| h.row == 321), "otherwise this test shows nothing");
    assert_eq!(hits.titled.iter().map(|h| h.row).collect::<Vec<_>>(), [321]);
}

#[tokio::test]
async fn a_title_match_scores_what_its_words_are_worth() {
    let docs = library();
    let (blobs, index) = text_index(&pairs(&docs)).await;
    let query = terms(FAMOUS);
    let hits = index.search(&blobs, &query, &index.stats(&query), docs.len(), None).await.unwrap();
    let among_all = hits.ranked.iter().find(|h| h.row == 321);
    assert_eq!(hits.titled.first(), among_all);
}

#[tokio::test]
async fn titles_match_by_their_terms_in_order() {
    let docs = [
        ("Attention Is All You Need", "x"),
        ("The $\\alpha$-Divergence of Schr\u{f6}dinger Bridges", "x"),
        ("ab c", "x"),
        ("Language Models", "x"),
    ];
    let (blobs, index) = text_index(&docs).await;
    for (query, want) in [
        ("attention is all you need", vec![0]),
        ("  ATTENTION, is all you need?!", vec![0]),
        ("alpha divergence of schrodinger bridge", vec![1]),
        ("a language model", vec![3]),
        ("need you all is attention", vec![]),
        ("attention is all you", vec![]),
        ("a bc", vec![]),
        ("abc", vec![]),
        ("language models language models", vec![]),
    ] {
        assert_eq!(titled(&blobs, &index, query, None).await, want, "{query}");
    }
}

/// People add words such as "paper", or something they know about it.
#[tokio::test]
async fn a_few_extra_words_do_not_hide_a_title() {
    let docs = [
        ("Attention Is All You Need", "x"),
        ("Large Language Models", "x"),
        ("Position Paper", "x"),
        ("Position", "x"),
        ("Is attention all you need in vision", "x"),
    ];
    let (blobs, index) = text_index(&docs).await;
    for (query, want) in [
        ("attention is all you need paper", vec![0]),
        ("arxiv attention is all you need pdf", vec![0]),
        ("attention is all you need transformer", vec![0]),
        ("vaswani attention is all you need transformer paper", vec![0]),
        ("vaswani attention is all you need 2017 transformer", vec![]),
        ("attention is what all you need", vec![0]),
        ("attention all of you need", vec![0]),
        ("attention all but you need", vec![0]),
        ("attention all these you need", vec![0]),
        ("attention maps all you need", vec![]),
        ("large language models paper", vec![1]),
        ("large language models agents", vec![]),
        ("position paper", vec![2]),
        ("position pdf", vec![3]),
        ("attention all you need vision", vec![4]),
        ("paper", vec![]),
    ] {
        assert_eq!(titled(&blobs, &index, query, None).await, want, "{query}");
    }
}

/// Segments are searched apart, so they have to agree on what counts as a match.
#[tokio::test]
async fn a_part_that_is_a_title_never_competes_with_the_whole() {
    let query = terms("attention is all you need transformer");
    let (part_blobs, part) = text_index(&[("Attention Is All You Need", "x")]).await;
    let (whole_blobs, whole) = text_index(&[("Attention is all you need: transformers", "x")]).await;
    let alone = part.stats(&query);
    let stats = alone.clone().merge(&whole.stats(&query));
    assert_eq!(stats, whole.stats(&query).merge(&alone), "in either order");
    assert_eq!(part.search(&part_blobs, &query, &alone, 10, None).await.unwrap().titled.len(), 1);
    assert_eq!(part.search(&part_blobs, &query, &stats, 10, None).await.unwrap().titled.len(), 0);
    assert_eq!(whole.search(&whole_blobs, &query, &stats, 10, None).await.unwrap().titled.len(), 1);
}

#[tokio::test]
async fn a_shared_title_finds_every_document_that_has_it() {
    let docs = [("Deep Learning", "x"), ("deep learning.", "deep deep"), ("Learning", "deep"), ("Deep Learning", "x")];
    let (blobs, index) = text_index(&docs).await;
    assert_eq!(titled(&blobs, &index, "deep learning", None).await, [1, 0, 3], "best first, then in order");

    let query = terms("deep learning");
    let hits = index.search(&blobs, &query, &index.stats(&query), 2, None).await.unwrap();
    assert_eq!(hits.titled.len(), 2, "never more than were asked for");
}

#[tokio::test]
async fn a_filter_applies_to_title_matches() {
    let docs = library();
    let (blobs, index) = text_index(&pairs(&docs)).await;
    let without: RoaringBitmap = (0..500).filter(|row| *row != 321).collect();
    assert_eq!(titled(&blobs, &index, FAMOUS, Some(&without)).await, [0; 0]);
    assert_eq!(titled(&blobs, &index, FAMOUS, Some(&RoaringBitmap::from([3, 321]))).await, [321]);
}

#[tokio::test]
async fn finding_a_title_reads_nothing_more() {
    let docs = library();
    let (blobs, index) = text_index(&pairs(&docs)).await;
    let searches = |query: &'static str| {
        let (blobs, index) = (&blobs, &index);
        async move {
            let before = blobs.calls().len();
            let found = titled(blobs, index, query, None).await.len();
            (found, blobs.calls().len() - before, blobs.calls().last().unwrap().1)
        }
    };
    let (exact, longer) = (searches(FAMOUS).await, searches("generative adversarial networks networks").await);
    assert_eq!((exact.0, longer.0), (1, 0));
    assert_eq!((exact.1, exact.2), (longer.1, longer.2), "the same posting lists in one read");
}

#[tokio::test]
async fn documents_without_a_title_never_match_one() {
    let docs = [("", "cat"), ("?!", "cat"), ("To be or not to be", "cat"), ("cat", "")];
    let (blobs, index) = text_index(&docs).await;
    for query in ["", "?!", "to be or not to be", "unicorn"] {
        assert_eq!(titled(&blobs, &index, query, None).await, [0; 0], "{query}");
    }
    assert_eq!(titled(&blobs, &index, "cat", None).await, [3]);
}

#[tokio::test]
async fn a_title_with_more_terms_than_a_query_may_use_is_still_found() {
    let long: String = (0..MAX_QUERY_TERMS * 2).map(|n| format!("term{n} ")).collect();
    let almost = long.replace("term31", "term32");
    let docs = [(almost.as_str(), long.as_str()), (long.as_str(), "")];
    let (blobs, index) = text_index(&docs).await;
    assert_eq!(titled(&blobs, &index, &long, None).await, [1]);
}

proptest! {
    #[test]
    fn a_title_finds_exactly_the_documents_that_have_it(
        titles in proptest::collection::vec("[ab]( [abc]{1,2}){0,3}", 1..200), other in "[ab]( [abc]{1,2}){0,3}",
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(async {
            let docs: Vec<(&str, &str)> = titles.iter().map(|t| (t.as_str(), "")).collect();
            let (blobs, index) = text_index(&docs).await;
            for title in titles.iter().take(5).chain([&other]) {
                let query = terms(title);
                let hits = index.search(&blobs, &query, &index.stats(&query), docs.len(), None).await.unwrap();
                let found: Vec<u32> = hits.titled.iter().map(|h| h.row).collect();
                let same = |t: &&String| !query.is_empty() && terms(t) == query;
                let want: Vec<u32> = (0..).zip(&titles).filter(|(_, t)| same(t)).map(|(row, _)| row).collect();
                prop_assert_eq!(found, want, "{}", title);
            }
            Ok(())
        })?;
    }
}
