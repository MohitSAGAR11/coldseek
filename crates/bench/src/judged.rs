//! `judged`: search quality on collections whose relevant documents are known.
//!
//! Vectors are compared exactly, so nothing the vector index misses counts
//! against the model or the fusion. Keyword search and fusion are the code the
//! engine runs.
//!
//! Made for two collections of BEIR, <https://github.com/beir-cellar/beir>. Get
//! them from `public.ukp.informatik.tu-darmstadt.de/thakur/BEIR/datasets/` and
//! don't commit them:
//!
//! | File | MD5 | Licence, as its authors state it |
//! |---|---|---|
//! | `scifact.zip` | `5f7d1de60b170fc8027bb7898e2efca1` | claims CC BY 4.0, abstracts ODC-By 1.0 |
//! | `scidocs.zip` | `38121350fc3a4d2f48850f6aff52e4a9` | CC BY 4.0 |
//!
//! BEIR's paper names other licences, CC BY-NC 2.0 and GPL 3.0, and its copies on
//! Hugging Face say CC BY-SA 4.0. Read them before any commercial use.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use coldseek_core::{Attrs, FileRef, MemBlobs, ScoredRow};
use coldseek_engine::FUSION_DEPTH;
use coldseek_text::{TEXT_SHARE, TextHits, TextIndex, build_text, fuse_scores, titles_first, tokenize};
use coldseek_vector::{Matrix, exact};
use rand::{Rng, SeedableRng, rngs::StdRng};
use rayon::prelude::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zip::ZipArchive;

use crate::{
    corpus::{DocRow, file_sha256},
    embed::ModelArgs,
    prepare::id_hash,
    report::{Origin, RESULTS_DIR, Report, hex},
    stats::mean,
};

/// Results a person looks at, and results a reranker would be given.
const TOP: usize = 10;
const DEEP: usize = 100;
/// Keyword shares to compare on the tuning queries.
const SHARES: [f64; 9] = [0.3, 0.4, 0.5, 0.55, 0.6, 0.65, 0.7, 0.8, 0.9];
const RESAMPLES: usize = 10_000;
/// Far more than any of these collections holds. Stops a zip that unpacks forever.
const MAX_ENTRY_BYTES: u64 = 4 << 30;

