use coldseek_text::{TEXT_SHARE, fuse_scores, titles_first};
use proptest::prelude::*;

/// Lists that are as long as they may get, so unlisted documents may exist.
const FULL: usize = 0;

fn keys<K: Clone>(fused: &[(K, f32)]) -> Vec<K> {
    fused.iter().map(|(key, _)| key.clone()).collect()
}

#[test]
fn adds_up_each_score_as_a_share_of_its_lists_range() {
    let vector = [("a", 0.8), ("b", 0.7), ("c", 0.4)];
    let text = [("b", 30.0), ("d", 25.0), ("e", 10.0)];
    let fused = fuse_scores(&vector, &text, FULL, 0.6);
    // a: 0.4 * 1, b: 0.4 * 0.75 + 0.6 * 1, d: 0.6 * 0.75
    let expected = [("b", 0.9), ("d", 0.45), ("a", 0.4), ("c", 0.0), ("e", 0.0)];
    assert_eq!(fused.len(), expected.len());
    for ((key, score), (want_key, want)) in fused.iter().zip(expected) {
        assert_eq!(*key, want_key);
        assert!((score - want).abs() < 1e-6, "{key}: {score}, expected {want}");
    }
}

#[test]
fn the_best_of_both_lists_scores_one() {
    let fused = fuse_scores(&[("a", 0.5), ("b", 0.1)], &[("a", 3.0), ("c", 1.0)], FULL, TEXT_SHARE);
    assert_eq!(fused[0], ("a", 1.0));
}

#[test]
fn a_keyword_match_that_stands_out_beats_two_middling_ranks() {
    // The case that rank fusion got wrong: `exact` holds the very sentence that
    // was searched for, but the vector search ranks it low.
    let vector = [("near", 0.62), ("other", 0.61), ("exact", 0.45), ("last", 0.40)];
    let text = [("exact", 75.0), ("near", 24.0), ("other", 23.0), ("last", 20.0)];
    assert_eq!(fuse_scores(&vector, &text, FULL, TEXT_SHARE)[0].0, "exact");
}

#[test]
fn when_every_match_is_listed_the_last_one_still_counts() {
    // Three of at most 60: no other document contains any query word.
    let (vector, text) = ([("x", 0.3), ("y", 0.2)], [("a", 9.0), ("b", 8.0), ("c", 6.0)]);
    let complete = fuse_scores(&vector, &text, 60, 0.6);
    assert_eq!(keys(&complete), ["a", "b", "c", "x", "y"]);
    assert!((complete[2].1 - 0.6 * 6.0 / 9.0).abs() < 1e-6);
    // A full list may leave out documents that score as much as its last one.
    assert_eq!(fuse_scores(&vector, &text, 3, 0.6)[3], ("c", 0.0));
}

#[test]
fn equal_scores_all_count_as_the_best() {
    assert_eq!(fuse_scores(&[], &[("b", 2.0), ("a", 2.0)], FULL, 0.6), [("a", 0.6), ("b", 0.6)]);
}

#[test]
fn an_empty_list_leaves_the_order_of_the_other() {
    let list = [("c", 0.9), ("a", 0.5), ("b", 0.1)];
    assert_eq!(keys(&fuse_scores(&list, &[], 60, TEXT_SHARE)), ["c", "a", "b"]);
    assert_eq!(keys(&fuse_scores(&[], &list, 60, TEXT_SHARE)), ["c", "a", "b"]);
    assert!(fuse_scores::<u32>(&[], &[], 60, TEXT_SHARE).is_empty());
}

fn ranking() -> impl Strategy<Value = Vec<(u32, f32)>> {
    proptest::collection::btree_map(0u32..40, 1u16..1000, 0..30).prop_map(|scores| {
        let mut list: Vec<_> = scores.into_iter().map(|(key, score)| (key, f32::from(score))).collect();
        list.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        list
    })
}

proptest! {
    #[test]
    fn every_document_appears_once_sorted_with_a_score_from_zero_to_one(
        vector in ranking(), text in ranking(), depth in 0usize..40,
    ) {
        let fused = fuse_scores(&vector, &text, depth, TEXT_SHARE);
        let mut found = keys(&fused);
        found.sort_unstable();
        let mut expected: Vec<u32> = keys(&vector).into_iter().chain(keys(&text)).collect();
        expected.sort_unstable();
        expected.dedup();
        prop_assert_eq!(found, expected);
        prop_assert!(fused.is_sorted_by(|a, b| a.1 > b.1 || (a.1 == b.1 && a.0 < b.0)));
        prop_assert!(fused.iter().all(|(_, score)| (0.0..=1.0).contains(score)));
    }

    /// BM25 scores grow with the corpus and the length of the query. That alone
    /// must not change the balance between the lists.
    #[test]
    fn the_scale_of_keyword_scores_does_not_matter(vector in ranking(), text in ranking(), depth in 0usize..40) {
        let doubled: Vec<_> = text.iter().map(|(key, score)| (*key, score * 2.0)).collect();
        prop_assert_eq!(fuse_scores(&vector, &text, depth, TEXT_SHARE), fuse_scores(&vector, &doubled, depth, TEXT_SHARE));
    }
}

#[test]
fn title_matches_come_first_and_the_rest_keeps_its_order_and_scores() {
    let ranked = vec![("a", 0.9), ("b", 0.8), ("c", 0.7), ("d", 0.1)];
    let titled = [("x", 30.0), ("c", 20.0)];
    let all = titles_first(&titled, ranked.clone());
    assert_eq!(all.iter().map(|(key, _)| *key).collect::<Vec<_>>(), ["x", "c", "a", "b", "d"]);
    assert!(all.is_sorted_by(|a, b| a.1 > b.1), "a better place means a higher score: {all:?}");
    assert_eq!(all[2..], [ranked[0], ranked[1], ranked[3]]);
}

#[test]
fn without_a_title_match_nothing_changes() {
    let ranked = vec![("a", 0.9), ("b", 0.8)];
    assert_eq!(titles_first(&[], ranked.clone()), ranked);
    assert_eq!(titles_first(&[("a", 2.0)], vec![]), [("a", 2.0)]);
}
