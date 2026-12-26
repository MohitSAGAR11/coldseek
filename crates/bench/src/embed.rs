//! `embed`: turns the text of a JSONL file into a vector file.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use coldseek_embed::Embedder;
use rayon::prelude::*;

use crate::{
    corpus::{DocRow, QueryRow, file_sha256, read_rows},
    vecfile::Writer,
};

const BATCH: usize = 256;
/// Rows encoded before writing. Bounds memory at a few megabytes of text.
const WINDOW: usize = 64 * BATCH;

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Kind {
    /// Title and text of each paper, joined exactly as the server joins them.
    Docs,
    /// The query text alone.
    Queries,
}

#[derive(Debug, clap::Args)]
pub struct Args {
    /// JSONL file written by `prepare`.
    #[arg(long)]
    pub input: PathBuf,
    #[arg(long)]
    pub output: PathBuf,
    #[arg(long, value_enum, default_value = "docs")]
    pub kind: Kind,
    #[command(flatten)]
    pub model: ModelArgs,
}

#[derive(Debug, clap::Args)]
pub struct ModelArgs {
    #[arg(long, env = "COLDSEEK_MODEL_DIR")]
    pub model_dir: PathBuf,
    #[arg(long, env = "COLDSEEK_DIM", default_value_t = 256)]
    pub dim: usize,
}

impl ModelArgs {
    pub fn load(&self) -> Result<Embedder> {
        Embedder::load(&self.model_dir, self.dim)
            .with_context(|| format!("loading the model in {}", self.model_dir.display()))
    }
}

pub fn run(args: &Args) -> Result<()> {
    let embedder = args.model.load()?;
    let source = file_sha256(&args.input)?;
    let mut writer = Writer::create(&args.output, embedder.dim(), source)?;
    let encode = |batch: &[String]| Ok(embedder.encode(batch)?);
    let started = std::time::Instant::now();
    encode_all(texts(&args.input, args.kind)?, &encode, &mut writer)?;
    let header = writer.finish()?;
    eprintln!("embedded {} rows of {} dims in {:.1?}", header.rows, header.dim, started.elapsed());
    Ok(())
}

fn texts(path: &Path, kind: Kind) -> Result<Box<dyn Iterator<Item = Result<String>>>> {
    Ok(match kind {
        Kind::Docs => Box::new(read_rows::<DocRow>(path)?.map(|d| Ok(d?.embedding_text()))),
        Kind::Queries => Box::new(read_rows::<QueryRow>(path)?.map(|q| Ok(q?.query))),
    })
}

type Encode<'a> = &'a (dyn Fn(&[String]) -> Result<Vec<Vec<f32>>> + Sync);

/// Encodes batches in parallel and writes them in input order.
fn encode_all(texts: impl Iterator<Item = Result<String>>, encode: Encode, writer: &mut Writer) -> Result<()> {
    let mut texts = texts.peekable();
    let mut done = 0;
    while texts.peek().is_some() {
        let window: Vec<String> = texts.by_ref().take(WINDOW).collect::<Result<_>>()?;
        let encoded: Vec<Vec<Vec<f32>>> = window
            .par_chunks(BATCH)
            .map(|batch| {
                let vectors = encode(batch)?;
                ensure!(vectors.len() == batch.len(), "{} texts gave {} vectors", batch.len(), vectors.len());
                Ok(vectors)
            })
            .collect::<Result<_>>()?;
        encoded.iter().flatten().try_for_each(|row| writer.write_row(row))?;
        done += window.len();
        eprint!("\r{done} rows");
    }
    eprintln!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vecfile::Reader;

    fn encode_lengths(batch: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(batch.iter().map(|t| vec![t.len() as f32, 1.0]).collect())
    }

    #[test]
    fn vectors_keep_input_order_across_windows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.f32");
        let count = WINDOW + BATCH + 3;
        let mut writer = Writer::create(&path, 2, [0; 32]).unwrap();

        encode_all((0..count).map(|i| Ok("x".repeat(i % 777))), &encode_lengths, &mut writer).unwrap();
        writer.finish().unwrap();

        let matrix = Reader::open(&path).unwrap().into_matrix().unwrap();
        assert_eq!(matrix.rows(), count);
        assert!((0..count).all(|i| matrix.row(i) == [(i % 777) as f32, 1.0]));
    }

    #[test]
    fn a_missing_vector_or_a_bad_row_stops_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = Writer::create(&dir.path().join("v.f32"), 2, [0; 32]).unwrap();
        let drops_one = |batch: &[String]| encode_lengths(&batch[1..]);
        assert!(encode_all((0..5).map(|_| Ok("a".into())), &drops_one, &mut writer).is_err());

        let broken = [Ok("a".to_string()), Err(anyhow::anyhow!("line 2"))];
        assert!(encode_all(broken.into_iter(), &encode_lengths, &mut writer).is_err());
    }
}
