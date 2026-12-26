//! The BM25 formula, shared by the index and the unindexed tail.
//!
//! ```text
//! idf(t)      = ln(1 + (N - df + 0.5) / (df + 0.5))
//! score(t, d) = idf * tf * (k1 + 1) / (tf + k1 * (1 - b + b * len / avg_len))
//! ```
//!
//! A title term counts as `TITLE_WEIGHT` body terms, both in `tf` and in the
//! document length. A document therefore scores exactly as if its title were
//! written that many times at the start of its body (BM25F with one shared `b`).

use std::collections::HashMap;

use crate::{CorpusStats, tokenize::for_each_term};

pub const K1: f64 = 1.2;
pub const B: f64 = 0.75;
pub const TITLE_WEIGHT: u32 = 3;

/// Only this many distinct terms of a query are used: the ones with the highest
/// weight, so the rarest. This bounds what one query can fetch: the 16
/// commonest terms of 100,000 arXiv papers take 401 KB together, and posting
/// lists grow in proportion to the corpus. The choice depends only on the query
/// and the corpus statistics, so every segment and the tail make the same one.
pub const MAX_QUERY_TERMS: usize = 16;

/// Keeps a query of one word pasted many times inside `Points`.
const MAX_REPEATS: u32 = 1 << 16;

/// A score in units of 2^-32. Integer sums do not depend on the order of the
/// terms, which pruning changes from document to document. That is what makes a
/// pruned score equal the exhaustive one bit for bit.
pub(crate) type Points = u64;

const POINT: f64 = (1u64 << 32) as f64;

pub(crate) fn to_score(points: Points) -> f32 {
    (points as f64 / POINT) as f32
}

/// Points that are sure to give a lower score than `score`. Slightly fewer than
/// necessary, to stay clear of the rounding in `to_score`.
pub(crate) fn points_below(score: f32) -> Points {
    (f64::from(score) * (1.0 - 1e-6) * POINT) as Points
}

/// Document length in one byte: exact below 64, then 16 steps per doubling, so
/// at most about 3% off. The tail uses the same rounding as the index.
pub(crate) fn encode_length(length: u32) -> u8 {
    const LARGEST: u32 = (1 << 18) - 1;
    let length = length.min(LARGEST);
    if length < 64 {
        return length as u8;
    }
    let exponent = length.ilog2();
    (64 + (exponent - 6) * 16 + ((length >> (exponent - 4)) & 15)) as u8
}

/// The middle of the range of lengths that share `code`.
fn decode_length(code: u8) -> u32 {
    let code = u32::from(code);
    if code < 64 {
        return code;
    }
    let (doublings, step) = ((code - 64) / 16, (code - 64) % 16);
    ((16 + step) << (doublings + 2)) + (1 << (doublings + 1))
}

pub(crate) struct Scorer {
    average_length: f64,
    /// `1 / norm`, where `norm = k1 * (1 - b + b * len / avg_len)`, for each
    /// length code.
    inverse_norm: [f64; 256],
}

/// The best `tf / (tf + norm)` in a block of postings, under the average length
/// of the segment it is stored in, rounded up to 16 bits.
///
/// It bounds the block under any other average too. With a smaller average every
/// norm grows and every score falls, so the bound still holds. With an average
/// `1/r` times as large, a norm shrinks to no less than `r` times itself, which
/// `Scorer::bound` accounts for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Peak(pub(crate) u16);

impl Scorer {
    pub(crate) fn new(docs: u64, tokens: u64) -> Self {
        let average_length = if tokens == 0 { 1.0 } else { tokens as f64 / docs.max(1) as f64 };
        let norm = |code: usize| K1 * (1.0 - B + B * f64::from(decode_length(code as u8)) / average_length);
        Self { average_length, inverse_norm: std::array::from_fn(|code| 1.0 / norm(code)) }
    }

    /// The highest of `(tf, length code)` pairs, scored by the segment's own
    /// statistics. The extra step on top covers every rounding error.
    pub(crate) fn peak(&self, postings: impl Iterator<Item = (u32, u8)>) -> Peak {
        let share = |(tf, code): (u32, u8)| 1.0 - 1.0 / (1.0 + f64::from(tf) * self.inverse_norm[usize::from(code)]);
        let best = postings.map(share).fold(0.0, f64::max);
        Peak(((best * f64::from(u16::MAX)).ceil() as u16).saturating_add(1))
    }

    /// The most points a posting under `peak` can earn, where `segment` is the
    /// scorer `peak` was made with.
    pub(crate) fn bound(&self, weight: f64, peak: Peak, segment: &Self) -> Points {
        let share = f64::from(peak.0) / f64::from(u16::MAX);
        let shrink = (segment.average_length / self.average_length).min(1.0);
        // As in `points`, no match is worth nothing.
        ((weight * share / (share + shrink * (1.0 - share)) * POINT) as Points).max(1)
    }

