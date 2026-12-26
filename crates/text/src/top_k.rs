//! Finds the best rows without scoring every posting (block-max MaxScore).
//!
//! Rows are split into fixed windows. For each window, the block peaks give an
//! upper bound on what any row in it can score. Windows are visited from the
//! most to the least promising, and the search ends at the first one that cannot
//! improve the result. Segments are ordered by vector cluster, so good matches
//! sit close together and raise the bar early.
//!
//! Inside a window, terms too weak to lift a row into the result on their own
//! are not walked. They are only looked up for rows the other terms found, and
//! only while such a row could still make it.

use std::{cmp::Ordering, collections::BinaryHeap};

use coldseek_core::{Result, ScoredRow};
use roaring::RoaringBitmap;

use crate::{
    bm25::{Points, points_below, to_score},
    postings::{PostingList, Segment},
};

/// Smaller windows have tighter bounds, but blocks that reach over several are
/// decoded again for each. On 100,000 arXiv papers, 4096 rows were at least as
/// fast as 512. The point totals of a window fit a 32 KB L1 cache.
const WINDOW: u32 = 4096;

/// Ordered so that the worst row is the greatest, and sits on top of a max-heap.
struct Ranked(ScoredRow);

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        ScoredRow::best_first(&self.0, &other.0)
    }
}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Ranked {}

/// The best `k` rows so far.
struct Best {
    k: usize,
    heap: BinaryHeap<Ranked>,
    /// Fewer points than this are sure to be too few. Most rows fail this cheap
    /// first test.
    floor: Points,
}

impl Best {
    /// Whether a row at `row` or later, with at most `points`, could still enter.
    /// Compares exactly what the final sort compares, ties included.
    fn admits(&self, points: Points, row: u32) -> bool {
        if points < self.floor {
            return false;
        }
        let candidate = ScoredRow { row, score: to_score(points) };
        self.heap.len() < self.k || self.heap.peek().is_some_and(|worst| Ranked(candidate) < *worst)
    }

    fn offer(&mut self, points: Points, row: u32) {
        if self.admits(points, row) {
            if self.heap.len() == self.k {
                self.heap.pop();
            }
            self.heap.push(Ranked(ScoredRow { row, score: to_score(points) }));
            if self.heap.len() == self.k {
                self.floor = self.heap.peek().map_or(0, |worst| points_below(worst.0.score));
            }
        }
    }
}

pub(crate) fn top_k(
    segment: &Segment,
    lists: &mut [PostingList],
    k: usize,
    allow: Option<&RoaringBitmap>,
) -> Result<Vec<ScoredRow>> {
    let bounds: Vec<_> = lists.iter().map(|list| window_bounds(segment, list)).collect();
    let windows = segment.rows().div_ceil(WINDOW) as usize;
    let mut order: Vec<(Points, u32)> = (0..windows).map(|w| bounds.iter().map(|b| b[w]).sum()).zip(0..).collect();
    order.retain(|(bound, _)| *bound > 0);
    order.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));

    let mut best = Best { k, heap: BinaryHeap::new(), floor: 0 };
    let mut scratch = Window::new(segment);
    for (bound, w) in order {
        let start = w * WINDOW;
        if !best.admits(bound, start) {
            break;
        }
        let end = start.saturating_add(WINDOW).min(segment.rows());
        if allow.is_some_and(|allow| allow.range_cardinality(start..end) == 0) {
            continue;
        }
        let mut terms: Vec<_> =
            lists.iter_mut().zip(&bounds).map(|(list, b)| (b[w as usize], list)).filter(|(b, _)| *b > 0).collect();
        terms.sort_unstable_by_key(|(bound, _)| *bound);
        scratch.score(start..end, &mut terms, allow, &mut best)?;
    }
    Ok(best.heap.into_sorted_vec().into_iter().map(|ranked| ranked.0).collect())
}

/// The most points `list` can add to any row of each window.
fn window_bounds(segment: &Segment, list: &PostingList) -> Vec<Points> {
    let mut bounds = vec![0; segment.rows().div_ceil(WINDOW) as usize];
    if list.is_whole() {
        for (i, row) in list.rows().iter().enumerate() {
            let window = &mut bounds[(row / WINDOW) as usize];
            *window = list.points(segment, i).max(*window);
        }
        return bounds;
    }
    for block in 0..list.block_count() {
        let (first, last) = (list.first_row(block) / WINDOW, list.last_row(block) / WINDOW);
        for window in &mut bounds[first as usize..=last as usize] {
            *window = list.bound(block).max(*window);
        }
    }
    bounds
}

/// Scratch space for one window, reused by the next.
struct Window<'a> {
    segment: &'a Segment<'a>,
    points: Vec<Points>,
    /// One bit per row that some walked term contains.
    hits: Vec<u64>,
}

impl<'a> Window<'a> {
    fn new(segment: &'a Segment<'a>) -> Self {
        Self { segment, points: vec![0; WINDOW as usize], hits: vec![0; WINDOW.div_ceil(64) as usize] }
    }

