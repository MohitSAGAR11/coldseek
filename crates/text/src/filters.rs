//! Attribute filters as bitmaps, kept fully in memory.
//!
//! Each attribute has four parts, one per way a value can match: integers,
//! plain strings, list items, and whole lists (equal only in the same order).
//! They stay apart because `Filter::matches` never treats one as another, except
//! that a string also matches a list containing it.
//!
//! ```text
//! rows:varint attributes:varint
//! attribute: name_len:varint name, ints, strings, items, lists
//! ```

mod ints;
mod rows;
mod table;

use std::collections::BTreeMap;

use bytes::Bytes;
use coldseek_core::{
    AttrValue, Attrs, BlobReader, BuiltFile, ContainerWriter, Error, FileRef, Filter, HotRegion, Result,
    container::kind,
};
use roaring::RoaringBitmap;

use self::{
    ints::{Ints, put_ints},
    table::{Table, put_table},
};
use crate::codec::{Reader, corrupt, put_varint};

const SECTION: u32 = 1;

/// The rows behind each value of one attribute, while building.
#[derive(Default)]
struct Values<'a> {
    ints: Vec<(u32, i64)>,
    strings: BTreeMap<&'a str, Vec<u32>>,
    items: BTreeMap<&'a str, Vec<u32>>,
    lists: BTreeMap<&'a [String], Vec<u32>>,
}

impl<'a> Values<'a> {
    fn add(&mut self, row: u32, value: &'a AttrValue) {
        match value {
            AttrValue::Int(n) => self.ints.push((row, *n)),
            AttrValue::Str(s) => self.strings.entry(s).or_default().push(row),
            AttrValue::List(list) => {
                self.lists.entry(list).or_default().push(row);
                for item in list {
                    let rows = self.items.entry(item).or_default();
                    // An item may be listed twice.
                    if rows.last() != Some(&row) {
                        rows.push(row);
                    }
                }
            }
        }
    }

    fn write(self, out: &mut Vec<u8>) -> Result<()> {
        let ids: BTreeMap<&str, usize> = self.items.keys().enumerate().map(|(id, item)| (*item, id)).collect();
        let key = |list: &[String]| list_key(list.iter().map(|item| ids.get(item.as_str()).copied()));
        let lists: BTreeMap<_, _> =
            self.lists.into_iter().filter_map(|(list, rows)| Some((key(list)?, rows))).collect();
        put_ints(out, &self.ints);
        put_table(out, &self.strings)?;
        put_table(out, &self.items)?;
        put_table(out, &lists)
    }
}

/// A whole list as the ids of its items. `None` if any item is unknown.
fn list_key(ids: impl Iterator<Item = Option<usize>>) -> Option<Vec<u8>> {
    let mut key = Vec::new();
    for id in ids {
        put_varint(&mut key, id? as u64);
    }
    Some(key)
}

/// Attributes per row, already in segment order.
pub fn build_filters(attrs: &[Attrs]) -> Result<BuiltFile> {
    let rows = u32::try_from(attrs.len()).map_err(|_| Error::invalid("too many documents for one segment"))?;
    let mut by_name: BTreeMap<&str, Values> = BTreeMap::new();
    for (attrs, row) in attrs.iter().zip(0u32..) {
        for (name, value) in attrs {
            by_name.entry(name).or_default().add(row, value);
        }
    }
    let mut out = Vec::new();
    put_varint(&mut out, u64::from(rows));
    put_varint(&mut out, by_name.len() as u64);
    for (name, values) in by_name {
        put_varint(&mut out, name.len() as u64);
        out.extend_from_slice(name.as_bytes());
        values.write(&mut out)?;
    }
    Ok(ContainerWriter::new(kind::FILTERS).hot(SECTION, out).finish())
}

struct Attribute {
    ints: Ints,
    strings: Table,
    items: Table,
    lists: Table,
}

impl Attribute {
    fn open(data: &mut Bytes, rows: u32) -> Result<Self> {
        Ok(Self {
            ints: Ints::open(data, rows)?,
            strings: Table::open(data, rows)?,
            items: Table::open(data, rows)?,
            lists: Table::open(data, rows)?,
        })
    }

    /// Rows matching any of `values`, each with `Eq` semantics.
    fn any_of(&self, values: &[AttrValue]) -> RoaringBitmap {
        let ints = values.iter().filter_map(|v| if let AttrValue::Int(n) = v { Some(*n) } else { None });
        values.iter().fold(self.ints.any_of(ints), |all, value| match value {
            AttrValue::Int(_) => all,
            AttrValue::Str(s) => all | self.strings.rows(s.as_bytes()) | self.items.rows(s.as_bytes()),
            AttrValue::List(list) => match list_key(list.iter().map(|item| self.items.position(item.as_bytes()))) {
                Some(key) => all | self.lists.rows(&key),
                None => all,
            },
        })
    }
}

