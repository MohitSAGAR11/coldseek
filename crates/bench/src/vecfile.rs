//! Flat vector file: a 64-byte header, then rows of little-endian f32.
//!
//! | Bytes | Content |
//! |---|---|
//! | 0..8 | `CSEKVEC1` |
//! | 8..12 | dimensions, u32 |
//! | 12..16 | zero |
//! | 16..24 | rows, u64 |
//! | 24..56 | SHA-256 of the JSONL file the rows were embedded from |
//! | 56..64 | zero |
//!
//! The checksum ties a vector file to its documents. Pairing vectors with the
//! wrong file would still run, and give plausible but wrong results.

use std::{
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use coldseek_vector::Matrix;

use crate::corpus::file_sha256;

const MAGIC: &[u8; 8] = b"CSEKVEC1";
const HEADER_BYTES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub dim: usize,
    pub rows: u64,
    pub source_sha256: [u8; 32],
}

impl Header {
    fn encode(&self) -> [u8; HEADER_BYTES] {
        let mut out = [0; HEADER_BYTES];
        out[..8].copy_from_slice(MAGIC);
        out[8..12].copy_from_slice(&(self.dim as u32).to_le_bytes());
        out[16..24].copy_from_slice(&self.rows.to_le_bytes());
        out[24..56].copy_from_slice(&self.source_sha256);
        out
    }

    fn decode(bytes: &[u8; HEADER_BYTES]) -> Result<Self> {
        ensure!(&bytes[..8] == MAGIC, "not a vector file");
        let (mut dim, mut rows, mut source_sha256) = ([0; 4], [0; 8], [0; 32]);
        dim.copy_from_slice(&bytes[8..12]);
        rows.copy_from_slice(&bytes[16..24]);
        source_sha256.copy_from_slice(&bytes[24..56]);
        let dim = u32::from_le_bytes(dim) as usize;
        ensure!(dim > 0, "vector file has zero dimensions");
        Ok(Self { dim, rows: u64::from_le_bytes(rows), source_sha256 })
    }
}

/// Writes under a temporary name. Only `finish` gives the file its real one.
pub struct Writer {
    path: PathBuf,
    temporary: PathBuf,
    out: BufWriter<File>,
    header: Header,
}

impl Writer {
    pub fn create(path: &Path, dim: usize, source_sha256: [u8; 32]) -> Result<Self> {
        let temporary = path.with_extension("partial");
        let file = File::create(&temporary).with_context(|| format!("creating {}", temporary.display()))?;
        let mut out = BufWriter::with_capacity(1 << 20, file);
        out.write_all(&[0; HEADER_BYTES])?;
        Ok(Self { path: path.to_owned(), temporary, out, header: Header { dim, rows: 0, source_sha256 } })
    }

    pub fn write_row(&mut self, row: &[f32]) -> Result<()> {
        ensure!(row.len() == self.header.dim, "row has {} dims, expected {}", row.len(), self.header.dim);
        for x in row {
            self.out.write_all(&x.to_le_bytes())?;
        }
        self.header.rows += 1;
        Ok(())
    }

    pub fn finish(mut self) -> Result<Header> {
        self.out.seek(SeekFrom::Start(0))?;
        self.out.write_all(&self.header.encode())?;
        self.out.flush()?;
        drop(self.out);
        std::fs::rename(&self.temporary, &self.path)?;
        Ok(self.header)
    }
}

/// Reads rows one at a time, so callers can combine them with documents without
/// holding the whole file.
pub struct Reader {
    pub header: Header,
    input: BufReader<File>,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self> {
        let named = || format!("reading {}", path.display());
        let file = File::open(path).with_context(named)?;
        let actual = file.metadata()?.len();
        let mut input = BufReader::with_capacity(1 << 20, file);
        let mut bytes = [0; HEADER_BYTES];
        input.read_exact(&mut bytes).with_context(named)?;
        let header = Header::decode(&bytes).with_context(named)?;
        let expected = header.rows.checked_mul(header.dim as u64 * 4).and_then(|b| b.checked_add(HEADER_BYTES as u64));
        ensure!(expected == Some(actual), "{} is truncated or damaged", path.display());
        Ok(Self { header, input })
    }

