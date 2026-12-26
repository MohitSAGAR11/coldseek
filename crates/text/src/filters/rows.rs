//! A set of rows in as few bytes as is practical.
//!
//! ```text
//! 0, roaring bitmap                   (portable format)
//! count:varint, count * gap:varint    for up to 64 rows
//! ```
//!
//! Most distinct category combinations belong to a handful of papers, and a
//! roaring bitmap spends at least 18 bytes on the first of them.

use coldseek_core::Result;
use roaring::RoaringBitmap;

use crate::codec::{Reader, corrupt, put_varint};

const FEW: usize = 64;

/// `rows` must be ascending and free of duplicates.
pub(super) fn put_rows(out: &mut Vec<u8>, rows: &[u32]) {
    if (1..=FEW).contains(&rows.len()) {
        put_varint(out, rows.len() as u64);
        let mut next = 0;
        for row in rows {
            put_varint(out, u64::from(row - next));
            next = row + 1;
        }
        return;
    }
    out.push(0);
    // Run compression stays off. On 100,000 arXiv papers in date order it saved
    // 5% of the file and made a year range about 100 times slower to evaluate.
    let bitmap: RoaringBitmap = rows.iter().copied().collect();
    // Writing to a Vec has no way to fail.
    let _ = bitmap.serialize_into(&mut *out);
}

/// Checks that every row is below `limit`.
pub(super) fn read_rows(data: &[u8], limit: u32) -> Result<RoaringBitmap> {
    let mut reader = Reader::new(data);
    let count = reader.varint()?;
    if count == 0 {
        let bitmap = RoaringBitmap::deserialize_from(reader.take(reader.remaining())?)
            .map_err(|e| corrupt(&format!("bitmap: {e}")))?;
        if bitmap.max().is_some_and(|row| row >= limit) {
            return Err(corrupt("bitmap row out of bounds"));
        }
        return Ok(bitmap);
    }
    let mut bitmap = RoaringBitmap::new();
    let mut next = 0u64;
    for _ in 0..count {
        let row = next.saturating_add(reader.varint()?);
        if row >= u64::from(limit) {
            return Err(corrupt("bitmap row out of bounds"));
        }
        bitmap.insert(row as u32);
        next = row + 1;
    }
    Ok(bitmap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn rows_round_trip_in_both_encodings(rows in proptest::collection::btree_set(0u32..200_000, 0..200)) {
            let rows: Vec<u32> = rows.into_iter().collect();
            let mut out = Vec::new();
            put_rows(&mut out, &rows);
            prop_assert_eq!(read_rows(&out, 200_000).unwrap().iter().collect::<Vec<_>>(), rows.clone());
            if let Some(last) = rows.last() {
                prop_assert!(read_rows(&out, *last).is_err());
            }
        }

        #[test]
        fn garbage_never_panics(data in proptest::collection::vec(any::<u8>(), 0..200), damage in any::<(usize, u8)>()) {
            let _ = read_rows(&data, 1000);
            let mut bitmap = Vec::new();
            put_rows(&mut bitmap, &(0..150).map(|i| i * 700).collect::<Vec<_>>());
            let at = damage.0 % bitmap.len();
            bitmap[at] = damage.1;
            let _ = read_rows(&bitmap, 200_000);
        }
    }
}
