//! Full-precision vectors. Merging from the int8 copies would lose a little
//! accuracy every time, so merges always start from these.

use bytes::Bytes;
use coldseek_core::{BlobReader, BuiltFile, ContainerWriter, Error, FileRef, HotRegion, Result, container::kind};
use coldseek_vector::Matrix;

const META: u32 = 1;
const DATA: u32 = 2;

/// `order[new_row] = row in matrix`.
pub fn build(matrix: &Matrix, order: &[u32]) -> BuiltFile {
    let mut data = Vec::with_capacity(matrix.data.len() * 4);
    for &row in order {
        data.extend(matrix.row(row as usize).iter().flat_map(|x| x.to_le_bytes()));
    }
    let crc = crc32fast::hash(&data);
    let meta = [matrix.dim as u32, order.len() as u32, crc].iter().flat_map(|x| x.to_le_bytes()).collect();
    ContainerWriter::new(kind::RAW).hot(META, meta).cold(DATA, data).finish()
}

pub async fn read_all(reader: &dyn BlobReader, file: &FileRef) -> Result<Matrix> {
    let bytes = reader.read_range(&file.key, 0..file.len).await?;
    let hot = HotRegion::parse(kind::RAW, bytes.slice(..(file.hot_len as usize).min(bytes.len())))?;
    let meta = hot.section(META)?;
    let field = |i: usize| -> Result<u32> {
        let b = meta.get(i * 4..i * 4 + 4).ok_or_else(|| Error::corrupt("raw: short header"))?;
        Ok(u32::from_le_bytes(b.try_into().expect("fixed slice")))
    };
    let (dim, rows, crc) = (field(0)? as usize, field(1)? as usize, field(2)?);
    let range = hot.cold_range(DATA)?;
    let data: Bytes = match (range.start as usize, range.end as usize) {
        (a, b) if a <= b && b <= bytes.len() => bytes.slice(a..b),
        _ => return Err(Error::corrupt("raw: data outside file")),
    };
    if data.len() != dim * rows * 4 || crc32fast::hash(&data) != crc {
        return Err(Error::corrupt("raw: checksum mismatch"));
    }
    let data = data.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    Ok(Matrix { dim, data })
}

#[cfg(test)]
mod tests {
    use super::*;
    use coldseek_core::MemBlobs;

    #[tokio::test]
    async fn vectors_come_back_bit_for_bit_in_the_new_order() {
        let m = Matrix { dim: 2, data: vec![0.1, -0.2, f32::MIN_POSITIVE, 0.4, 0.5, 1.0] };
        let f = build(&m, &[2, 0, 1]);
        let blobs = MemBlobs::default();
        blobs.insert("r", f.bytes.clone());
        let file = FileRef { key: "r".into(), len: f.bytes.len() as u64, hot_len: f.hot_len };
        assert_eq!(read_all(&blobs, &file).await.unwrap().data, vec![0.5, 1.0, 0.1, -0.2, f32::MIN_POSITIVE, 0.4]);

        let mut bad = f.bytes.to_vec();
        *bad.last_mut().unwrap() ^= 1;
        blobs.insert("r", bad.into());
        assert!(matches!(read_all(&blobs, &file).await, Err(Error::Corrupt(_))));
    }
}