    /// `weight - weight / (1 + tf / norm)` is the textbook fraction rearranged.
    /// Every step of it is monotonic even after rounding, so a larger `tf` or a
    /// smaller length can never give fewer points.
    pub(crate) fn points(&self, weight: f64, tf: u32, length_code: u8) -> Points {
        let inverse = self.inverse_norm[usize::from(length_code)];
        // At least one point, so that a match is never mistaken for no match.
        (((weight - weight / (1.0 + f64::from(tf) * inverse)) * POINT) as Points).max(1)
    }
}

/// A query term and everything in its score that does not depend on a document.
#[derive(Debug)]
pub(crate) struct WeightedTerm<'a> {
    pub(crate) term: &'a str,
    pub(crate) weight: f64,
}

/// The distinct terms worth looking up, heaviest first. A repeated term weighs
/// more, once per repetition. Terms absent from `stats` occur nowhere.
pub(crate) fn plan_query<'a>(terms: &'a [String], stats: &CorpusStats) -> Vec<WeightedTerm<'a>> {
    let mut repeats: HashMap<&str, u32> = HashMap::new();
    for term in terms {
        *repeats.entry(term).or_default() += 1;
    }
    let mut plan: Vec<_> = repeats
        .into_iter()
        .filter_map(|(term, count)| {
            let df = stats.doc_freq.get(term).copied().filter(|df| *df > 0)? as f64;
            let docs = (stats.docs as f64).max(df);
            let idf = (1.0 + (docs - df + 0.5) / (df + 0.5)).ln();
            Some(WeightedTerm { term, weight: idf * (K1 + 1.0) * f64::from(count.min(MAX_REPEATS)) })
        })
        .collect();
    plan.sort_by(|a, b| b.weight.total_cmp(&a.weight).then(a.term.cmp(b.term)));
    plan.truncate(MAX_QUERY_TERMS);
    plan
}

/// Feeds every term of a document to `visit` with its weight. Returns the
/// weighted length.
pub(crate) fn for_each_weighted_term((title, body): (&str, &str), mut visit: impl FnMut(&str, u32)) -> u32 {
    let mut length = 0u32;
    for (text, weight) in [(title, TITLE_WEIGHT), (body, 1)] {
        for_each_term(text, |term| {
            length = length.saturating_add(weight);
            visit(term, weight);
        });
    }
    length
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn length_codes_are_ordered_and_stable() {
        for code in 0..=255u8 {
            assert_eq!(encode_length(decode_length(code)), code);
            assert!(code == 0 || decode_length(code) > decode_length(code - 1));
        }
        assert_eq!(encode_length(u32::MAX), 255);
    }

    proptest! {
        #[test]
        fn fewer_points_than_the_floor_always_score_lower(points in 1u64..1 << 50, fewer in 1u64..1000) {
            let score = to_score(points);
            let below = points_below(score).saturating_sub(fewer);
            prop_assert!(to_score(below) < score);
        }

        #[test]
        fn length_rounding_stays_within_a_few_percent(length in 0u32..250_000) {
            let error = f64::from(decode_length(encode_length(length))) - f64::from(length);
            prop_assert!(error.abs() <= f64::from(length) * 0.032);
        }

        #[test]
        fn more_occurrences_or_a_shorter_document_never_score_less(
            tf in 1u32..100_000, code in 1u8..=255, weight in 0.0f64..1e6, tokens in 0u64..1_000_000_000,
        ) {
            let scorer = Scorer::new(1000, tokens);
            let here = scorer.points(weight, tf, code);
            prop_assert!(scorer.points(weight, tf + 1, code) >= here);
            prop_assert!(scorer.points(weight, u32::MAX, code) >= here);
            prop_assert!(scorer.points(weight, tf, code - 1) >= here);
        }

        #[test]
        fn a_peak_bounds_its_block_under_any_statistics(
            postings in proptest::collection::vec((prop_oneof![1u32..8, 1u32..=u32::MAX], any::<u8>()), 1..20),
            weight in prop_oneof![1e-12f64..1e-9, 1e-6f64..1e6], own in 0u64..1_000_000, other in prop_oneof![0u64..1_000_000, 0u64..1_000_000_000],
        ) {
            let (segment, query) = (Scorer::new(1000, own), Scorer::new(1000, other));
            let peak = segment.peak(postings.iter().copied());
            let bound = query.bound(weight, peak, &segment);
            let best = postings.iter().map(|(tf, code)| query.points(weight, *tf, *code)).max().unwrap();
            prop_assert!(best <= bound, "{} > {}", best, bound);
            if own == other {
                prop_assert!(bound as f64 <= best as f64 + weight * POINT * 5e-5 + 1.0, "{} is far above {}", bound, best);
            }
        }
    }
}