/// Attribute bitmaps, fully in memory.
pub struct FilterIndex {
    everything: RoaringBitmap,
    attributes: BTreeMap<String, Attribute>,
    hot_len: usize,
}

impl FilterIndex {
    pub async fn open(reader: &dyn BlobReader, file: &FileRef) -> Result<Self> {
        let hot = HotRegion::parse(kind::FILTERS, reader.read_range(&file.key, 0..file.hot_len).await?)?;
        Self::parse(hot.section(SECTION)?, file.hot_len as usize)
    }

    fn parse(mut data: Bytes, hot_len: usize) -> Result<Self> {
        let mut reader = Reader::new(&data);
        let (rows, count) = (reader.varint32()?, reader.varint32()?);
        data = data.slice(data.len() - reader.remaining()..);
        let mut attributes = BTreeMap::new();
        for _ in 0..count {
            let mut reader = Reader::new(&data);
            let len = reader.varint32()? as usize;
            let name = std::str::from_utf8(reader.take(len)?).map_err(|_| corrupt("attribute name is not UTF-8"))?;
            let name = name.to_owned();
            data = data.slice(data.len() - reader.remaining()..);
            attributes.insert(name, Attribute::open(&mut data, rows)?);
        }
        if attributes.len() != count as usize || !data.is_empty() {
            return Err(corrupt("attribute section has the wrong length"));
        }
        let mut everything = RoaringBitmap::new();
        everything.insert_range(0..rows);
        Ok(Self { everything, attributes, hot_len })
    }

    /// The file as read, plus the integer bitmaps, which are also kept decoded
    /// because one range combines all of them.
    pub fn memory_bytes(&self) -> usize {
        let attribute =
            |(name, a): (&String, &Attribute)| name.capacity() + size_of::<Attribute>() + a.ints.heap_bytes();
        size_of::<Self>() + self.hot_len + self.attributes.iter().map(attribute).sum::<usize>()
    }

    /// Must agree with `Filter::matches` for every row.
    pub fn eval(&self, filter: &Filter) -> RoaringBitmap {
        match filter {
            Filter::Eq { attr, value } => self.with(attr, |a| a.any_of(std::slice::from_ref(value))),
            Filter::In { attr, values } => self.with(attr, |a| a.any_of(values)),
            Filter::Range { attr, gte, lte } => self.with(attr, |a| a.ints.range(*gte, *lte)),
            Filter::And(filters) => filters.iter().fold(self.everything.clone(), |rows, f| rows & self.eval(f)),
            Filter::Or(filters) => filters.iter().fold(RoaringBitmap::new(), |rows, f| rows | self.eval(f)),
            Filter::Not(filter) => &self.everything - self.eval(filter),
        }
    }

    /// An attribute no row has matches nothing.
    fn with(&self, name: &str, rows: impl FnOnce(&Attribute) -> RoaringBitmap) -> RoaringBitmap {
        self.attributes.get(name).map(rows).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn rows() -> Vec<Attrs> {
        let row = |i: i64| {
            Attrs::from([
                ("n".into(), AttrValue::Int(i % 9)),
                ("s".into(), AttrValue::Str(format!("v{}", i % 3))),
                ("l".into(), AttrValue::List(vec![format!("v{}", i % 5), "w".into()])),
            ])
        };
        (0..200).map(row).collect()
    }

    proptest! {
        /// With the checksum out of the way, only the structural checks are left.
        #[test]
        fn a_malformed_section_never_panics(at in any::<prop::sample::Index>(), value in any::<u8>()) {
            let built = build_filters(&rows()).unwrap();
            let section = HotRegion::parse(kind::FILTERS, built.bytes).unwrap().section(SECTION).unwrap();
            let mut bytes = section.to_vec();
            let at = at.index(bytes.len());
            bytes[at] = value;
            if let Ok(index) = FilterIndex::parse(bytes.into(), 0) {
                for attr in ["n", "s", "l"] {
                    let values = vec![AttrValue::Int(4), AttrValue::Str("v1".into()), AttrValue::List(vec!["w".into()])];
                    index.eval(&Filter::Not(Box::new(Filter::In { attr: attr.into(), values })));
                    index.eval(&Filter::Range { attr: attr.into(), gte: Some(2), lte: None });
                }
            }
        }
    }
}
