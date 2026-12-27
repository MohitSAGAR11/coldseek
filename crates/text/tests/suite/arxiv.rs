//! Measurements on real papers. Ignored by default, because it needs data:
//!
//! ```text
//! unzip -p arxiv.zip | head -n 100000 > target/arxiv/head-100k.jsonl
//! cargo test --release -p coldseek-text --test suite arxiv -- --ignored --nocapture
//! ```
//!
//! `COLDSEEK_ARXIV_JSONL` names another file of the same shape.

use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader},
    path::PathBuf,
    time::{Duration, Instant},
};

use coldseek_core::{AttrValue, Attrs, BuiltFile, Filter, HotRegion, MemBlobs, container::kind};
use coldseek_text::{FilterIndex, MAX_QUERY_TERMS, TextIndex, build_filters, build_text};
use serde_json::Value;

use crate::common::{exhaustive, store, terms};

const QUERIES: [&str; 8] = [
    "graph neural networks",
    "superconductivity in MgB2",
    "dark matter halo density profile",
    "quantum error correction codes",
    "gamma-ray burst afterglow",
    "a new method for solving the nonlinear Schrödinger equation",
    "we study the properties of the model",
    "Bose-Einstein condensation of ultracold atoms in optical lattices with long-range dipolar interactions and \
     disorder: phase diagram, superfluid to Mott insulator transition and excitation spectrum",
];
const RUNS: usize = 15;
const SECTIONS: [(u32, &str); 6] =
    [(2, "lengths"), (3, "page index"), (4, "terms"), (5, "block info"), (7, "title buckets"), (8, "titles")];

struct Paper {
    title: String,
    body: String,
    categories: String,
    attrs: Attrs,
}