    /// `terms` come with their bound in this window, weakest first.
    fn score(
        &mut self,
        rows: std::ops::Range<u32>,
        terms: &mut [(Points, &mut PostingList)],
        allow: Option<&RoaringBitmap>,
        best: &mut Best,
    ) -> Result<()> {
        // reach[i] is the most that terms 0..i can add up to.
        let reach: Vec<Points> = std::iter::once(0)
            .chain(terms.iter().scan(0, |sum, (bound, _)| {
                *sum += bound;
                Some(*sum)
            }))
            .collect();
        let weak = reach.iter().skip(1).take_while(|sum| !best.admits(**sum, rows.start)).count();
        let (weak_terms, strong_terms) = terms.split_at_mut(weak);
        for (_, list) in strong_terms {
            self.add_all(&rows, list)?;
        }
        for word in 0..self.hits.len() {
            let mut bits = std::mem::take(&mut self.hits[word]);
            while bits != 0 {
                let slot = word * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let row = rows.start + slot as u32;
                let points = std::mem::take(&mut self.points[slot]);
                if allow.is_none_or(|allow| allow.contains(row))
                    && let Some(total) = self.complete(row, points, weak_terms, &reach, best)?
                {
                    best.offer(total, row);
                }
            }
        }
        Ok(())
    }

    fn add_all(&mut self, rows: &std::ops::Range<u32>, list: &mut PostingList) -> Result<()> {
        let Some(first) = list.block_of(rows.start) else { return Ok(()) };
        for block in first..list.block_count() {
            if list.first_row(block) >= rows.end {
                break;
            }
            list.load(block)?;
            let from = list.rows().partition_point(|row| *row < rows.start);
            for (i, row) in list.rows().iter().enumerate().skip(from).take_while(|(_, row)| **row < rows.end) {
                let slot = (row - rows.start) as usize;
                self.points[slot] += list.points(self.segment, i);
                self.hits[slot / 64] |= 1 << (slot % 64);
            }
        }
        Ok(())
    }

    /// Adds the weak terms to a row, strongest first. `None` as soon as the row
    /// cannot make it, before decoding a block whenever its summary shows that.
    fn complete(
        &self,
        row: u32,
        mut points: Points,
        weak: &mut [(Points, &mut PostingList)],
        reach: &[Points],
        best: &Best,
    ) -> Result<Option<Points>> {
        for (i, (_, list)) in weak.iter_mut().enumerate().rev() {
            if !best.admits(points + reach[i + 1], row) {
                return Ok(None);
            }
            let Some(block) = list.block_of(row) else { continue };
            if !list.is_loaded(block) {
                if !best.admits(points + reach[i] + list.bound(block), row) {
                    return Ok(None);
                }
                list.load(block)?;
            }
            if let Ok(at) = list.rows().binary_search(&row) {
                points += list.points(self.segment, at);
            }
        }
        Ok(Some(points))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bm25::Scorer, codec::put_block, dict::*};

    const ROWS: u32 = 200_000;

    fn scorer() -> Scorer {
        Scorer::new(ROWS.into(), u64::from(ROWS) * 50)
    }

    /// The posting list of a term with frequency 1 in the given rows, together
    /// with the dictionary that describes it.
    fn list(rows: &[u32]) -> (Dict, Vec<u8>) {
        let mut data = Vec::new();
        let mut blocks = Vec::new();
        let mut next = 0;
        for block in rows.chunks(128) {
            put_block(&mut data, next, block, &vec![1; block.len()]);
            next = block[block.len() - 1] + 1;
            blocks.push(BlockInfo { last_row: next - 1, peak: scorer().peak([(1, 50)].into_iter()) });
        }
        let mut writer = DictWriter::new(ROWS);
        writer.add_cold("t", rows.len() as u32, &data, &blocks).unwrap();
        let s = writer.finish();
        let dict = Dict::open(s.index.into(), s.pages.into(), s.blocks.into(), ROWS, data.len() as u64).unwrap();
        (dict, data)
    }

    #[test]
    fn a_common_term_is_mostly_skipped_next_to_a_rare_one() {
        let common: Vec<u32> = (0..ROWS).step_by(4).collect();
        let rare: Vec<u32> = (0..ROWS).step_by(4000).collect();
        let lengths = vec![50; ROWS as usize];
        let open = |rows: &[u32], weight| {
            let (dict, data) = list(rows);
            let info = dict.find("t").unwrap().unwrap();
            let segment = Segment { dict: &dict, lengths: &lengths, scorer: scorer(), own: scorer() };
            PostingList::open(&segment, &info, weight, data.into()).unwrap()
        };
        let mut lists = [open(&common, 1.0), open(&rare, 9.0)];
        let (dict, _) = list(&rare);
        let segment = Segment { dict: &dict, lengths: &lengths, scorer: scorer(), own: scorer() };

        let hits = top_k(&segment, &mut lists, 3, None).unwrap();

        assert_eq!(hits.iter().map(|h| h.row).collect::<Vec<_>>(), (0..3).map(|i| i * 4000).collect::<Vec<_>>());
        let decoded = lists[0].decoded;
        assert!(decoded * 5 < common.len(), "decoded {decoded} of {} postings", common.len());
    }
}