const NOTES: [&str; 4] = [
    "SciFact: claims, with the abstracts that annotators found to support or refute them. SCIDOCS: titles of papers, \
     with the papers they cite. A citation isn't a judgement of relevance, so its scores are low for every method.",
    "Parameters were chosen on the queries marked tune. Those marked test were only reported.",
    "Queries are full sentences and titles. They say little about searches of two or three words.",
    "Pyserini's BM25 gets nDCG@10 0.679 and recall@100 0.925 on SciFact and 0.149 and 0.348 on SCIDOCS with one field, \
     0.665, 0.908, 0.158 and 0.356 with two (castorini.github.io/pyserini/2cr/beir.html, read in December 2026). For \
     SCIDOCS, compare them with the part named all.",
];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Zip files in the BEIR layout: corpus.jsonl, queries.jsonl and qrels/*.tsv.
    #[arg(long, required = true, num_args = 1..)]
    pub data: Vec<PathBuf>,
    #[command(flatten)]
    pub model: ModelArgs,
    /// Also write the vector and keyword rankings as TREC run files, for other tools.
    #[arg(long)]
    pub runs: Option<PathBuf>,
    #[arg(long, default_value = RESULTS_DIR)]
    pub out: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Part {
    /// Parameters may be chosen by looking at these queries.
    Tune,
    /// These are only reported.
    Test,
    /// Both. Reported where they halve one BEIR split, to compare with others.
    All,
}

#[derive(Debug)]
struct Query {
    id: String,
    text: String,
    part: Part,
    /// Row to grade, for relevant documents only.
    relevant: HashMap<u32, u32>,
}

#[derive(Debug)]
struct Collection {
    name: String,
    docs: Vec<DocRow>,
    queries: Vec<Query>,
    /// The test queries of BEIR had to serve for tuning as well.
    halved: bool,
}

/// Both rankings of one query, `DEEP` long unless fewer documents match.
struct Rankings {
    vector: Vec<ScoredRow>,
    text: TextHits,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Method {
    Vector,
    Text,
    /// Reciprocal rank fusion with the customary constant of 60.
    RankFusion,
    /// What the engine runs, with this share for keywords.
    Hybrid(f64),
}

#[derive(Debug, Serialize)]
struct Outcome {
    collection: String,
    documents: usize,
    parts: Vec<PartOutcome>,
}

#[derive(Debug, Serialize)]
struct PartOutcome {
    part: Part,
    queries: usize,
    scores: Vec<Score>,
    hybrid_gains: Vec<Gain>,
}

#[derive(Debug, Serialize)]
struct Score {
    method: String,
    ndcg_at_10: f64,
    recall_at_100: f64,
}

/// How much higher the nDCG@10 of the engine's hybrid mode is, with a 95%
/// interval from resampling the queries.
#[derive(Debug, Serialize)]
struct Gain {
    over: String,
    mean: f64,
    low: f64,
    high: f64,
}

pub async fn run(args: &Args) -> Result<()> {
    let origin = Origin::capture()?;
    let embedder = args.model.load()?;
    let (mut outcomes, mut files) = (Vec::new(), Vec::new());
    for path in &args.data {
        let collection = Collection::read(path)?;
        let rankings = rank(&collection, &|texts| Ok(embedder.encode(texts)?)).await?;
        if let Some(dir) = &args.runs {
            write_runs(dir, &collection, &rankings)?;
        }
        let outcome = evaluate(&collection, &rankings);
        outcome.print();
        outcomes.push(outcome);
        files.push(serde_json::json!({ "name": collection.name, "sha256": hex(&file_sha256(path)?) }));
    }
    let parameters = serde_json::json!({
        "files": files,
        "dim": embedder.dim(),
        "text_share": TEXT_SHARE,
        "candidates_per_list": { "ndcg_at_10": TOP.max(FUSION_DEPTH), "recall_at_100": DEEP.max(FUSION_DEPTH) },
        "resamples": RESAMPLES,
    });
    let notes = NOTES.iter().map(|n| n.to_string()).collect();
    Report::new(origin, "judged", parameters, notes, outcomes).write(&args.out)?;
    Ok(())
}

#[derive(Deserialize)]
struct Entry {
    _id: String,
    #[serde(default)]
    title: String,
    text: String,
}

impl Collection {
    fn read(path: &Path) -> Result<Self> {
        let named = || format!("reading {}", path.display());
        let file = File::open(path).with_context(named)?;
        let mut zip = ZipArchive::new(BufReader::new(file)).with_context(named)?;
        let names: Vec<String> = zip.file_names().map(|n| Ok(n?.to_string())).collect::<Result<_>>()?;
        let root = names.iter().find_map(|n| n.strip_suffix("corpus.jsonl")).context("no corpus.jsonl in the zip")?;

        let docs: Vec<DocRow> = lines(&mut zip, &format!("{root}corpus.jsonl"), |line| {
            let Entry { _id: id, title, text } = json(line)?;
            Ok(DocRow { id, title, text, attrs: Attrs::new() })
        })?;
        let texts: HashMap<String, String> = lines(&mut zip, &format!("{root}queries.jsonl"), |line| {
            let entry: Entry = json(line)?;
            Ok((entry._id, entry.text))
        })?;
        let mut splits = Vec::new();
        for split in ["train", "dev", "test"] {
            let entry = format!("{root}qrels/{split}.tsv");
            if names.contains(&entry) {
                splits.push((split, lines(&mut zip, &entry, |line| Ok(line.to_string()))?));
            }
        }
        let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let queries = judged_queries(&docs, &texts, &splits).with_context(named)?;
        Ok(Self { name, docs, queries, halved: only_test(&splits) })
    }
}

fn json<T: DeserializeOwned>(line: &str) -> Result<T> {
    Ok(serde_json::from_str(line)?)
}

fn lines<R: Read + Seek, T, C: FromIterator<T>>(
    zip: &mut ZipArchive<R>,
    entry: &str,
    parse: impl Fn(&str) -> Result<T>,
) -> Result<C> {
    let file = zip.by_name(entry).with_context(|| format!("no {entry} in the zip"))?;
    BufReader::with_capacity(1 << 20, file.take(MAX_ENTRY_BYTES))
        .lines()
        .enumerate()
        .map(|(i, line)| parse(&line?).with_context(|| format!("{entry}, line {}", i + 1)))
        .collect()
}

/// Queries with at least one relevant document, in the order of their ids.
///
/// Training queries are for tuning. A collection without any has its test
/// queries split in two by a hash of their id.
fn judged_queries(
    docs: &[DocRow],
    texts: &HashMap<String, String>,
    splits: &[(&str, Vec<String>)],
) -> Result<Vec<Query>> {
    let rows: HashMap<&str, u32> = docs.iter().map(|d| d.id.as_str()).zip(0..).collect();
    ensure!(rows.len() == docs.len(), "two documents share an id");
    let halved = only_test(splits);
    let mut queries: HashMap<&str, Query> = HashMap::new();
    // The first line of each file is a header.
    for (split, line) in splits.iter().flat_map(|(split, lines)| lines.iter().skip(1).map(move |l| (*split, l))) {
        let (id, doc, grade) = judgement(line)?;
        if grade == 0 {
            continue;
        }
        let row = *rows.get(doc).with_context(|| format!("judged document {doc} is not in the collection"))?;
        let part = match split {
            "test" if !halved || id_hash(&format!("judged:{id}")).is_multiple_of(2) => Part::Test,
            _ => Part::Tune,
        };
        let text = texts.get(id).with_context(|| format!("judged query {id} has no text"))?;
        let new = || Query { id: id.into(), text: text.clone(), part, relevant: HashMap::new() };
        let query = queries.entry(id).or_insert_with(new);
        ensure!(query.part == part, "query {id} is in two splits");
        query.relevant.insert(row, grade);
    }
    let mut queries: Vec<Query> = queries.into_values().collect();
    queries.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(queries)
}

fn only_test(splits: &[(&str, Vec<String>)]) -> bool {
    splits.iter().all(|(split, _)| *split == "test")
}

/// `query <tab> document <tab> grade`. Negative grades mean no more than 0 does.
fn judgement(line: &str) -> Result<(&str, &str, u32)> {
    let fields: Vec<&str> = line.trim_end().split('\t').collect();
    let [query, doc, grade] = fields[..] else { bail!("bad judgement {line:?}") };
    let grade: i64 = grade.parse().with_context(|| format!("bad grade in {line:?}"))?;
    Ok((query, doc, u32::try_from(grade.max(0))?))
}

/// Texts to unit vectors, as the embedding model does it.
type Encode<'a> = &'a dyn Fn(&[String]) -> Result<Vec<Vec<f32>>>;

async fn rank(collection: &Collection, encode: Encode<'_>) -> Result<Vec<Rankings>> {
    let texts: Vec<String> = collection.docs.iter().map(DocRow::embedding_text).collect();
    let encoded = encode(&texts)?;
    let vectors = Matrix { dim: encoded.first().map_or(0, Vec::len), data: encoded.concat() };
    let queries = encode(&collection.queries.iter().map(|q| q.text.clone()).collect::<Vec<_>>())?;
    let by_vector: Vec<Vec<ScoredRow>> = queries.par_iter().map(|q| exact(&vectors, q, DEEP, None)).collect();

    let pairs: Vec<(&str, &str)> = collection.docs.iter().map(|d| (&*d.title, &*d.text)).collect();
    let built = build_text(&pairs)?;
    let file = FileRef { key: "text".into(), len: built.bytes.len() as u64, hot_len: built.hot_len };
    let blobs = MemBlobs::default();
    blobs.insert(&file.key, built.bytes);
    let index = TextIndex::open(&blobs, &file).await?;

    let mut out = Vec::new();
    for (query, vector) in collection.queries.iter().zip(by_vector) {
        let terms = tokenize(&query.text);
        let text = index.search(&blobs, &terms, &index.stats(&terms), DEEP, None).await?;
        out.push(Rankings { vector, text });
    }
    Ok(out)
}

fn evaluate(collection: &Collection, rankings: &[Rankings]) -> Outcome {
    let parts: &[Part] =
        if collection.halved { &[Part::Tune, Part::Test, Part::All] } else { &[Part::Tune, Part::Test] };
    let evaluate_part = |part: &Part| {
        let queries: Vec<(&Query, &Rankings)> =
            collection.queries.iter().zip(rankings).filter(|(q, _)| *part == Part::All || q.part == *part).collect();
        if queries.is_empty() {
            return None;
        }
        let ndcgs = |method: Method| -> Vec<f64> {
            queries.iter().map(|(q, r)| ndcg(&method.top(r, TOP), &q.relevant)).collect()
        };
        let score = |method: Method| {
            let recalls: Vec<f64> = queries.iter().map(|(q, r)| recall(&method.top(r, DEEP), &q.relevant)).collect();
            Score {
                method: method.name(),
                ndcg_at_10: mean(&ndcgs(method)).unwrap_or_default(),
                recall_at_100: mean(&recalls).unwrap_or_default(),
            }
        };
        let others = [Method::Vector, Method::Text, Method::RankFusion];
        // The other shares are for choosing one, which only these queries may do.
        let shares: &[f64] = if *part == Part::Tune { &SHARES } else { &[TEXT_SHARE] };
        let hybrid = ndcgs(Method::Hybrid(TEXT_SHARE));
        Some(PartOutcome {
            part: *part,
            queries: queries.len(),
            scores: others.into_iter().chain(shares.iter().map(|s| Method::Hybrid(*s))).map(score).collect(),
            hybrid_gains: others.into_iter().map(|other| Gain::of(&hybrid, &ndcgs(other), other)).collect(),
        })
    };
    Outcome {
        collection: collection.name.clone(),
        documents: collection.docs.len(),
        parts: parts.iter().filter_map(evaluate_part).collect(),
    }
}

impl Method {
    fn name(self) -> String {
        match self {
            Self::Vector => "vector".into(),
            Self::Text => "text".into(),
            Self::RankFusion => "rank_fusion".into(),
            Self::Hybrid(share) => format!("hybrid_{share}"),
        }
    }

    /// The rows the engine would return if asked for `k` in this mode.
    fn top(self, rankings: &Rankings, k: usize) -> Vec<u32> {
        let depth = k.max(FUSION_DEPTH);
        let list =
            |hits: &[ScoredRow]| -> Vec<(u32, f32)> { hits.iter().take(depth).map(|h| (h.row, h.score)).collect() };
        let (vector, text) = (list(&rankings.vector), list(&rankings.text.ranked));
        let titled = list(&rankings.text.titled);
        let ranked = match self {
            Self::Vector => vector,
            Self::Text => titles_first(&titled, text),
            Self::RankFusion => rank_fusion(&[vector, text]),
            Self::Hybrid(share) => titles_first(&titled, fuse_scores(&vector, &text, depth, share)),
        };
        ranked.into_iter().take(k).map(|(row, _)| row).collect()
    }
}

fn rank_fusion(lists: &[Vec<(u32, f32)>]) -> Vec<(u32, f32)> {
    let mut scores: HashMap<u32, f32> = HashMap::new();
    for list in lists {
        for (rank, (row, _)) in (1..).zip(list) {
            *scores.entry(*row).or_default() += 1.0 / (60 + rank) as f32;
        }
    }
    let mut fused: Vec<(u32, f32)> = scores.into_iter().collect();
    fused.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    fused
}

impl Gain {
    /// Draws queries with replacement, always taking both scores of a query, and
    /// looks at how much the mean difference moves.
    fn of(hybrid: &[f64], other: &[f64], method: Method) -> Self {
        let differences: Vec<f64> = hybrid.iter().zip(other).map(|(h, o)| h - o).collect();
        let mut rng = StdRng::seed_from_u64(1);
        let mut resample = || {
            let draws = (0..differences.len()).map(|_| differences[rng.random_range(0..differences.len())]);
            draws.sum::<f64>() / differences.len() as f64
        };
        let mut means: Vec<f64> = (0..RESAMPLES).map(|_| resample()).collect();
        means.sort_unstable_by(f64::total_cmp);
        Self {
            over: method.name(),
            mean: mean(&differences).unwrap_or_default(),
            low: means[RESAMPLES * 25 / 1000],
            high: means[RESAMPLES * 975 / 1000 - 1],
        }
    }
}

impl Outcome {
    fn print(&self) {
        for part in &self.parts {
            eprintln!("{} ({} documents), {:?}, {} queries", self.collection, self.documents, part.part, part.queries);
            for s in &part.scores {
                eprintln!("  {:12} nDCG@10 {:.4}  recall@100 {:.4}", s.method, s.ndcg_at_10, s.recall_at_100);
            }
            for g in &part.hybrid_gains {
                eprintln!("  hybrid_{TEXT_SHARE} over {:12} {:+.4} [{:+.4}, {:+.4}]", g.over, g.mean, g.low, g.high);
            }
        }
    }
}

/// One file per half and ranking, with the lines trec_eval and similar tools
/// read: `query Q0 document rank score tag`. Title matches are not moved up here.
fn write_runs(dir: &Path, collection: &Collection, rankings: &[Rankings]) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    for (part, part_name) in [(Part::Tune, "tune"), (Part::Test, "test")] {
        let lists = [("vector", (|r| &r.vector) as fn(&Rankings) -> &[ScoredRow]), ("text", |r| &r.text.ranked)];
        for (tag, pick) in lists {
            let path = dir.join(format!("{}.{}.{tag}.run", collection.name, part_name));
            let file = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
            let mut out = BufWriter::new(file);
            for (query, rankings) in collection.queries.iter().zip(rankings).filter(|(q, _)| q.part == part) {
                for (i, hit) in pick(rankings).iter().enumerate() {
                    let doc = &collection.docs[hit.row as usize].id;
                    writeln!(out, "{} Q0 {doc} {} {} {tag}", query.id, i + 1, hit.score)?;
                }
            }
            out.flush()?;
        }
    }
    Ok(())
}

/// Normalized discounted cumulative gain of the first `TOP` results, as
/// trec_eval computes it: the gain is the grade itself.
fn ndcg(ranked: &[u32], relevant: &HashMap<u32, u32>) -> f64 {
    let gain = |grades: &mut dyn Iterator<Item = u32>| -> f64 {
        grades.take(TOP).enumerate().map(|(i, grade)| f64::from(grade) / ((i + 2) as f64).log2()).sum()
    };
    let mut best: Vec<u32> = relevant.values().copied().collect();
    best.sort_unstable_by(|a, b| b.cmp(a));
    let ideal = gain(&mut best.into_iter());
    if ideal == 0.0 {
        return 0.0;
    }
    gain(&mut ranked.iter().map(|row| relevant.get(row).copied().unwrap_or(0))) / ideal
}

/// Share of the relevant documents among the first `DEEP` results.
fn recall(ranked: &[u32], relevant: &HashMap<u32, u32>) -> f64 {
    let found: HashSet<&u32> = ranked.iter().take(DEEP).filter(|row| relevant.contains_key(row)).collect();
    found.len() as f64 / relevant.len().max(1) as f64
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::*;

    const CORPUS: &str = r#"{"_id":"a","title":"Cold storage","text":"Objects in a bucket.","metadata":{"year":1}}
{"_id":"b","title":"","text":"A search engine."}
{"_id":"c","title":"Birds","text":"Penguins cannot fly."}
"#;
    const QUERIES: &str = r#"{"_id":"q1","text":"bucket objects"}
{"_id":"q2","text":"can penguins fly"}
{"_id":"q3","text":"nobody judged this"}
"#;

    fn zipped(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiny.zip");
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in files {
            zip.start_file(format!("tiny/{name}"), SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        std::fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
        (dir, path)
    }

    fn grades(list: &[(u32, u32)]) -> HashMap<u32, u32> {
        list.iter().copied().collect()
    }

    #[test]
    fn reads_the_beir_layout_and_keeps_training_queries_for_tuning() {
        let test = "query-id\tcorpus-id\tscore\nq2\tc\t2\nq2\ta\t0\n";
        let train = "query-id\tcorpus-id\tscore\nq1\ta\t1\nq1\tb\t1\n";
        let files = [
            ("corpus.jsonl", CORPUS),
            ("queries.jsonl", QUERIES),
            ("qrels/test.tsv", test),
            ("qrels/train.tsv", train),
        ];
        let (_dir, path) = zipped(&files);

        let found = Collection::read(&path).unwrap();

        assert_eq!((found.name.as_str(), found.docs.len()), ("tiny", 3));
        assert_eq!((found.docs[0].title.as_str(), found.docs[1].text.as_str()), ("Cold storage", "A search engine."));
        let queries: Vec<_> = found.queries.iter().map(|q| (q.id.as_str(), q.part, q.relevant.clone())).collect();
        let expected = [("q1", Part::Tune, grades(&[(0, 1), (1, 1)])), ("q2", Part::Test, grades(&[(2, 2)]))];
        assert_eq!(queries, expected);
    }

    #[test]
    fn a_collection_without_training_queries_is_split_in_halves_that_never_change() {
        let docs = [DocRow { id: "d".into(), title: "t".into(), text: "x".into(), attrs: Attrs::new() }];
        let texts: HashMap<String, String> = (0..1000).map(|i| (format!("q{i}"), "x".into())).collect();
        let judgements = |order: &mut dyn Iterator<Item = u32>| {
            [("test", std::iter::once("header".to_string()).chain(order.map(|i| format!("q{i}\td\t1"))).collect())]
        };
        let part = |queries: Vec<Query>| queries.into_iter().map(|q| (q.id, q.part)).collect::<Vec<_>>();

        let forward = part(judged_queries(&docs, &texts, &judgements(&mut (0..1000))).unwrap());
        let backward = part(judged_queries(&docs, &texts, &judgements(&mut (0..1000).rev())).unwrap());

        assert_eq!(forward, backward);
        let tune = forward.iter().filter(|(_, p)| *p == Part::Tune).count();
        assert!((440..560).contains(&tune), "{tune}");
    }

    #[test]
    fn broken_collections_are_refused() {
        let header = "query-id\tcorpus-id\tscore\n";
        let read = |corpus: &str, line: &str| {
            let qrels = format!("{header}{line}\n");
            let (_dir, path) =
                zipped(&[("corpus.jsonl", corpus), ("queries.jsonl", QUERIES), ("qrels/test.tsv", &qrels)]);
            Collection::read(&path).map(|_| ()).map_err(|e| format!("{e:#}"))
        };
        assert!(read(CORPUS, "q1\ta\t1").is_ok());
        assert!(read(CORPUS, "q1\tz\t1").unwrap_err().contains("document z"));
        assert!(read(CORPUS, "q9\ta\t1").unwrap_err().contains("query q9"));
        assert!(read(CORPUS, "q1\ta").unwrap_err().contains("bad judgement"));
        assert!(read(CORPUS, "q1\ta\tgood").unwrap_err().contains("bad grade"));
        assert!(read(&CORPUS.repeat(2), "q1\ta\t1").unwrap_err().contains("share an id"));
        assert!(read("{oops\n", "q1\ta\t1").unwrap_err().contains("corpus.jsonl, line 1"));
    }

    #[test]
    fn ndcg_matches_a_worked_example() {
        let relevant = grades(&[(1, 2), (2, 1), (3, 1)]);
        // Found at ranks 2 and 3 with grades 1 and 2. Row 3 is missing.
        let got = 1.0 / 3f64.log2() + 2.0 / 4f64.log2();
        let best = 2.0 + 1.0 / 3f64.log2() + 1.0 / 4f64.log2();
        assert!((ndcg(&[9, 2, 1], &relevant) - got / best).abs() < 1e-12);
        assert_eq!(ndcg(&[1, 2, 3], &relevant), 1.0);
        assert_eq!((ndcg(&[], &relevant), ndcg(&[1], &grades(&[]))), (0.0, 0.0));
    }

    #[test]
    fn each_measure_stops_at_its_own_depth() {
        let relevant = grades(&[(10, 1), (100, 1)]);
        let ranked: Vec<u32> = (0..200).collect();
        assert_eq!(ndcg(&ranked, &relevant), 0.0);
        assert_eq!(recall(&ranked, &relevant), 0.5);
        // Repeating a document doesn't find another one.
        assert_eq!(recall(&[10, 10], &relevant), 0.5);
    }

    /// Row 0 is what a vector search likes best, row 1 what a keyword search does.
    fn rankings(vector: &[(u32, f32)], text: &[(u32, f32)]) -> Rankings {
        let hits =
            |list: &[(u32, f32)]| list.iter().map(|(row, score)| ScoredRow { row: *row, score: *score }).collect();
        Rankings { vector: hits(vector), text: TextHits { ranked: hits(text), titled: vec![] } }
    }

    #[test]
    fn methods_rank_as_their_names_say() {
        let r = rankings(&[(0, 0.9), (2, 0.85), (1, 0.1)], &[(1, 9.0), (2, 1.0), (0, 0.5)]);
        assert_eq!(Method::Vector.top(&r, 10), [0, 2, 1]);
        assert_eq!(Method::Text.top(&r, 2), [1, 2]);
        // By rank, 0 and 1 are first and third, 2 is second twice.
        assert_eq!(Method::RankFusion.top(&r, 10), [0, 1, 2]);
        // By score, 2 is as good as 0 to one search and nothing to the other.
        assert_eq!(Method::Hybrid(0.6).top(&r, 10), [1, 2, 0]);
        assert_eq!(Method::Hybrid(0.0).top(&r, 10), [0, 2, 1]);
    }

    #[test]
    fn title_matches_lead_wherever_the_engine_puts_them_first() {
        let mut r = rankings(&[(0, 0.9), (2, 0.85)], &[(1, 9.0), (2, 1.0)]);
        r.text.titled = vec![ScoredRow { row: 7, score: 0.1 }];
        assert_eq!(Method::Text.top(&r, 10), [7, 1, 2]);
        assert_eq!(Method::Hybrid(0.6).top(&r, 10)[0], 7);
        assert!(!Method::Vector.top(&r, 10).contains(&7));
    }

    #[test]
    fn a_method_sees_as_many_candidates_as_the_engine_would_use() {
        let long: Vec<(u32, f32)> = (0..100).map(|row| (row, 1.0 - row as f32 / 200.0)).collect();
        let r = rankings(&long, &[]);
        assert_eq!(Method::Vector.top(&r, 100).len(), 100);
        assert_eq!(Method::RankFusion.top(&r, TOP).len(), TOP);
    }

    #[test]
    fn every_part_reports_its_own_queries_and_only_tuning_compares_shares() {
        let query =
            |id: &str, part, row| Query { id: id.into(), text: "x".into(), part, relevant: grades(&[(row, 1)]) };
        let queries = vec![query("a", Part::Tune, 0), query("b", Part::Test, 1), query("c", Part::Test, 1)];
        let collection = Collection { name: "tiny".into(), docs: Vec::new(), queries, halved: true };
        let both = || rankings(&[(0, 0.9), (1, 0.1)], &[(1, 9.0), (0, 1.0)]);

        let outcome = evaluate(&collection, &[both(), both(), both()]);

        let parts: Vec<_> = outcome.parts.iter().map(|p| (p.part, p.queries, p.scores.len())).collect();
        assert_eq!(parts, [(Part::Tune, 1, 3 + SHARES.len()), (Part::Test, 2, 4), (Part::All, 3, 4)]);
        let test = &outcome.parts[1];
        let second = 1.0 / 3f64.log2();
        assert_eq!((test.scores[0].ndcg_at_10, test.scores[1].ndcg_at_10), (second, 1.0));
        assert_eq!(test.scores[3].method, "hybrid_0.6");
        let gain = &test.hybrid_gains[0];
        assert_eq!(gain.over, "vector");
        assert!((gain.mean - (1.0 - second)).abs() < 1e-12);

        let queries = vec![query("a", Part::Test, 0)];
        let without_tuning = evaluate(&Collection { queries, halved: false, ..collection }, &[both()]);
        assert_eq!(without_tuning.parts.iter().map(|p| p.part).collect::<Vec<_>>(), [Part::Test]);
    }

    #[test]
    fn the_interval_of_a_gain_covers_its_mean_and_narrows_with_more_queries() {
        let scores =
            |n: usize| -> (Vec<f64>, Vec<f64>) { ((0..n).map(|i| (i % 5) as f64 / 4.0).collect(), vec![0.4; n]) };
        let width = |n: usize| {
            let (hybrid, other) = scores(n);
            let gain = Gain::of(&hybrid, &other, Method::Text);
            assert!((gain.mean - 0.1).abs() < 1e-9 && gain.low < gain.mean && gain.mean < gain.high, "{gain:?}");
            gain.high - gain.low
        };
        assert!(width(20) > 2.0 * width(500));
        let same = Gain::of(&[0.5, 0.7], &[0.5, 0.7], Method::Text);
        assert_eq!((same.mean, same.low, same.high), (0.0, 0.0, 0.0));
    }

    #[tokio::test]
    async fn both_searches_run_over_titles_and_abstracts() {
        let qrels = "query-id\tcorpus-id\tscore\nq1\ta\t1\nq2\tc\t1\n";
        let (_dir, path) = zipped(&[("corpus.jsonl", CORPUS), ("queries.jsonl", QUERIES), ("qrels/test.tsv", qrels)]);
        let collection = Collection::read(&path).unwrap();
        // One dimension per topic, chosen by words of the title or the text.
        let encode = |texts: &[String]| {
            let has = |text: &str, words: [&str; 2]| f32::from(u8::from(words.iter().any(|w| text.contains(w))));
            Ok(texts
                .iter()
                .map(|t| vec![has(t, ["Cold", "bucket"]), has(t, ["engine", "zzz"]), has(t, ["Birds", "fly"])])
                .collect())
        };

        let found = rank(&collection, &encode).await.unwrap();

        assert_eq!(found.iter().map(|r| r.vector[0].row).collect::<Vec<_>>(), [0, 2]);
        assert_eq!(
            found.iter().map(|r| r.text.ranked.iter().map(|h| h.row).collect()).collect::<Vec<Vec<u32>>>(),
            [[0], [2]]
        );

        let runs = tempfile::tempdir().unwrap();
        write_runs(runs.path(), &collection, &found).unwrap();
        let read = |part: &str| std::fs::read_to_string(runs.path().join(format!("tiny.{part}.text.run"))).unwrap();
        let all = read("tune") + &read("test");
        assert_eq!(all.lines().count(), 2);
        assert!(all.lines().any(|l| l.starts_with("q1 Q0 a 1 ") && l.ends_with(" text")), "{all}");
    }
}
