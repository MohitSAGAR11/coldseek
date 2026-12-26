//! `prepare`: arXiv snapshot in, clean documents and held-out queries out.
//!
//! The archive is read twice. The first pass finds out which papers are usable
//! and picks the sample; the second writes them. Holding a million abstracts to
//! avoid the second pass would cost more memory than this machine can spare.

mod record;
mod sample;
mod source;

use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    corpus::{DocRow, QueryRow, meta_path},
    report,
};
use record::{Reject, parse_record};
use sample::Selection;
pub use sample::id_hash;
use source::Source;

/// Enough to find a bad record in the source, without copying it here.
const REJECT_EXAMPLES: usize = 5;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The arXiv metadata snapshot, as downloaded from Kaggle.
    #[arg(long)]
    pub input: PathBuf,
    /// Directory for the output files.
    #[arg(long)]
    pub out: PathBuf,
    /// How many papers to keep. All of them if not given.
    #[arg(long)]
    pub limit: Option<usize>,
    /// How many papers to hold out as queries.
    #[arg(long, default_value_t = 1000)]
    pub queries: usize,
}

#[derive(Debug, Default, Serialize)]
struct Rejected {
    count: u64,
    /// Line numbers in the source file, starting at 1.
    example_lines: Vec<u32>,
}

#[derive(Debug, Default, Serialize)]
struct Counts {
    source_lines: u64,
    rejected: BTreeMap<Reject, Rejected>,
    duplicate_ids: u64,
    usable: u64,
}

#[derive(Debug, Serialize)]
struct OutputFile {
    file: String,
    rows: u64,
    bytes: u64,
    sha256: String,
    selection: &'static str,
}

#[derive(Debug, Serialize)]
struct Meta {
    schema: u32,
    created_utc: String,
    source: source::SourceInfo,
    counts: Counts,
    documents: OutputFile,
    queries: OutputFile,
}

pub fn run(args: &Args) -> Result<()> {
    std::fs::create_dir_all(&args.out)?;
    let source = Source::open(&args.input)?;
    eprintln!("pass 1 of 2: reading {} ({} bytes)", source.info.entry, source.info.entry_bytes);
    let (papers, mut counts) = survey(&source)?;
    let selection = sample::select(papers, args.limit, args.queries)?;
    counts.duplicate_ids = selection.duplicates;
    counts.usable -= selection.duplicates;

    let name = match args.limit {
        Some(n) => format!("papers-{}", short_count(n)),
        None => "papers-all".into(),
    };
    eprintln!("pass 2 of 2: writing {} papers to {name}.jsonl", selection.docs.len());
    let docs_path = args.out.join(format!("{name}.jsonl"));
    let (documents, queries) =
        write_selected(&source, &selection, &docs_path, &args.out.join(format!("{name}.queries.jsonl")))?;

    let meta = Meta { schema: 1, created_utc: report::now_utc(), source: source.info, counts, documents, queries };
    let meta_path = meta_path(&docs_path);
    std::fs::write(&meta_path, serde_json::to_vec_pretty(&meta)?)?;
    println!("{}", serde_json::to_string_pretty(&meta)?);
    Ok(())
}

fn survey(source: &Source) -> Result<(Vec<(u128, u32)>, Counts)> {
    let mut papers = Vec::new();
    let mut counts = Counts::default();
    source.for_each_line(
        |_, line| parse_record(line).map(|doc| id_hash(&doc.id)),
        |line, parsed| {
            counts.source_lines += 1;
            match parsed {
                Ok(hash) => papers.push((hash, line)),
                Err(reason) => {
                    let seen = counts.rejected.entry(reason).or_default();
                    seen.count += 1;
                    if seen.example_lines.len() < REJECT_EXAMPLES {
                        seen.example_lines.push(line + 1);
                    }
                }
            }
            Ok(())
        },
    )?;
    counts.usable = papers.len() as u64;
    Ok((papers, counts))
}

enum Picked {
    Doc(Vec<u8>),
    Query(Vec<u8>),
}

fn write_selected(
    source: &Source,
    selection: &Selection,
    docs_path: &Path,
    queries_path: &Path,
) -> Result<(OutputFile, OutputFile)> {
    let mut docs = HashedFile::create(docs_path)?;
    let mut queries = HashedFile::create(queries_path)?;
    let pick = |line: u32, bytes: &[u8]| -> Result<Option<Picked>> {
        let is_query = selection.queries.binary_search(&line).is_ok();
        if !is_query && selection.docs.binary_search(&line).is_err() {
            return Ok(None);
        }
        // Pass 1 accepted this line, so failing now means the file changed.
        let doc = parse_record(bytes).map_err(|r| anyhow::anyhow!("line {} is now {r:?}", line + 1))?;
        Ok(Some(if is_query { Picked::Query(query_json(doc)?) } else { Picked::Doc(serde_json::to_vec(&doc)?) }))
    };
    source.for_each_line(pick, |_, picked| match picked? {
        Some(Picked::Doc(row)) => docs.write_row(&row),
        Some(Picked::Query(row)) => queries.write_row(&row),
        None => Ok(()),
    })?;
    ensure!(docs.rows == selection.docs.len() as u64, "wrote {} of {} papers", docs.rows, selection.docs.len());
    Ok((docs.finish(sample::RULE)?, queries.finish(sample::QUERY_RULE)?))
}

