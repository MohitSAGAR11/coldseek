//! `recall`: how many of the true nearest neighbours a search finds, and how
//! that changes with the number of clusters probed.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use coldseek_core::{
    Filter,
    keys::Namespace,
    service::{Mode, SearchRequest, SearchService},
};
use coldseek_engine::{Engine, EngineConfig};
use coldseek_vector::Matrix;
use futures::{StreamExt, TryStreamExt, stream};
use roaring::RoaringBitmap;
use serde::Serialize;

use crate::{
    corpus::{DocRow, QueryRow, read_rows},
    filters::{FilterCounts, PickedFilter},
    report::{Origin, RESULTS_DIR, Report},
    stats::{Truth, mean},
    truth::TruthSource,
    vecfile::Reader,
};

const SELECTIVITIES: [f64; 3] = [0.1, 0.01, 0.001];
/// Searches in flight at once. Recall doesn't depend on it.
const CONCURRENT: usize = 8;

pub const QUERY_SOURCE: &str = "Titles of real arXiv papers that are not in the indexed sample.";

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    pub data: DataArgs,
    #[arg(long)]
    pub namespace: String,
    #[arg(long, default_value_t = 10)]
    pub k: usize,
    #[arg(long, value_delimiter = ',', default_values_t = [1, 2, 4, 8, 16, 32, 64, 128])]
    pub probes: Vec<usize>,
    #[arg(long, default_value = RESULTS_DIR)]
    pub out: PathBuf,
}

/// The four files that `prepare` and `embed` leave behind.
#[derive(Debug, Clone, clap::Args)]
pub struct DataArgs {
    #[arg(long)]
    pub docs: PathBuf,
    #[arg(long)]
    pub vectors: PathBuf,
    #[arg(long)]
    pub queries: PathBuf,
    #[arg(long)]
    pub query_vectors: PathBuf,
}

/// Documents and queries, loaded and checked against each other.
pub struct Data {
    pub ids: Vec<String>,
    pub vectors: Matrix,
    pub queries: Vec<QueryRow>,
    pub query_vectors: Matrix,
    filters: Vec<PickedFilter>,
}

impl Data {
    pub fn load(args: &DataArgs) -> Result<Self> {
        let queries: Vec<QueryRow> = read_rows(&args.queries)?.collect::<Result<_>>()?;
        let query_vectors = Reader::open(&args.query_vectors)?.check_source(&args.queries)?.into_matrix()?;
        ensure!(query_vectors.rows() == queries.len(), "queries and query vectors differ in number");
        let (ids, filters) = survey(&args.docs, &queries)?;
        let vectors = Reader::open(&args.vectors)?.check_source(&args.docs)?.into_matrix()?;
        ensure!(vectors.rows() == ids.len(), "documents and vectors differ in number");
        ensure!(vectors.dim == query_vectors.dim, "documents and queries differ in dimensions");
        Ok(Self { ids, vectors, queries, query_vectors, filters })
    }
}

/// Reads ids and picks filters. Fails if a query's own paper is in the sample,
/// since such a query would be too easy.
fn survey(docs: &Path, queries: &[QueryRow]) -> Result<(Vec<String>, Vec<PickedFilter>)> {
    let held_out: HashSet<&str> = queries.iter().map(|q| q.id.as_str()).collect();
    let mut counts = FilterCounts::default();
    let mut ids = Vec::new();
    for doc in read_rows::<DocRow>(docs)? {
        let doc = doc?;
        ensure!(!held_out.contains(doc.id.as_str()), "query paper {} is in the sample", doc.id);
        counts.add(&doc.attrs);
        ids.push(doc.id);
    }
    let pick = |s: &f64| counts.closest(*s).context("the document file is empty");
    let filters = SELECTIVITIES.iter().map(pick).collect::<Result<_>>()?;
    Ok((ids, filters))
}

fn rows_matching(docs: &Path, filter: &Filter) -> Result<RoaringBitmap> {
    let mut rows = RoaringBitmap::new();
    for (row, doc) in read_rows::<DocRow>(docs)?.enumerate() {
        if filter.matches(&doc?.attrs) {
            rows.insert(row as u32);
        }
    }
    Ok(rows)
}

#[derive(Debug, Serialize)]
struct Scenario {
    /// Null means every document may be returned.
    filter: Option<PickedFilter>,
    /// Queries with at least one correct answer. The others can't be scored.
    queries_scored: usize,
    sweep: Vec<Point>,
}

#[derive(Debug, Serialize)]
struct Point {
    probes: usize,
    recall: f64,
    /// Share of queries that returned fewer hits than exist.
    incomplete: f64,
    mean_vectors_scanned: f64,
}

pub async fn run(args: &Args) -> Result<()> {
    let origin = Origin::capture()?;
    let ns = Namespace::new(&args.namespace)?;
    let data = Data::load(&args.data)?;
    let config = EngineConfig { dim: data.vectors.dim, ..EngineConfig::default() };
    let engine: Arc<dyn SearchService> = Arc::new(Engine::new(coldseek_storage::store_from_env()?, config));
    let stats = engine.stats(&ns).await?;
    let documents = data.ids.len() as u64;
    ensure!(stats.documents == documents, "the namespace has {} documents, the file {documents}", stats.documents);

    let truth =
        TruthSource { vectors: &data.vectors, id_of: &|r| data.ids[r as usize].clone(), exact: coldseek_vector::exact };
    let mut scenarios = Vec::new();
    for filter in std::iter::once(None).chain(data.filters.iter().cloned().map(Some)) {
        let allow = filter.as_ref().map(|f| rows_matching(&args.data.docs, &f.filter)).transpose()?;
        let answers = truth.answers(&data.query_vectors, args.k, allow.as_ref());
        let probe = Probe { service: &*engine, ns: &ns, queries: &data.query_vectors, answers: &answers, k: args.k };
        scenarios.push(probe.scenario(filter, &args.probes).await?);
    }

    let parameters = serde_json::json!({
        "k": args.k,
        "documents": documents,
        "dim": data.vectors.dim,
        "queries": data.queries.len(),
        "query_source": QUERY_SOURCE,
        "mode": "vector",
        "documents_file": args.data.docs.file_name().map(|f| f.to_string_lossy()),
    });
    let notes = vec![
        "Truth is an exact comparison of each query with every allowed vector.".into(),
        "A returned document that ties with the last correct one counts as correct.".into(),
        "Filters are the category, year, or category in a year whose real selectivity is closest to 10%, 1% and 0.1%."
            .into(),
        "Recall compares with exact search on the same embeddings. It doesn't say whether results are relevant.".into(),
    ];
    Report::new(origin, "recall", parameters, notes, scenarios).write(&args.out)?;
    Ok(())
}

