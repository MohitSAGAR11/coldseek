//! Encoding of one WAL object. One object holds one committed batch.
//!
//! `magic[4] version:u16 0:u16 writer:u128 batch:u64 seq:u64 len:u32 crc:u32 payload`
//!
//! `writer` and `batch` identify who wrote it. After a PUT whose reply was lost,
//! the writer reads the key back and compares them to learn whether it won.

use serde::{Deserialize, Serialize};

use crate::{Error, Result, WalOp};

const MAGIC: &[u8; 4] = b"CSWL";
const VERSION: u16 = 1;
const HEADER: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BatchId {
    pub writer: u128,
    pub batch: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WalEntry {
    pub id: BatchId,
    pub seq: u64,
    pub ops: Vec<WalOp>,
}

impl WalEntry {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let payload = rmp_serde::to_vec(&self.ops).map_err(|e| Error::invalid(format!("wal encode: {e}")))?;
        let len = u32::try_from(payload.len()).map_err(|_| Error::invalid("wal batch over 4 GiB"))?;
        let mut out = Vec::with_capacity(HEADER + payload.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&self.id.writer.to_le_bytes());
        out.extend_from_slice(&self.id.batch.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        let crc = checksum(&out, &payload);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// Never panics, whatever the bytes are.
    pub fn decode(b: &[u8]) -> Result<Self> {
        let bad = |m: &str| Error::corrupt(format!("wal: {m}"));
        if b.len() < HEADER || &b[..4] != MAGIC {
            return Err(bad("bad header"));
        }
        if u16::from_le_bytes([b[4], b[5]]) != VERSION {
            return Err(bad("unsupported version"));
        }
        let (head, payload) = b.split_at(HEADER);
        let len = u32::from_le_bytes(head[40..44].try_into().expect("fixed slice"));
        if payload.len() != len as usize {
            return Err(bad("length mismatch"));
        }
        let crc = u32::from_le_bytes(head[44..48].try_into().expect("fixed slice"));
        if checksum(&head[..44], payload) != crc {
            return Err(bad("checksum mismatch"));
        }
        Ok(Self {
            id: BatchId {
                writer: u128::from_le_bytes(head[8..24].try_into().expect("fixed slice")),
                batch: u64::from_le_bytes(head[24..32].try_into().expect("fixed slice")),
            },
            seq: u64::from_le_bytes(head[32..40].try_into().expect("fixed slice")),
            ops: rmp_serde::from_slice(payload).map_err(|e| bad(&e.to_string()))?,
        })
    }
}

fn checksum(head: &[u8], payload: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(head);
    h.update(payload);
    h.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AttrValue, Attrs, Document};
    use proptest::prelude::*;

    fn entry() -> WalEntry {
        let doc = Document {
            id: "2401.00001".into(),
            vector: vec![0.6, -0.8],
            title: "Título".into(),
            text: "body".into(),
            attrs: Attrs::from([
                ("year".into(), AttrValue::Int(2024)),
                ("categories".into(), AttrValue::List(vec!["cs.DB".into()])),
                ("lang".into(), AttrValue::Str("en".into())),
            ]),
        };
        WalEntry {
            id: BatchId { writer: u128::MAX - 7, batch: 3 },
            seq: 42,
            ops: vec![WalOp::Upsert(doc), WalOp::Delete("old".into())],
        }
    }

    #[test]
    fn round_trips_every_attribute_type() {
        assert_eq!(WalEntry::decode(&entry().encode().unwrap()).unwrap(), entry());
    }

    proptest! {
        #[test]
        fn any_flipped_byte_is_detected(i in 0usize..10_000, x in 1u8..=255) {
            let mut b = entry().encode().unwrap();
            let i = i % b.len();
            b[i] ^= x;
            prop_assert!(WalEntry::decode(&b).is_err());
        }

        #[test]
        fn garbage_and_truncation_never_panic(b in proptest::collection::vec(any::<u8>(), 0..200), cut in 0usize..500) {
            let _ = WalEntry::decode(&b);
            let e = entry().encode().unwrap();
            prop_assert!(WalEntry::decode(&e[..cut % e.len()]).is_err());
        }
    }
}