    /// Fails unless this file was made from exactly the text file at `source`.
    pub fn check_source(self, source: &Path) -> Result<Self> {
        let same = file_sha256(source)? == self.header.source_sha256;
        ensure!(same, "these vectors were not made from {}, run `embed` on it again", source.display());
        Ok(self)
    }

    pub fn next_row(&mut self) -> Result<Vec<f32>> {
        let mut bytes = vec![0; self.header.dim * 4];
        self.input.read_exact(&mut bytes).context("reading a vector")?;
        Ok(floats(&bytes).collect())
    }

    /// Everything in one allocation: 4 bytes per value and nothing else.
    pub fn into_matrix(mut self) -> Result<Matrix> {
        let mut data = Vec::with_capacity(self.header.rows as usize * self.header.dim);
        let mut bytes = vec![0; self.header.dim * 4 * 1024];
        while data.len() < data.capacity() {
            let want = bytes.len().min((self.header.rows as usize * self.header.dim - data.len()) * 4);
            if want == 0 {
                break;
            }
            self.input.read_exact(&mut bytes[..want]).context("reading vectors")?;
            data.extend(floats(&bytes[..want]));
        }
        Ok(Matrix { dim: self.header.dim, data })
    }
}

fn floats(bytes: &[u8]) -> impl Iterator<Item = f32> {
    bytes.as_chunks().0.iter().map(|b| f32::from_le_bytes(*b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(rows: usize, dim: usize) -> (tempfile::TempDir, PathBuf, Vec<Vec<f32>>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.f32");
        let rows: Vec<Vec<f32>> = (0..rows).map(|r| (0..dim).map(|d| (r * dim + d) as f32 / 7.0).collect()).collect();
        let mut writer = Writer::create(&path, dim, [7; 32]).unwrap();
        rows.iter().for_each(|r| writer.write_row(r).unwrap());
        writer.finish().unwrap();
        (dir, path, rows)
    }

    #[test]
    fn rows_come_back_unchanged_both_ways() {
        // More rows than one read of `into_matrix` takes.
        let (_dir, path, rows) = written(2500, 3);
        let mut reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header, Header { dim: 3, rows: 2500, source_sha256: [7; 32] });
        assert!(rows.iter().all(|r| reader.next_row().unwrap() == *r));

        let matrix = Reader::open(&path).unwrap().into_matrix().unwrap();
        assert_eq!((matrix.rows(), matrix.dim), (2500, 3));
        assert_eq!(matrix.data, rows.concat());
    }

    #[test]
    fn the_layout_is_the_documented_one() {
        let (_dir, path, _) = written(2, 3);
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(bytes.len(), 64 + 2 * 3 * 4);
        assert_eq!(&bytes[..12], b"CSEKVEC1\x03\0\0\0");
        assert_eq!(bytes[16..24], 2u64.to_le_bytes());
        assert_eq!(bytes[68..72], (1.0f32 / 7.0).to_le_bytes());
    }

    #[test]
    fn a_truncated_file_is_refused() {
        let (_dir, path, _) = written(4, 3);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(Reader::open(&path).err().unwrap().to_string().contains("truncated"));
        std::fs::write(&path, b"something else").unwrap();
        assert!(Reader::open(&path).is_err());
    }

    #[test]
    fn vectors_from_another_file_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (vectors, docs) = (dir.path().join("v.f32"), dir.path().join("d.jsonl"));
        std::fs::write(&docs, "one").unwrap();
        Writer::create(&vectors, 3, file_sha256(&docs).unwrap()).unwrap().finish().unwrap();

        assert!(Reader::open(&vectors).unwrap().check_source(&docs).is_ok());
        std::fs::write(&docs, "two").unwrap();
        assert!(Reader::open(&vectors).unwrap().check_source(&docs).is_err());
    }

    #[test]
    fn a_row_of_the_wrong_length_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = Writer::create(&dir.path().join("v.f32"), 3, [0; 32]).unwrap();
        assert!(writer.write_row(&[1.0]).is_err());
    }
}
