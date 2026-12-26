//! Streams the snapshot out of its zip file, never extracting it to disk.

use std::{
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

use anyhow::{Context, Result, anyhow, ensure};
use rayon::prelude::*;
use serde::Serialize;
use zip::ZipArchive;

const CHUNK_BYTES: usize = 4 << 20;
/// Chunks waiting to be parsed. Together with the chunk size this bounds memory.
const QUEUED_CHUNKS: usize = 4;

/// Identifies the exact input, without hashing gigabytes of it: the CRC and the
/// sizes come from the zip directory, and the CRC is checked while reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceInfo {
    pub archive: String,
    pub archive_bytes: u64,
    pub entry: String,
    pub entry_bytes: u64,
    pub entry_crc32: String,
}

pub struct Source {
    path: PathBuf,
    pub info: SourceInfo,
}

impl Source {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let archive_bytes = file.metadata()?.len();
        let mut zip = ZipArchive::new(BufReader::new(file))?;
        ensure!(zip.len() == 1, "expected one file in the archive, found {}", zip.len());
        let entry = zip.by_index(0)?;
        let info = SourceInfo {
            archive: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            archive_bytes,
            entry: entry.name()?.to_string(),
            entry_bytes: entry.size(),
            entry_crc32: format!("{:08x}", entry.crc32()),
        };
        drop(entry);
        Ok(Self { path: path.to_owned(), info })
    }

    /// Calls `map` on every line, in parallel, then `each` on the results, one
    /// at a time and in file order. Line numbers start at 0; blank lines count.
    pub fn for_each_line<T: Send>(
        &self,
        map: impl Fn(u32, &[u8]) -> T + Sync,
        mut each: impl FnMut(u32, T) -> Result<()>,
    ) -> Result<()> {
        let (send, receive) = mpsc::sync_channel::<Vec<u8>>(QUEUED_CHUNKS);
        thread::scope(|scope| {
            let reader = scope.spawn(move || self.read_chunks(&send));
            let mut first = 0u32;
            // Taking the receiver by value drops it on an early return, which
            // unblocks the reader thread so the scope can end.
            for chunk in receive {
                let lines: Vec<&[u8]> = chunk.strip_suffix(b"\n").unwrap_or(&chunk).split(|b| *b == b'\n').collect();
                let mapped: Vec<T> = lines.par_iter().enumerate().map(|(i, l)| map(first + i as u32, l)).collect();
                for (i, value) in mapped.into_iter().enumerate() {
                    each(first + i as u32, value)?;
                }
                first += lines.len() as u32;
            }
            reader.join().map_err(|_| anyhow!("the reader thread panicked"))?
        })
    }

    /// Sends chunks that end on a line break. The last one may not.
    fn read_chunks(&self, send: &mpsc::SyncSender<Vec<u8>>) -> Result<()> {
        let mut zip = ZipArchive::new(BufReader::with_capacity(1 << 20, File::open(&self.path)?))?;
        let mut entry = zip.by_index(0)?;
        let mut carry = Vec::new();
        loop {
            let mut chunk = std::mem::take(&mut carry);
            let read =
                entry.by_ref().take(CHUNK_BYTES as u64).read_to_end(&mut chunk).context("reading the archive")?;
            if read > 0 {
                let Some(end) = chunk.iter().rposition(|b| *b == b'\n') else {
                    carry = chunk;
                    continue;
                };
                carry = chunk.split_off(end + 1);
            }
            // A closed channel means the consumer failed and has the real error.
            if !chunk.is_empty() && send.send(chunk).is_err() {
                return Ok(());
            }
            if read == 0 {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::io::Write;

    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::*;

    pub fn write_zip(path: &Path, content: &[u8]) {
        let mut zip = ZipWriter::new(File::create(path).unwrap());
        zip.start_file("snapshot.json", SimpleFileOptions::default()).unwrap();
        zip.write_all(content).unwrap();
        zip.finish().unwrap();
    }

    fn lines_of(content: &[u8]) -> Vec<(u32, String)> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        write_zip(&path, content);
        let mut out = Vec::new();
        let source = Source::open(&path).unwrap();
        source
            .for_each_line(
                |_, l| String::from_utf8(l.to_vec()).unwrap(),
                |n, l| {
                    out.push((n, l));
                    Ok(())
                },
            )
            .unwrap();
        out
    }

    #[test]
    fn lines_arrive_in_order_across_chunk_boundaries() {
        let expected: Vec<String> = (0..60_000).map(|i| format!("{i}-{}", "x".repeat(i % 400))).collect();
        assert!(expected.join("\n").len() > 2 * CHUNK_BYTES);

        for tail in ["", "\n"] {
            let got = lines_of((expected.join("\n") + tail).as_bytes());
            assert_eq!(got.len(), expected.len());
            assert!(got.iter().zip(&expected).enumerate().all(|(i, (g, e))| g.0 == i as u32 && g.1 == *e));
        }
    }

    #[test]
    fn a_line_longer_than_a_chunk_stays_whole() {
        let long = "y".repeat(2 * CHUNK_BYTES + 7);
        let got = lines_of(format!("a\n{long}\nb\n").as_bytes());
        assert_eq!(got.iter().map(|l| l.1.len()).collect::<Vec<_>>(), [1, long.len(), 1]);
    }

    #[test]
    fn an_error_in_the_consumer_ends_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        write_zip(&path, &b"line\n".repeat(20 * CHUNK_BYTES / 5));
        let result = Source::open(&path).unwrap().for_each_line(|_, _| (), |_, ()| Err(anyhow!("disk full")));
        assert_eq!(result.unwrap_err().to_string(), "disk full");
    }
}