fn query_json(doc: DocRow) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&QueryRow { id: doc.id, query: doc.title })?)
}

/// 100000 becomes "100k", so file names stay readable.
fn short_count(n: usize) -> String {
    match n {
        n if n >= 1_000_000 && n.is_multiple_of(1_000_000) => format!("{}m", n / 1_000_000),
        n if n >= 1000 && n.is_multiple_of(1000) => format!("{}k", n / 1000),
        n => n.to_string(),
    }
}

/// Hashes rows on their way to disk. Writes to a temporary name first, so a file
/// under the final name is always complete.
struct HashedFile {
    path: PathBuf,
    temporary: PathBuf,
    out: BufWriter<File>,
    hash: Sha256,
    rows: u64,
    bytes: u64,
}

impl HashedFile {
    fn create(path: &Path) -> Result<Self> {
        let temporary = path.with_extension("partial");
        let file = File::create(&temporary).with_context(|| format!("creating {}", temporary.display()))?;
        let out = BufWriter::with_capacity(1 << 20, file);
        Ok(Self { path: path.to_owned(), temporary, out, hash: Sha256::new(), rows: 0, bytes: 0 })
    }

    fn write_row(&mut self, row: &[u8]) -> Result<()> {
        for part in [row, b"\n"] {
            self.out.write_all(part)?;
            self.hash.update(part);
            self.bytes += part.len() as u64;
        }
        self.rows += 1;
        Ok(())
    }

    fn finish(mut self, selection: &'static str) -> Result<OutputFile> {
        self.out.flush()?;
        drop(self.out);
        std::fs::rename(&self.temporary, &self.path)?;
        Ok(OutputFile {
            file: self.path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            rows: self.rows,
            bytes: self.bytes,
            sha256: report::hex(&self.hash.finalize()),
            selection,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::{file_sha256, read_rows};

    fn snapshot(papers: usize) -> String {
        let record = |i: usize| {
            format!(
                r#"{{"id":"2401.{i:05}","title":"Paper {i}","categories":"cs.DB","abstract":"About $x_{i}$.","versions":[{{"version":"v1","created":"Mon, 1 Jan 2024 00:00:00 GMT"}}]}}"#
            )
        };
        let mut lines: Vec<String> = (0..papers).map(record).collect();
        lines.insert(3, "{broken".into());
        lines.push(record(0));
        lines.join("\n")
    }

    fn prepare(dir: &Path, limit: usize) -> (Vec<String>, Vec<String>, serde_json::Value) {
        let input = dir.join("in.zip");
        source::tests::write_zip(&input, snapshot(500).as_bytes());
        run(&Args { input, out: dir.to_owned(), limit: Some(limit), queries: 20 }).unwrap();
        let docs_path = dir.join(format!("papers-{limit}.jsonl"));
        let docs = read_rows::<DocRow>(&docs_path).unwrap().map(|d| d.unwrap().id).collect();
        let queries = read_rows::<QueryRow>(&docs_path.with_extension("queries.jsonl")).unwrap();
        let meta = serde_json::from_slice(&std::fs::read(meta_path(&docs_path)).unwrap()).unwrap();
        (docs, queries.map(|q| q.unwrap().id).collect(), meta)
    }

    #[test]
    fn a_run_is_repeatable_and_samples_nest() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (small, queries, meta) = prepare(a.path(), 50);
        let (again, _, meta_again) = prepare(b.path(), 50);
        let (large, same_queries, _) = prepare(a.path(), 300);

        assert_eq!((small.len(), large.len(), queries.len()), (50, 300, 20));
        assert_eq!(small, again);
        assert_eq!(meta["documents"]["sha256"], meta_again["documents"]["sha256"]);
        assert!(small.iter().all(|id| large.contains(id)));
        assert_eq!(queries, same_queries);
        assert!(queries.iter().all(|id| !large.contains(id)));
    }

    #[test]
    fn bad_and_repeated_records_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let (_, _, meta) = prepare(dir.path(), 50);
        assert_eq!(meta["counts"]["source_lines"], 502);
        assert_eq!(meta["counts"]["usable"], 500);
        assert_eq!(meta["counts"]["duplicate_ids"], 1);
        assert_eq!(meta["counts"]["rejected"]["invalid_json"]["count"], 1);
        assert_eq!(meta["counts"]["rejected"]["invalid_json"]["example_lines"], serde_json::json!([4]));
    }

    #[test]
    fn the_recorded_checksum_matches_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (_, _, meta) = prepare(dir.path(), 50);
        let docs = dir.path().join("papers-50.jsonl");
        assert_eq!(meta["documents"]["sha256"], report::hex(&file_sha256(&docs).unwrap()));
        assert_eq!(meta["documents"]["rows"], 50);
    }
}