struct Probe<'a> {
    service: &'a dyn SearchService,
    ns: &'a Namespace,
    queries: &'a Matrix,
    answers: &'a [Truth],
    k: usize,
}

impl Probe<'_> {
    async fn scenario(&self, filter: Option<PickedFilter>, probes: &[usize]) -> Result<Scenario> {
        let mut sweep = Vec::new();
        for probes in probes {
            let point = self.point(*probes, filter.as_ref().map(|f| &f.filter)).await?;
            let share = filter.as_ref().map_or(1.0, |f| f.selectivity);
            eprintln!("selectivity {share:.4}, probes {probes}: recall@{} {:.4}", self.k, point.recall);
            sweep.push(point);
        }
        Ok(Scenario { filter, queries_scored: self.answers.iter().filter(|a| a.expected > 0).count(), sweep })
    }

    async fn point(&self, probes: usize, filter: Option<&Filter>) -> Result<Point> {
        let search = |q: usize| async move {
            let request = SearchRequest {
                mode: Mode::Vector,
                text: String::new(),
                vector: Some(self.queries.row(q).to_vec()),
                k: self.k,
                filter: filter.cloned(),
                probes: Some(probes),
                fresh: false,
            };
            let response = self.service.search(self.ns, request).await?;
            let ids: Vec<String> = response.hits.into_iter().map(|h| h.id).collect();
            let recall = self.answers[q].recall(&ids, self.k);
            anyhow::Ok((recall, ids.len() < self.answers[q].expected, response.trace.vectors_scanned as f64))
        };
        let searches = stream::iter(0..self.queries.rows()).map(search).buffer_unordered(CONCURRENT);
        let done: Vec<(Option<f64>, bool, f64)> = searches.try_collect().await?;
        let scored: Vec<f64> = done.iter().filter_map(|d| d.0).collect();
        Ok(Point {
            probes,
            recall: mean(&scored).context("no query has a correct answer")?,
            incomplete: done.iter().filter(|d| d.1).count() as f64 / done.len() as f64,
            mean_vectors_scanned: mean(&done.iter().map(|d| d.2).collect::<Vec<_>>()).unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use coldseek_core::AttrValue;

    use super::*;
    use crate::{testing::FakeEngine, truth::tests::reference};

    fn ns() -> Namespace {
        Namespace::new("test").unwrap()
    }

    async fn recall_of(engine: &FakeEngine, probes: usize, filter: Option<Filter>) -> Point {
        let vectors = engine.matrix();
        let allow = filter.as_ref().map(|f| engine.rows_matching(f));
        let source =
            TruthSource { vectors: &vectors, id_of: &|r| engine.docs[r as usize].id.clone(), exact: reference };
        let queries = Matrix { dim: vectors.dim, data: [vectors.row(3), vectors.row(40)].concat() };
        let answers = source.answers(&queries, 10, allow.as_ref());
        let probe = Probe { service: engine, ns: &ns(), queries: &queries, answers: &answers, k: 10 };
        probe.point(probes, filter.as_ref()).await.unwrap()
    }

    #[tokio::test]
    async fn an_exact_engine_has_perfect_recall() {
        let point = recall_of(&FakeEngine::new(200), usize::MAX, None).await;
        assert_eq!((point.recall, point.incomplete), (1.0, 0.0));
    }

    #[tokio::test]
    async fn an_engine_that_looks_at_less_finds_less() {
        // The fake looks at `probes` documents only.
        let engine = FakeEngine::new(200);
        let (few, more) = (recall_of(&engine, 20, None).await, recall_of(&engine, 150, None).await);
        assert!(few.recall < more.recall && more.recall < 1.0, "{few:?} {more:?}");
        assert_eq!(few.mean_vectors_scanned, 20.0);
    }

    #[tokio::test]
    async fn filtered_recall_is_scored_against_filtered_truth() {
        let engine = FakeEngine::new(200);
        let filter = Filter::Eq { attr: "year".into(), value: AttrValue::Int(2001) };
        let matching = engine.rows_matching(&filter).len();
        assert!(matching > 0 && matching < 200);
        assert_eq!(recall_of(&engine, usize::MAX, Some(filter)).await.recall, 1.0);
    }

    #[test]
    fn a_query_paper_inside_the_sample_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("d.jsonl");
        std::fs::write(&docs, r#"{"id":"1","title":"t","text":"x","attrs":{"year":2024}}"#).unwrap();
        let query = |id: &str| vec![QueryRow { id: id.into(), query: "t".into() }];
        assert!(survey(&docs, &query("1")).unwrap_err().to_string().contains("in the sample"));
        assert_eq!(survey(&docs, &query("2")).unwrap().1.len(), 3);
    }
}
