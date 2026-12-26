//! Picks papers by hashing their ids.
//!
//! The sample is the `n` papers with the smallest hashes, so a smaller sample
//! is always contained in a larger one. Queries are the papers with the largest
//! hashes, which keeps them out of every sample that leaves them room.

use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};

pub const RULE: &str = "the N papers with the smallest SHA-256(id), first 128 bits compared as a big-endian integer; \
                        output keeps the order of the source file";
pub const QUERY_RULE: &str = "titles of the Q papers with the largest SHA-256(id), which are never in the sample";

/// 128 bits, so equal hashes mean equal ids for any realistic number of papers.
pub fn id_hash(id: &str) -> u128 {
    let digest = Sha256::digest(id.as_bytes());
    let mut high = [0; 16];
    high.copy_from_slice(&digest[..16]);
    u128::from_be_bytes(high)
}

/// Line numbers to keep, ascending.
#[derive(Debug, PartialEq, Eq)]
pub struct Selection {
    pub docs: Vec<u32>,
    pub queries: Vec<u32>,
    pub duplicates: u64,
}

/// `papers` holds the id hash and line number of every usable record. When an id
/// appears twice, the earlier line wins.
pub fn select(mut papers: Vec<(u128, u32)>, limit: Option<usize>, queries: usize) -> Result<Selection> {
    let total = papers.len();
    papers.sort_unstable();
    papers.dedup_by_key(|p| p.0);
    let available = papers.len().saturating_sub(queries);
    let limit = limit.unwrap_or(available);
    ensure!(limit > 0, "nothing to select: {} distinct papers, {queries} reserved as queries", papers.len());
    ensure!(limit <= available, "asked for {limit} papers, but only {available} remain besides {queries} queries");

    let lines = |part: &[(u128, u32)]| {
        let mut lines: Vec<u32> = part.iter().map(|p| p.1).collect();
        lines.sort_unstable();
        lines
    };
    Ok(Selection {
        docs: lines(&papers[..limit]),
        queries: lines(&papers[papers.len() - queries..]),
        duplicates: (total - papers.len()) as u64,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn papers(n: u32) -> Vec<(u128, u32)> {
        (0..n).map(|i| (id_hash(&format!("{:04}.{:05}", i / 100, i)), i)).collect()
    }

    #[test]
    fn the_hash_is_pinned() {
        // Computed with Python's hashlib. If this changes, published samples do too.
        assert_eq!(id_hash("0704.0001"), 74051501398983037673524043929924419788);
    }

    #[test]
    fn the_same_limit_always_gives_the_same_papers() {
        let shuffled: Vec<_> = papers(5000).into_iter().rev().collect();
        assert_eq!(select(papers(5000), Some(700), 50).unwrap(), select(shuffled, Some(700), 50).unwrap());
    }

    #[test]
    fn a_small_sample_is_a_subset_of_a_large_one() {
        let of = |n| select(papers(5000), Some(n), 50).unwrap().docs.into_iter().collect::<HashSet<_>>();
        let (small, large) = (of(100), of(1000));
        assert_eq!((small.len(), large.len()), (100, 1000));
        assert!(small.is_subset(&large));
    }

    #[test]
    fn queries_do_not_depend_on_the_limit_and_are_never_in_the_sample() {
        let small = select(papers(5000), Some(100), 50).unwrap();
        let full = select(papers(5000), None, 50).unwrap();
        assert_eq!(small.queries, full.queries);
        assert_eq!(full.docs.len(), 4950);
        assert!(full.queries.iter().all(|q| full.docs.binary_search(q).is_err()));
    }

    #[test]
    fn a_repeated_id_is_counted_and_kept_once() {
        let h = id_hash("0704.0001");
        let picked = select(vec![(h, 9), (id_hash("x"), 5), (h, 3)], None, 0).unwrap();
        assert_eq!(picked, Selection { docs: vec![3, 5], queries: vec![], duplicates: 1 });
    }

    #[test]
    fn asking_for_too_many_papers_is_an_error() {
        assert!(select(papers(100), Some(60), 50).is_err());
        assert!(select(papers(10), None, 10).is_err());
    }
}
