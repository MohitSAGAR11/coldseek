//! `load`: builds a namespace from prepared documents and their vectors.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use coldseek_core::{Document, keys::Namespace, service::SearchService};
use coldseek_engine::{Engine, EngineConfig};
use sysinfo::{MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

use crate::{
    corpus::{DocRow, read_rows},
    vecfile::Reader,
};

/// Heap cost of one document besides its text and vector: the `Document` itself,
/// the attribute map and its small strings. For 100,000 papers with 256-dim
/// vectors this gives 310 MB, and a `--dry-run` used 319 MB.
const OVERHEAD_PER_DOC: u64 = 1000;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// JSONL file written by `prepare`.
    #[arg(long)]
    pub docs: PathBuf,
    /// Vector file written by `embed` from the same documents.
    #[arg(long)]
    pub vectors: PathBuf,
    #[arg(long)]
    pub namespace: String,
    /// Read and check everything and report memory use, but don't store anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Load even if the documents alone may not fit in free memory.
    #[arg(long)]
    pub force: bool,
}

pub async fn run(args: &Args) -> Result<()> {
    let ns = Namespace::new(&args.namespace)?;
    let store_kind = std::env::var("COLDSEEK_STORE").unwrap_or_default();
    ensure!(args.dry_run || store_kind != "memory", "COLDSEEK_STORE=memory would lose the data when this exits");

    let vectors = Reader::open(&args.vectors)?.check_source(&args.docs)?;
    let dim = vectors.header.dim;
    let need = documents_memory(&args.docs, vectors.header.rows, dim)?;
    let memory = RefreshKind::nothing().with_memory(MemoryRefreshKind::everything());
    let free = System::new_with_specifics(memory)?.available_memory();
    eprintln!("documents need about {} MB, {} MB is available", need >> 20, free >> 20);
    if need > free && !args.force && !args.dry_run {
        bail!("not enough free memory. Close other programs, or pass --force to page to disk");
    }

    let docs = documents(&args.docs, vectors)?;
    eprintln!("read {} documents, process uses {} MB", docs.len(), process_memory()? >> 20);
    if args.dry_run {
        return Ok(());
    }
    let engine = Engine::new(coldseek_storage::store_from_env()?, EngineConfig { dim, ..EngineConfig::default() });
    let started = std::time::Instant::now();
    engine.bulk_load(&ns, docs).await?;
    eprintln!("built and stored the segment in {:.1?}", started.elapsed());
    println!("{}", serde_json::to_string_pretty(&engine.stats(&ns).await?)?);
    Ok(())
}

/// `Engine::bulk_load` takes every document at once, so this is a lower bound
/// on the memory a load needs. Building the indexes comes on top.
fn documents_memory(docs: &Path, rows: u64, dim: usize) -> Result<u64> {
    Ok(std::fs::metadata(docs)?.len() + rows * (dim as u64 * 4 + OVERHEAD_PER_DOC))
}

/// Joins documents and vectors row by row, so neither file is held twice.
fn documents(path: &Path, mut vectors: Reader) -> Result<Vec<Document>> {
    let (rows, dim) = (vectors.header.rows as usize, vectors.header.dim);
    let mut docs = Vec::with_capacity(rows);
    for row in read_rows::<DocRow>(path)? {
        let DocRow { id, title, text, attrs } = row?;
        ensure!(docs.len() < rows, "more documents than vectors ({rows})");
        let vector = vectors.next_row()?;
        docs.push(Document { id, vector, title, text, attrs }.validated(dim)?);
    }
    ensure!(docs.len() == rows, "{} documents but {rows} vectors", docs.len());
    Ok(docs)
}

fn process_memory() -> Result<u64> {
    let pid = sysinfo::get_current_pid().map_err(anyhow::Error::msg)?;
    let mut system = System::new()?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        false,
        ProcessRefreshKind::nothing().with_memory(),
    );
    Ok(system.process(pid).context("this process is not listed")?.memory())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{corpus::file_sha256, vecfile::Writer};

    fn files(docs: usize, vectors: usize) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (docs_path, vectors_path) = (dir.path().join("d.jsonl"), dir.path().join("v.f32"));
        let line = |i| format!("{{\"id\":\"{i}\",\"title\":\"T\",\"text\":\"X\",\"attrs\":{{\"year\":2024}}}}\n");
        std::fs::write(&docs_path, (0..docs).map(line).collect::<String>()).unwrap();
        let mut writer = Writer::create(&vectors_path, 2, file_sha256(&docs_path).unwrap()).unwrap();
        (0..vectors).for_each(|i| writer.write_row(&[i as f32 + 1.0, 0.0]).unwrap());
        writer.finish().unwrap();
        (dir, docs_path, vectors_path)
    }

    #[test]
    fn each_document_gets_its_own_vector_normalized() {
        let (_dir, docs, vectors) = files(3, 3);
        let docs = documents(&docs, Reader::open(&vectors).unwrap()).unwrap();
        assert_eq!(docs.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["0", "1", "2"]);
        assert!(docs.iter().all(|d| d.vector == [1.0, 0.0]));
    }

    #[test]
    fn a_count_mismatch_is_an_error_either_way() {
        for (docs, vectors) in [(3, 2), (2, 3)] {
            let (_dir, docs, vectors) = files(docs, vectors);
            assert!(documents(&docs, Reader::open(&vectors).unwrap()).is_err());
        }
    }

    #[test]
    fn process_memory_is_plausible() {
        assert!(process_memory().unwrap() > 1 << 20);
    }
}
