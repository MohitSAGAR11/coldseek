use coldseek_text::fuse;

#[test]
fn sums_reciprocal_ranks_over_lists() {
    let fused = fuse(&[vec!["a", "b"], vec!["b", "c"]]);
    let expected = [("b", 1.0 / 62.0 + 1.0 / 61.0), ("a", 1.0 / 61.0), ("c", 1.0 / 62.0)];
    assert_eq!(fused.len(), 3);
    for ((key, score), (want_key, want_score)) in fused.iter().zip(expected) {
        assert_eq!(*key, want_key);
        assert!((score - want_score as f32).abs() < 1e-7);
    }
}

#[test]
fn ties_are_broken_by_key_whatever_the_list_order() {
    let forward = fuse(&[vec![3u32, 1], vec![1, 3], vec![2]]);
    let backward = fuse(&[vec![2u32], vec![1, 3], vec![3, 1]]);
    assert_eq!(forward, backward);
    assert_eq!(forward.iter().map(|(k, _)| *k).collect::<Vec<_>>(), vec![1, 3, 2]);
}

#[test]
fn a_key_repeated_in_one_list_counts_once_at_its_best_rank() {
    assert_eq!(fuse(&[vec!["a", "a", "b"]]), vec![("a", 1.0 / 61.0), ("b", 1.0 / 63.0)]);
}

#[test]
fn nothing_in_nothing_out() {
    assert!(fuse::<u32>(&[]).is_empty());
    assert!(fuse::<u32>(&[vec![], vec![]]).is_empty());
}
