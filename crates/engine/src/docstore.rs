//! Stored documents, and the lookup from document id to row.
//!
//! Hot: record offsets (8 bytes a row) and sorted id hashes (12 bytes a row).
//! Cold: one checksummed record per row, so a result page reads only its hits.

use bytes::Bytes;
use coldseek_core::{
    Attrs, BlobReader, BuiltFile, ContainerWriter, Document, Error, FileRef, HotRegion, Result, RowId, container::kind,
};
use serde::{Deserialize, Serialize};

const OFFSETS: u32 = 1;
const IDS: u32 = 2;
const RECORDS: u32 = 3;
const ID_ENTRY: usize = 12;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredDoc {
    pub id: String,
    pub title: String,
    pub text: String,
    pub attrs: Attrs,
}

#[derive(Serialize)]
struct StoredRef<'a> {
    id: &'a str,
    title: &'a str,
    text: &'a str,
    attrs: &'a Attrs,
}

/// 64-bit FNV-1a with a final mix. Two different ids collide with probability
/// around n^2 / 2^65, about 3 in 100 million for a million documents.
fn hash_id(id: &str) -> u64 {
    let h = id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    let h = (h ^ (h >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

/// `docs` must already be in segment row order.
pub fn build<'a>(docs: impl ExactSizeIterator<Item = &'a Document>) -> Result<BuiltFile> {
    let rows = docs.len();
    let mut offsets = Vec::with_capacity((rows + 1) * 8);
    let mut ids = Vec::with_capacity(rows);
    let mut records = Vec::new();
    offsets.extend_from_slice(&0u64.to_le_bytes());
    for (row, d) in docs.enumerate() {
        let body = rmp_serde::to_vec(&StoredRef { id: &d.id, title: &d.title, text: &d.text, attrs: &d.attrs })
            .map_err(|e| Error::invalid(format!("document {}: {e}", d.id)))?;
        records.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        records.extend_from_slice(&body);
        offsets.extend_from_slice(&(records.len() as u64).to_le_bytes());
        ids.push((hash_id(&d.id), row as RowId));
    }
    ids.sort_unstable();
    if ids.windows(2).any(|w| w[0].0 == w[1].0) {
        return Err(Error::invalid("duplicate document id in one segment"));
    }
    let ids = ids.iter().flat_map(|(h, r)| [&h.to_le_bytes()[..], &r.to_le_bytes()[..]].concat()).collect();
    Ok(ContainerWriter::new(kind::DOCS).hot(OFFSETS, offsets).hot(IDS, ids).cold(RECORDS, records).finish())
}

pub struct DocIndex {
    key: String,
    base: u64,
    end: u64,
    offsets: Bytes,
    ids: Bytes,
}

impl DocIndex {
    pub async fn open(reader: &dyn BlobReader, file: &FileRef) -> Result<Self> {
        let hot = HotRegion::parse(kind::DOCS, reader.read_range(&file.key, 0..file.hot_len).await?)?;
        let (offsets, ids, cold) = (hot.section(OFFSETS)?, hot.section(IDS)?, hot.cold_range(RECORDS)?);
        if offsets.len() < 8 || offsets.len() % 8 != 0 || ids.len() != (offsets.len() / 8 - 1) * ID_ENTRY {
            return Err(Error::corrupt("docs: table sizes disagree"));
        }
        Ok(Self { key: file.key.clone(), base: cold.start, end: cold.end, offsets, ids })
    }

    pub fn rows(&self) -> u32 {
        (self.ids.len() / ID_ENTRY) as u32
    }

    pub fn memory_bytes(&self) -> usize {
        self.offsets.len() + self.ids.len()
    }

    pub fn row_of(&self, id: &str) -> Option<RowId> {
        let want = hash_id(id);
        let (mut lo, mut hi) = (0, self.rows() as usize);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.id_entry(mid).0 < want { lo = mid + 1 } else { hi = mid }
        }
        (lo < self.rows() as usize).then(|| self.id_entry(lo)).filter(|(h, _)| *h == want).map(|(_, row)| row)
    }

    /// One round trip, whatever the number of rows. Keeps the order asked for.
    pub async fn fetch(&self, reader: &dyn BlobReader, rows: &[RowId]) -> Result<Vec<StoredDoc>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let ranges = rows.iter().map(|r| self.record_range(*r)).collect::<Result<Vec<_>>>()?;
        let blocks = reader.read_ranges(&self.key, &ranges).await?;
        blocks.iter().map(|b| decode(b)).collect()
    }

    fn record_range(&self, row: RowId) -> Result<std::ops::Range<u64>> {
        if row >= self.rows() {
            return Err(Error::corrupt(format!("docs: row {row} out of range")));
        }
        let (start, end) = (self.offset(row as usize), self.offset(row as usize + 1));
        if start > end || self.base + end > self.end {
            return Err(Error::corrupt("docs: bad record offsets"));
        }
        Ok(self.base + start..self.base + end)
    }

    fn offset(&self, i: usize) -> u64 {
        u64::from_le_bytes(self.offsets[i * 8..i * 8 + 8].try_into().expect("fixed slice"))
    }

    fn id_entry(&self, i: usize) -> (u64, RowId) {
        let e = &self.ids[i * ID_ENTRY..(i + 1) * ID_ENTRY];
        (
            u64::from_le_bytes(e[..8].try_into().expect("fixed slice")),
            u32::from_le_bytes(e[8..].try_into().expect("fixed slice")),
        )
    }
}

