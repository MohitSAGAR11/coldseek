//! Cuts oversized clusters in two until every part is small enough.

use super::mean;
use crate::Matrix;
use crate::simd::dot_f32;

const REFINEMENTS: usize = 4;

/// Every part has at most `cap` rows, in ascending order. Each cut leaves at least
/// a third of the rows on either side, so the number of parts stays bounded even
/// for identical rows, which no distance can separate.
pub fn to_size(vectors: &Matrix, rows: Vec<u32>, cap: usize) -> Vec<Vec<u32>> {
    let mut done = Vec::new();
    let mut pending = vec![rows];
    while let Some(rows) = pending.pop() {
        if rows.len() <= cap.max(1) {
            done.push(rows);
            continue;
        }
        let (left, right) = halve(vectors, &rows);
        pending.push(right);
        pending.push(left);
    }
    done
}

/// Two-means along the line between the two halves. Needs at least two rows.
fn halve(vectors: &Matrix, rows: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let row = |r: u32| vectors.row(r as usize);
    let center = mean(vectors, rows);
    let mut left = row(farthest(vectors, rows, &center)).to_vec();
    let mut right = row(farthest(vectors, rows, &left)).to_vec();
    let mut order: Vec<(f32, u32)> = Vec::new();
    let mut cut = rows.len() / 2;
    let smallest = (rows.len() / 3).max(1);
    for _ in 0..REFINEMENTS {
        let axis: Vec<f32> = right.iter().zip(&left).map(|(r, l)| r - l).collect();
        let middle = (dot_f32(&right, &right) - dot_f32(&left, &left)) / 2.0;
        order = rows.iter().map(|r| (dot_f32(row(*r), &axis) - middle, *r)).collect();
        order.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        // Prefer the natural gap between the halves, unless it is too lopsided.
        let natural = order.partition_point(|(side, _)| *side < 0.0);
        cut = natural.clamp(smallest, rows.len() - smallest);
        let ids: Vec<u32> = order.iter().map(|(_, r)| *r).collect();
        (left, right) = (mean(vectors, &ids[..cut]), mean(vectors, &ids[cut..]));
    }
    let sorted = |part: &[(f32, u32)]| {
        let mut ids: Vec<u32> = part.iter().map(|(_, r)| *r).collect();
        ids.sort_unstable();
        ids
    };
    (sorted(&order[..cut]), sorted(&order[cut..]))
}

fn farthest(vectors: &Matrix, rows: &[u32], from: &[f32]) -> u32 {
    let mut best = (f32::NEG_INFINITY, rows[0]);
    for r in rows {
        let x = vectors.row(*r as usize);
        let distance = dot_f32(x, x) - 2.0 * dot_f32(x, from);
        if distance > best.0 {
            best = (distance, *r);
        }
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_groups_are_cut_at_the_gap_between_them() {
        let mut data = Vec::new();
        for i in 0..100u8 {
            let side = if i % 5 < 2 { 1.0 } else { -1.0 };
            data.extend([side, f32::from(i) * 1e-3]);
        }
        let m = Matrix { dim: 2, data };
        let mut parts = to_size(&m, (0..100).collect(), 60);
        parts.sort_by_key(Vec::len);
        assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), vec![40, 60]);
        assert!(parts[0].iter().all(|r| r % 5 < 2));
    }

    #[test]
    fn parts_stay_large_even_when_one_row_is_an_outlier() {
        let mut data = [1.0, 0.0].repeat(99);
        data.extend([-1.0, 0.0]);
        let m = Matrix { dim: 2, data };
        let parts = to_size(&m, (0..100).collect(), 50);
        assert!(parts.iter().all(|p| p.len() >= 50 / 3 && p.len() <= 50), "{:?}", parts.iter().map(Vec::len));
    }
}
