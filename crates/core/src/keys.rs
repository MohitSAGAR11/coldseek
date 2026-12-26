//! Object key layout. Every key in the bucket is built here.

use crate::{Error, Result};

const MAX_NAMESPACE: usize = 64;

/// A validated namespace name. Restricting the alphabet here is what makes path
/// traversal through user-supplied names impossible.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Namespace(String);

impl Namespace {
    pub fn new(name: &str) -> Result<Self> {
        let ok = !name.is_empty()
            && name.len() <= MAX_NAMESPACE
            && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if ok { Ok(Self(name.into())) } else { Err(Error::invalid("namespace must be 1-64 of a-z, 0-9 and '-'")) }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn manifest(&self) -> String {
        format!("ns/{}/manifest.json", self.0)
    }
    /// Zero-padded, so a listing sorts in commit order.
    pub fn wal(&self, seq: u64) -> String {
        format!("ns/{}/wal/{seq:020}", self.0)
    }
    pub fn segment_file(&self, segment: &str, file: &str) -> String {
        format!("ns/{}/segments/{segment}/{file}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traversal_and_odd_names_are_rejected() {
        for bad in ["", "..", "a/b", "A", "a b", "a%2f", &"x".repeat(65)] {
            assert!(Namespace::new(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(Namespace::new("arxiv-1m").is_ok());
    }

    #[test]
    fn wal_keys_sort_in_commit_order() {
        let ns = Namespace::new("a").unwrap();
        assert!(ns.wal(9) < ns.wal(10));
    }
}