fn load() -> Vec<Paper> {
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/arxiv/head-100k.jsonl");
    let path = std::env::var_os("COLDSEEK_ARXIV_JSONL").map_or(default, PathBuf::from);
    let file = File::open(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let paper = |line: std::io::Result<String>| {
        let json: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let field = |name: &str| json[name].as_str().unwrap_or_default().to_owned();
        let categories: Vec<String> = field("categories").split(' ').map(str::to_owned).collect();
        let attrs = Attrs::from([
            ("year".into(), AttrValue::Int(field("update_date")[..4].parse().unwrap())),
            ("month".into(), AttrValue::Int(field("update_date")[5..7].parse().unwrap())),
            ("primary".into(), AttrValue::Str(categories[0].clone())),
            ("categories".into(), AttrValue::List(categories)),
        ]);
        Paper { title: field("title"), body: field("abstract"), categories: field("categories"), attrs }
    };
    let mut papers: Vec<Paper> = BufReader::new(file).lines().map(paper).collect();
    // A stand-in for the order of a real segment, which is by vector cluster:
    // either way, papers on one topic end up next to each other.
    papers.sort_by(|a, b| a.categories.cmp(&b.categories));
    papers
}

/// The fastest of several runs, because the machine is shared and everything
/// that disturbs a run only makes it slower.
fn fastest(times: impl IntoIterator<Item = Duration>) -> Duration {
    times.into_iter().min().unwrap_or_default()
}

/// Continues the growth seen from half a sample to all of it.
fn extrapolate(half: usize, full: usize, times_larger: f64) -> f64 {
    full as f64 * (full as f64 / half as f64).powf(times_larger.log2())
}

#[tokio::test]
#[ignore = "needs a sample of the arXiv dump, see the module comment"]
async fn arxiv_text() {
    let papers = load();
    let docs: Vec<(&str, &str)> = papers.iter().map(|p| (p.title.as_str(), p.body.as_str())).collect();
    let raw: usize = docs.iter().map(|(t, b)| t.len() + b.len()).sum();
    let started = Instant::now();
    let built = build_text(&docs).unwrap();
    println!("{} docs, {:.1} MB of text, built in {:.1?}", docs.len(), raw as f64 / 1e6, started.elapsed());
    println!(
        "file {:.2} MB, cold {:.2} MB, hot {:.2} MB",
        built.bytes.len() as f64 / 1e6,
        (built.bytes.len() as u64 - built.hot_len) as f64 / 1e6,
        built.hot_len as f64 / 1e6
    );
    // Evenly spaced documents, so that growth is not mixed with changing topics.
    let part = |step| build_text(&docs.iter().step_by(step).copied().collect::<Vec<_>>()).unwrap();
    report_hot(&[part(4), part(2), built.clone()], docs.len());

    let (blobs, file) = store(&built);
    let started = Instant::now();
    let index = TextIndex::open(&blobs, &file).await.unwrap();
    println!("opened in {:.1?}, memory_bytes {:.2} MB", started.elapsed(), index.memory_bytes() as f64 / 1e6);

    let common = most_common_terms(&docs);
    println!(
        "vocabulary {} terms, {} of them in one document",
        common.len(),
        common.iter().filter(|t| t.1 == 1).count()
    );
    for query in QUERIES {
        measure(&blobs, &index, query, &terms(query)).await;
    }
    let worst: Vec<String> = common.iter().take(MAX_QUERY_TERMS).map(|(term, _)| term.clone()).collect();
    println!("commonest terms: {worst:?}");
    measure(&blobs, &index, "the 16 commonest terms", &worst).await;

    for query in [QUERIES[0], QUERIES[5], QUERIES[7]] {
        let query = terms(query);
        let stats = index.stats(&query);
        let started = Instant::now();
        let full = exhaustive(&query, &stats, &docs, 100, |_| true);
        println!("tail scoring costs {:.1?} per document", started.elapsed() / docs.len() as u32);
        assert_eq!(index.search(&blobs, &query, &stats, 100, None).await.unwrap().ranked, full);
    }
}

/// `files` hold a quarter, half and all of the documents.
fn report_hot(files: &[BuiltFile; 3], docs: usize) {
    let to_million = 1e6 / docs as f64;
    let (mut total, mut predicted, mut actual) = (0.0, 0.0, 0);
    for (tag, name) in SECTIONS {
        let sizes = files
            .each_ref()
            .map(|f| HotRegion::parse(kind::TEXT, f.bytes.clone()).unwrap().section(tag).unwrap().len());
        let million = extrapolate(sizes[1], sizes[2], to_million);
        total += million;
        predicted += extrapolate(sizes[0], sizes[1], 2.0);
        actual += sizes[2];
        println!(
            "  {name:<11} {:>9} bytes, {:.1}/doc, at 1M (EXTRAPOLATED) {:.1} MB",
            sizes[2],
            sizes[2] as f64 / docs as f64,
            million / 1e6
        );
    }
    println!("  hot total at 1M docs (EXTRAPOLATED) {:.1} MB", total / 1e6);
    println!(
        "  check: a quarter and a half predict {:.2} MB for all, actual {:.2} MB",
        predicted / 1e6,
        actual as f64 / 1e6
    );
}

fn most_common_terms(docs: &[(&str, &str)]) -> Vec<(String, u32)> {
    let mut counts: HashMap<String, (u32, usize)> = HashMap::new();
    for (row, (title, body)) in docs.iter().enumerate() {
        for term in terms(title).into_iter().chain(terms(body)) {
            let (df, last) = counts.entry(term).or_insert((0, usize::MAX));
            if *last != row {
                *df += 1;
                *last = row;
            }
        }
    }
    let mut counts: Vec<_> = counts.into_iter().map(|(term, (df, _))| (term, df)).collect();
    counts.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts
}

async fn measure(blobs: &MemBlobs, index: &TextIndex, label: &str, query: &[String]) {
    let stats = index.stats(query);
    let postings: u64 = stats.doc_freq.values().sum();
    let mut line =
        format!("{:<52} {:>2} terms {postings:>7} postings", label.chars().take(50).collect::<String>(), query.len());
    for k in [10, 100] {
        let mut times = Vec::new();
        for _ in 0..RUNS {
            let started = Instant::now();
            index.search(blobs, query, &stats, k, None).await.unwrap();
            times.push(started.elapsed());
        }
        line += &format!("  k={k} {:>7.1?}", fastest(times));
    }
    println!("{line}  read {:.1} KB", blobs.calls().last().unwrap().1 as f64 / 1e3);
}

#[tokio::test]
#[ignore = "needs a sample of the arXiv dump, see the module comment"]
async fn arxiv_filters() {
    let attrs: Vec<Attrs> = load().into_iter().map(|p| p.attrs).collect();
    let built = build_filters(&attrs).unwrap();
    let half = build_filters(&attrs.iter().step_by(2).cloned().collect::<Vec<_>>()).unwrap();
    let (blobs, file) = store(&built);
    let started = Instant::now();
    let index = FilterIndex::open(&blobs, &file).await.unwrap();
    println!("opened in {:.1?}, file {:.2} MB", started.elapsed(), built.hot_len as f64 / 1e6);
    let memory = index.memory_bytes();
    let (blobs, file) = store(&half);
    let half = FilterIndex::open(&blobs, &file).await.unwrap().memory_bytes();
    println!(
        "memory {:.2} MB, at 1M (EXTRAPOLATED) {:.1} MB",
        memory as f64 / 1e6,
        extrapolate(half, memory, 1e6 / attrs.len() as f64) / 1e6
    );

    let category = |c: &str| Filter::Eq { attr: "categories".into(), value: AttrValue::Str(c.into()) };
    let years = Filter::Range { attr: "year".into(), gte: Some(2009), lte: Some(2015) };
    for (label, filter) in [
        ("category", category("cs.IT")),
        ("year range", years.clone()),
        ("not a category", Filter::Not(Box::new(category("hep-ph")))),
        ("category and not years", Filter::And(vec![category("hep-ph"), Filter::Not(Box::new(years))])),
        (
            "exact list",
            Filter::Eq { attr: "categories".into(), value: AttrValue::List(vec!["cs.IT".into(), "math.IT".into()]) },
        ),
    ] {
        let times = (0..RUNS).map(|_| {
            let started = Instant::now();
            std::hint::black_box(index.eval(&filter));
            started.elapsed()
        });
        let took = fastest(times);
        let rows = index.eval(&filter);
        println!("{label:<24} {:>6} rows in {took:.1?}", rows.len());
        assert!(attrs.iter().zip(0u32..).all(|(a, row)| filter.matches(a) == rows.contains(row)));
    }
}
