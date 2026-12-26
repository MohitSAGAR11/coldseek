//! The file format every segment file uses.
//!
//! ```text
//! magic[8] version:u16 kind:u8 0:u8 count:u32
//! count * { tag:u32 hot:u32 offset:u64 len:u64 crc:u32 0:u32 }
//! crc:u32                      (of everything above)
//! hot sections ... | cold sections ...
//! ```
//!
//! Hot sections come first, so one ranged read of `0..hot_len` loads everything
//! that must stay in memory. The manifest records `hot_len`, which saves the
//! extra round trip a footer-based format would need. Cold sections are read in
//! pieces, so each independently read piece must carry its own checksum.

use std::ops::Range;

use bytes::Bytes;

use crate::{Error, Result};

const MAGIC: &[u8; 8] = b"COLDSEEK";
const VERSION: u16 = 1;
const HEADER: usize = 16;
const ENTRY: usize = 32;
const MAX_SECTIONS: usize = 64;

pub mod kind {
    pub const VECTORS: u8 = 1;
    pub const TEXT: u8 = 2;
    pub const FILTERS: u8 = 3;
    pub const DOCS: u8 = 4;
    pub const RAW: u8 = 5;
    pub const TOMBSTONES: u8 = 6;
}

#[derive(Debug, Clone)]
pub struct BuiltFile {
    pub bytes: Bytes,
    pub hot_len: u64,
}

pub struct ContainerWriter {
    kind: u8,
    hot: Vec<(u32, Vec<u8>)>,
    cold: Vec<(u32, Vec<u8>)>,
}

impl ContainerWriter {
    pub fn new(kind: u8) -> Self {
        Self { kind, hot: Vec::new(), cold: Vec::new() }
    }
    #[must_use]
    pub fn hot(mut self, tag: u32, data: Vec<u8>) -> Self {
        self.hot.push((tag, data));
        self
    }
    #[must_use]
    pub fn cold(mut self, tag: u32, data: Vec<u8>) -> Self {
        self.cold.push((tag, data));
        self
    }

    pub fn finish(self) -> BuiltFile {
        let count = self.hot.len() + self.cold.len();
        assert!(count <= MAX_SECTIONS, "too many sections");
        let table_end = HEADER + count * ENTRY + 4;
        let hot_len = table_end + self.hot.iter().map(|(_, d)| d.len()).sum::<usize>();
        let total = hot_len + self.cold.iter().map(|(_, d)| d.len()).sum::<usize>();

        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&[self.kind, 0]);
        out.extend_from_slice(&(count as u32).to_le_bytes());

        let mut offset = table_end as u64;
        let tagged = self.hot.iter().map(|s| (1u32, s)).chain(self.cold.iter().map(|s| (0u32, s)));
        for (is_hot, (tag, data)) in tagged {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&is_hot.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&(data.len() as u64).to_le_bytes());
            out.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            offset += data.len() as u64;
        }
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        for (_, data) in self.hot.iter().chain(&self.cold) {
            out.extend_from_slice(data);
        }
        BuiltFile { bytes: out.into(), hot_len: hot_len as u64 }
    }
}

#[derive(Debug, Clone)]
struct Section {
    tag: u32,
    hot: bool,
    range: Range<u64>,
}

/// The parsed, checksum-verified `0..hot_len` prefix of a file.
#[derive(Debug, Clone)]
pub struct HotRegion {
    sections: Vec<Section>,
    bytes: Bytes,
}

impl HotRegion {
    /// Never panics, whatever the bytes are.
    pub fn parse(kind: u8, bytes: Bytes) -> Result<Self> {
        let bad = |m: &str| Error::corrupt(format!("container: {m}"));
        if bytes.len() < HEADER || &bytes[..8] != MAGIC {
            return Err(bad("bad magic"));
        }
        if u16_at(&bytes, 8) != VERSION {
            return Err(bad("unsupported version"));
        }
        if bytes[10] != kind {
            return Err(bad("wrong file kind"));
        }
        let count = u32_at(&bytes, 12) as usize;
        let table_end = HEADER + count.min(MAX_SECTIONS + 1) * ENTRY;
        if count > MAX_SECTIONS || bytes.len() < table_end + 4 {
            return Err(bad("truncated table"));
        }
        if crc32fast::hash(&bytes[..table_end]) != u32_at(&bytes, table_end) {
            return Err(bad("table checksum mismatch"));
        }
        let mut sections = Vec::with_capacity(count);
        for entry in bytes[HEADER..table_end].as_chunks::<ENTRY>().0 {
            let (offset, len) = (u64_at(entry, 8), u64_at(entry, 16));
            let end = offset.checked_add(len).ok_or_else(|| bad("section overflow"))?;
            let hot = u32_at(entry, 4) == 1;
            if hot {
                if end > bytes.len() as u64 {
                    return Err(bad("hot section outside hot region"));
                }
                if crc32fast::hash(&bytes[offset as usize..end as usize]) != u32_at(entry, 24) {
                    return Err(bad("hot section checksum mismatch"));
                }
            }
            sections.push(Section { tag: u32_at(entry, 0), hot, range: offset..end });
        }
        Ok(Self { sections, bytes })
    }

    /// Bytes of a hot section.
    pub fn section(&self, tag: u32) -> Result<Bytes> {
        let s = self.find(tag, true)?;
        Ok(self.bytes.slice(s.range.start as usize..s.range.end as usize))
    }

    /// Absolute file range of a cold section.
    pub fn cold_range(&self, tag: u32) -> Result<Range<u64>> {
        Ok(self.find(tag, false)?.range.clone())
    }

    fn find(&self, tag: u32, hot: bool) -> Result<&Section> {
        self.sections
            .iter()
            .find(|s| s.tag == tag && s.hot == hot)
            .ok_or_else(|| Error::corrupt(format!("container: missing section {tag}")))
    }
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from(u32_at(b, i)) | (u64::from(u32_at(b, i + 4)) << 32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sample() -> BuiltFile {
        ContainerWriter::new(kind::TEXT).hot(1, b"dictionary".to_vec()).cold(2, b"postings".to_vec()).finish()
    }

    #[test]
    fn hot_prefix_is_enough_to_open_and_locate_cold_data() {
        let f = sample();
        let hot = HotRegion::parse(kind::TEXT, f.bytes.slice(..f.hot_len as usize)).unwrap();
        assert_eq!(&hot.section(1).unwrap()[..], b"dictionary");
        let r = hot.cold_range(2).unwrap();
        assert_eq!(&f.bytes[r.start as usize..r.end as usize], b"postings");
        assert!(hot.section(2).is_err(), "a cold section must not be readable as hot");
    }

    #[test]
    fn wrong_kind_is_rejected() {
        assert!(HotRegion::parse(kind::DOCS, sample().bytes).is_err());
    }

    proptest! {
        #[test]
        fn any_flipped_hot_byte_is_detected(i in 0usize..1000, x in 1u8..=255) {
            let f = sample();
            let mut b = f.bytes[..f.hot_len as usize].to_vec();
            let i = i % b.len();
            b[i] ^= x;
            prop_assert!(HotRegion::parse(kind::TEXT, b.into()).is_err());
        }

        #[test]
        fn garbage_never_panics(b in proptest::collection::vec(any::<u8>(), 0..300)) {
            let _ = HotRegion::parse(kind::TEXT, b.into());
        }

        #[test]
        fn truncation_is_detected(cut in 0usize..200) {
            let f = sample();
            let cut = cut % f.hot_len as usize;
            prop_assert!(HotRegion::parse(kind::TEXT, f.bytes.slice(..cut)).is_err());
        }
    }
}