fn decode(record: &[u8]) -> Result<StoredDoc> {
    let (crc, body) = record.split_at_checked(4).ok_or_else(|| Error::corrupt("docs: short record"))?;
    if crc32fast::hash(body).to_le_bytes() != crc {
        return Err(Error::corrupt("docs: record checksum mismatch"));
    }
    rmp_serde::from_slice(body).map_err(|e| Error::corrupt(format!("docs: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use coldseek_core::{AttrValue, MemBlobs};

    fn docs(n: usize) -> Vec<Document> {
        (0..n)
            .map(|i| Document {
                id: format!("2401.{i:05}"),
                vector: vec![1.0],
                title: format!("title {i}"),
                text: "é".repeat(i % 7),
                attrs: Attrs::from([("year".into(), AttrValue::Int(2000 + i as i64))]),
            })
            .collect()
    }

    async fn open(n: usize) -> (MemBlobs, DocIndex, BuiltFile) {
        let f = build(docs(n).iter()).unwrap();
        let blobs = MemBlobs::default();
        blobs.insert("d", f.bytes.clone());
        let file = FileRef { key: "d".into(), len: f.bytes.len() as u64, hot_len: f.hot_len };
        let index = DocIndex::open(&blobs, &file).await.unwrap();
        (blobs, index, f)
    }

    #[tokio::test]
    async fn every_id_maps_back_to_its_own_document() {
        let (blobs, index, _) = open(500).await;
        for d in docs(500) {
            let row = index.row_of(&d.id).expect("known id");
            assert_eq!(index.fetch(&blobs, &[row]).await.unwrap()[0].id, d.id);
        }
        assert_eq!(index.row_of("missing"), None);
    }

    #[tokio::test]
    async fn fetch_keeps_order_and_costs_one_read() {
        let (blobs, index, _) = open(50).await;
        let before = blobs.calls().len();
        let got = index.fetch(&blobs, &[40, 3, 3, 0]).await.unwrap();
        assert_eq!(
            got.iter().map(|d| d.title.as_str()).collect::<Vec<_>>(),
            ["title 40", "title 3", "title 3", "title 0"]
        );
        assert_eq!(blobs.calls().len() - before, 1);
    }

    #[tokio::test]
    async fn a_damaged_record_is_an_error_not_a_wrong_document() {
        let (blobs, index, f) = open(10).await;
        let mut bytes = f.bytes.to_vec();
        *bytes.last_mut().unwrap() ^= 1;
        blobs.insert("d", bytes.into());
        assert!(matches!(index.fetch(&blobs, &[9]).await, Err(Error::Corrupt(_))));
        assert!(index.fetch(&blobs, &[0]).await.is_ok());
        assert!(index.fetch(&blobs, &[10]).await.is_err());
    }

    #[tokio::test]
    async fn empty_and_duplicate_inputs() {
        let (_, index, _) = open(0).await;
        assert_eq!((index.rows(), index.row_of("x")), (0, None));
        let twice = [docs(1), docs(1)].concat();
        assert!(build(twice.iter()).is_err());
    }
}
