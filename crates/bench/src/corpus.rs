//! The JSONL files that `prepare` writes and every other command reads.
//!
//! Rows keep the order of the source file. Vector files use the same order, so
//! row `r` of one is row `r` of the other.

use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use coldseek_core::Attrs;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

/// A document without its vector, in the shape the HTTP API accepts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocRow {
    pub id: String,
    pub title: String,
    pub text: String,
    pub attrs: Attrs,
}

impl DocRow {
    /// What gets embedded. Must equal `coldseek_embed::document_text`, which the
    /// server uses, or the same paper would get two different vectors.
    pub fn embedding_text(&self) -> String {
        if self.title.is_empty() { self.text.clone() } else { format!("{}\n{}", self.title, self.text) }
    }
}

/// A search query, with the paper it was taken from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryRow {
    pub id: String,
    pub query: String,
}

/// Streams rows, so callers decide how many are in memory at once.
pub fn read_rows<T: DeserializeOwned>(path: &Path) -> Result<impl Iterator<Item = Result<T>> + use<T>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let name = path.display().to_string();
    Ok(BufReader::with_capacity(1 << 20, file).lines().enumerate().map(move |(i, line)| {
        let line = line.with_context(|| format!("reading {name}"))?;
        serde_json::from_str(&line).with_context(|| format!("{name}, line {}", i + 1))
    }))
}

/// `papers.jsonl` is described by `papers.meta.json`, next to it.
pub fn meta_path(docs: &Path) -> PathBuf {
    docs.with_extension("meta.json")
}

/// Vector files carry this checksum of the documents they were made from.
pub fn file_sha256(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(hash.finalize().into()),
            n => hash.update(&buffer[..n]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeds_the_same_text_as_the_server() {
        let row =
            |title: &str| DocRow { id: "a".into(), title: title.into(), text: "seek".into(), attrs: Attrs::new() };
        assert_eq!(row("Cold").embedding_text(), "Cold\nseek");
        assert_eq!(row("").embedding_text(), "seek");
    }

    #[test]
    fn a_bad_line_is_reported_with_its_number() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        std::fs::write(&path, "{\"id\":\"a\",\"query\":\"x\"}\n{oops\n").unwrap();

        let rows: Vec<Result<QueryRow>> = read_rows(&path).unwrap().collect();

        assert_eq!(rows[0].as_ref().unwrap().id, "a");
        assert!(format!("{:#}", rows[1].as_ref().unwrap_err()).contains("line 2"));
    }

    #[test]
    fn the_file_checksum_is_plain_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc");
        std::fs::write(&path, "abc").unwrap();
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(crate::report::hex(&file_sha256(&path).unwrap()), expected);
    }

    #[test]
    fn meta_sits_next_to_the_documents() {
        assert_eq!(meta_path(Path::new("d/papers-100k.jsonl")), Path::new("d/papers-100k.meta.json"));
    }
}
