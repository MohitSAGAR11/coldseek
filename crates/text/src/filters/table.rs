//! A sorted table from byte keys to row sets, searched in place.
//!
//! ```text
//! count:varint, (count + 1) * offset:u32, entry..
//! entry: key_len:varint key rows
//! ```
//!
//! Entries stay in their stored form, because a live bitmap has several heap
//! allocations even for one row, and there are tens of thousands of distinct
//! category lists.

use std::{cmp::Ordering, collections::BTreeMap};

use bytes::Bytes;
use coldseek_core::{Error, Result};
use roaring::RoaringBitmap;

use super::rows::{put_rows, read_rows};
use crate::codec::{Reader, corrupt, put_varint};

pub(super) fn put_table<K: AsRef<[u8]> + Ord>(out: &mut Vec<u8>, values: &BTreeMap<K, Vec<u32>>) -> Result<()> {
    let mut entries = Vec::new();
    let mut ends = vec![0];
    for (key, rows) in values {
        put_varint(&mut entries, key.as_ref().len() as u64);
        entries.extend_from_slice(key.as_ref());
        put_rows(&mut entries, rows);
        ends.push(u32::try_from(entries.len()).map_err(|_| Error::invalid("attribute index exceeds 4 GB"))?);
    }
    put_varint(out, values.len() as u64);
    out.extend(ends.iter().flat_map(|end| end.to_le_bytes()));
    out.extend_from_slice(&entries);
    Ok(())
}

pub(super) struct Table {
    count: usize,
    offsets: Bytes,
    entries: Bytes,
    row_limit: u32,
}

impl Table {
    /// Takes a table off the front of `data`, and reads every entry once, so
    /// that later lookups cannot fail.
    pub(super) fn open(data: &mut Bytes, row_limit: u32) -> Result<Self> {
        let mut reader = Reader::new(data);
        let count = reader.varint32()? as usize;
        let start = data.len() - reader.remaining();
        let offsets_len = (count + 1) * 4;
        reader.take(offsets_len)?;
        let first_entry = start + offsets_len;
        let (offsets, entries) = (data.slice(start..first_entry), data.slice(first_entry..));
        let mut table = Self { count, offsets, entries, row_limit };
        let len = table.offset(count)?;
        if table.offset(0)? != 0 || len > table.entries.len() {
            return Err(corrupt("attribute table is cut short"));
        }
        table.entries.truncate(len);
        for i in 0..count {
            read_rows(table.entry(i)?.1, row_limit)?;
            if i > 0 && table.entry(i - 1)?.0 >= table.entry(i)?.0 {
                return Err(corrupt("attribute table is not sorted"));
            }
        }
        *data = data.slice(first_entry + len..);
        Ok(table)
    }

    fn offset(&self, i: usize) -> Result<usize> {
        Ok(Reader::at(&self.offsets, i * 4)?.u32()? as usize)
    }

    /// Key and encoded rows.
    fn entry(&self, i: usize) -> Result<(&[u8], &[u8])> {
        let range = self.offset(i)?..self.offset(i + 1)?;
        let mut reader = Reader::new(self.entries.get(range).ok_or_else(|| corrupt("attribute entry out of bounds"))?);
        let key_len = reader.varint32()? as usize;
        let key = reader.take(key_len)?;
        Ok((key, reader.take(reader.remaining())?))
    }

    /// Position of `key` among the sorted keys.
    pub(super) fn position(&self, key: &[u8]) -> Option<usize> {
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let middle = low.midpoint(high);
            match self.entry(middle).ok()?.0.cmp(key) {
                Ordering::Less => low = middle + 1,
                Ordering::Equal => return Some(middle),
                Ordering::Greater => high = middle,
            }
        }
        None
    }

    /// Empty for an unknown key.
    pub(super) fn rows(&self, key: &[u8]) -> RoaringBitmap {
        // `open` has decoded every entry, so an error is impossible here.
        let find = || read_rows(self.entry(self.position(key)?).ok()?.1, self.row_limit).ok();
        find().unwrap_or_default()
    }
}
