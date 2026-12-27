//! `compare`: the same vectors and queries in Coldseek, Qdrant and pgvector.
//!
//! Each system is tuned to the same recall first, because a faster answer that
//! is more often wrong isn't better. Each one runs alone.

mod docker;
mod pgvector;
mod qdrant;
mod sweep;

use std::path::PathBuf;

use anyhow::{Result, ensure};
use coldseek_core::{keys::Namespace, service::Mode};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    api::{Api, SearchBody},
    corpus::QueryRow,
    recall::{Data, DataArgs, QUERY_SOURCE},
    report::{Origin, RESULTS_DIR, Report},
    truth::TruthSource,
};
use docker::{Compose, MemoryUse};
use sweep::{Sweep, Workload};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum System {
    Qdrant,
    QdrantInt8,
    Pgvector,
    PgvectorHalfvec,
}

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    pub data: DataArgs,
    #[arg(long, default_value_t = 10)]
    pub k: usize,
    /// Every system gets the cheapest setting that reaches this recall.
    #[arg(long, default_value_t = 0.95)]
    pub target_recall: f64,
    #[arg(long, value_enum, value_delimiter = ',',
          default_values = ["qdrant", "qdrant-int8", "pgvector", "pgvector-halfvec"])]
    pub systems: Vec<System>,
    /// Values of hnsw_ef and hnsw.ef_search to try, ascending.
    #[arg(long, value_delimiter = ',', default_values_t = [10, 16, 32, 64, 128, 256, 512])]
    pub ef: Vec<usize>,
    /// A running Coldseek server with the same documents loaded. It is left out
    /// of the comparison if this isn't given.
    #[arg(long, requires = "namespace")]
    pub coldseek_url: Option<String>,
    #[arg(long)]
    pub namespace: Option<String>,
    /// Docker container of that server, to read its memory use.
    #[arg(long)]
    pub coldseek_container: Option<String>,
    /// The server refuses more than 128.
    #[arg(long, value_delimiter = ',', default_values_t = [2, 4, 8, 16, 32, 64, 128])]
    pub probes: Vec<usize>,
    #[command(flatten)]
    pub docker: DockerArgs,
    #[arg(long, default_value = RESULTS_DIR)]
    pub out: PathBuf,
}

#[derive(Debug, Clone, clap::Args)]
pub struct DockerArgs {
    #[arg(long, default_value = "bench/compose.yaml")]
    pub compose_file: PathBuf,
    #[arg(long, default_value = "coldseek-compare")]
    pub project: String,
    /// As in the Compose file.
    #[arg(long, env = "QDRANT_PORT", default_value_t = 16333)]
    pub qdrant_port: u16,
    /// As in the Compose file.
    #[arg(long, env = "PG_PORT", default_value_t = 15432)]
    pub pg_port: u16,
}

#[derive(Debug, Serialize)]
struct Measured {
    system: String,
    version: String,
    /// Tag and digest of the Docker image.
    image: Option<String>,
    access: &'static str,
    load_ms: Option<u64>,
    /// Until the index was ready to serve.
    load_and_index_ms: Option<u64>,
    /// As reported by the system itself where possible.
    settings: Value,
    sweep: Sweep,
    memory: Option<MemoryUse>,
    disk_bytes: Option<u64>,
}

/// One failing system doesn't throw away hours of work on the others, but it
/// does show up in the file.
#[derive(Debug, Default, Serialize)]
struct Results {
    measured: Vec<Measured>,
    failed: Vec<String>,
}

pub async fn run(args: &Args) -> Result<()> {
    let origin = Origin::capture()?;
    ensure!(args.ef.is_sorted() && args.probes.is_sorted(), "values to try must be ascending");
    ensure!(args.ef.first().is_some_and(|ef| *ef >= args.k), "ef can't be smaller than k");
    let data = Data::load(&args.data)?;
    let truth =
        TruthSource { vectors: &data.vectors, id_of: &|r| data.ids[r as usize].clone(), exact: coldseek_vector::exact };
    let answers = truth.answers(&data.query_vectors, args.k, None);
    let work = Workload {
        vectors: &data.vectors,
        ids: &data.ids,
        queries: &data.query_vectors,
        answers: &answers,
        k: args.k,
        target_recall: args.target_recall,
    };

    let mut results = Results::default();
    if let (Some(url), Some(namespace)) = (&args.coldseek_url, &args.namespace) {
        let api = Api::new(url, &Namespace::new(namespace)?)?;
        results
            .measured
            .push(coldseek(&work, &api, &data.queries, &args.probes, args.coldseek_container.as_deref()).await?);
    }
    for system in &args.systems {
        match measure(*system, &work, &args.ef, &args.docker).await {
            Ok(measured) => results.measured.push(measured),
            Err(e) => results.failed.push(format!("{system:?}: {e:#}")),
        }
    }
    let parameters = json!({
        "documents": data.ids.len(),
        "dim": data.vectors.dim,
        "queries": data.queries.len(),
        "query_source": QUERY_SOURCE,
        "k": args.k,
        "target_recall": args.target_recall,
        "concurrency": 1,
        "coldseek_measured": args.coldseek_url.is_some(),
    });
    let failed = results.failed.join("\n");
    Report::new(origin, "compare", parameters, notes(), results).write(&args.out)?;
    ensure!(failed.is_empty(), "some systems could not be measured:\n{failed}");
    Ok(())
}

fn notes() -> Vec<String> {
    [
        "client_us is the time one client waits for one query, over a local connection, with warm caches. It includes \
         encoding the request and reading the reply.",
        "Coldseek receives text and embeds it, which is part of its time. The other systems receive the vector.",
        "Qdrant and Postgres keep their data on a local disk and Coldseek keeps it in object storage. They also do \
         more than vector search, and none of that is measured here.",
        "Qdrant and Postgres are restarted between building the index and answering queries, so memory used only for \
         building isn't counted against them.",
        "held_bytes is private plus shared memory. page_cache_bytes can be reclaimed by the kernel, but a system that \
         maps its files, as Qdrant does, needs them there to be fast. Look at both.",
        "Index settings are the defaults each project documents. The search setting is the first one tried that \
         reaches the target recall. chosen is null when none did.",
    ]
    .map(Into::into)
    .to_vec()
}

/// Starts one system, measures it and removes it, data included.
async fn measure(system: System, work: &Workload<'_>, ef: &[usize], docker: &DockerArgs) -> Result<Measured> {
    eprintln!("{system:?}");
    let compose = Compose::new(docker.compose_file.clone(), docker.project.clone());
    // Data left over from an interrupted run would be measured as well.
    compose.down()?;
    let qdrant = qdrant::Qdrant { url: format!("http://127.0.0.1:{}", docker.qdrant_port), compose: &compose };
    let pg_url = format!("host=127.0.0.1 port={} user=postgres dbname=postgres connect_timeout=5", docker.pg_port);
    let postgres = pgvector::Pgvector { url: pg_url, compose: &compose };
    match system {
        System::Qdrant => qdrant.measure(work, qdrant::Profile::Default, ef).await,
        System::QdrantInt8 => qdrant.measure(work, qdrant::Profile::Int8, ef).await,
        System::Pgvector => postgres.measure(work, pgvector::Profile::Vector, ef).await,
        System::PgvectorHalfvec => postgres.measure(work, pgvector::Profile::Halfvec, ef).await,
    }
}

async fn coldseek(
    work: &Workload<'_>,
    api: &Api,
    queries: &[QueryRow],
    probes: &[usize],
    container: Option<&str>,
) -> Result<Measured> {
    eprintln!("Coldseek");
    let search = async |q: usize, probes: usize| {
        let body =
            SearchBody { query: &queries[q].query, mode: Mode::Vector, k: work.k, probes: Some(probes), fresh: false };
        let timed = api.search(&body).await?;
        ensure!(timed.rate_limited == 0, "the server limits requests, which would distort the times");
        Ok(timed.reply.hits.into_iter().map(|h| h.id).collect())
    };
    Ok(Measured {
        system: "coldseek, vector mode".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        image: None,
        access: "REST, one keep-alive connection",
        load_ms: None,
        load_and_index_ms: None,
        settings: json!({"index": "IVF with 1-bit codes, reranked with int8 vectors"}),
        sweep: work.sweep("probes", probes, async |_| Ok(()), search).await?,
        memory: container.map(docker::container_memory).transpose()?,
        disk_bytes: None,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use coldseek_vector::Matrix;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    use super::*;
    use crate::{stats::Truth, testing::FakeEngine, truth::tests::reference};

    /// Unit vectors around random centres, since real embeddings form clusters.
    fn clustered(rows: usize, dim: usize, rng: &mut StdRng) -> Matrix {
        let centres: Vec<Vec<f32>> = (0..50).map(|_| (0..dim).map(|_| rng.random_range(-1.0..1.0)).collect()).collect();
        let mut data = Vec::with_capacity(rows * dim);
        for _ in 0..rows {
            let centre = &centres[rng.random_range(0..centres.len())];
            let row: Vec<f32> = centre.iter().map(|c| c + rng.random_range(-0.7..0.7)).collect();
            data.extend(coldseek_core::types::normalized(&row, dim).unwrap());
        }
        Matrix { dim, data }
    }

    fn truth(vectors: &Matrix, ids: &[String], queries: &Matrix) -> Vec<Truth> {
        TruthSource { vectors, id_of: &|r| ids[r as usize].clone(), exact: reference }.answers(queries, 10, None)
    }

    #[tokio::test]
    async fn coldseek_is_measured_over_http() {
        let engine = FakeEngine::new(100);
        let vectors = engine.matrix();
        let ids: Vec<String> = engine.docs.iter().map(|d| d.id.clone()).collect();
        // The test server embeds every query as the vector of document 0.
        let queries = Matrix { dim: vectors.dim, data: vectors.row(0).to_vec() };
        let answers = truth(&vectors, &ids, &queries);
        let work =
            Workload { vectors: &vectors, ids: &ids, queries: &queries, answers: &answers, k: 10, target_recall: 1.0 };
        let api = Api::new(&crate::api::tests::serve(engine, 0).await, &Namespace::new("test").unwrap()).unwrap();

        let rows = [QueryRow { id: "q".into(), query: "anything".into() }];
        let measured = coldseek(&work, &api, &rows, &[10, 100], None).await.unwrap();

        assert_eq!(measured.sweep.chosen.unwrap().value, 100);
        assert!(measured.sweep.points[0].recall < 1.0);
    }

    /// Needs Docker and both images. Everything it starts is named
    /// coldseek-worker5-* and removed at the end.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts Docker containers"]
    async fn smoke_test_with_real_qdrant_and_postgres() {
        let mut rng = StdRng::seed_from_u64(5);
        // Qdrant scans small segments without an index, up to about 10 MB each.
        let all = clustered(40_050, 512, &mut rng);
        let split = 40_000 * all.dim;
        let vectors = Matrix { dim: all.dim, data: all.data[..split].to_vec() };
        let queries = Matrix { dim: all.dim, data: all.data[split..].to_vec() };
        let ids: Vec<String> = (0..vectors.rows()).map(|r| format!("p{r}")).collect();
        let answers = truth(&vectors, &ids, &queries);
        let work =
            Workload { vectors: &vectors, ids: &ids, queries: &queries, answers: &answers, k: 10, target_recall: 0.9 };
        let docker = DockerArgs {
            compose_file: concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench/compose.yaml").into(),
            project: "coldseek-worker5".into(),
            qdrant_port: 16333,
            pg_port: 15432,
        };

        let mut seen = HashSet::new();
        for system in [System::Qdrant, System::QdrantInt8, System::Pgvector, System::PgvectorHalfvec] {
            let measured = measure(system, &work, &[10, 40, 160, 400], &docker).await.unwrap();
            println!("{}", serde_json::to_string_pretty(&measured).unwrap());
            if matches!(system, System::Qdrant | System::QdrantInt8) {
                assert!(measured.settings["indexed_vectors"].as_u64().unwrap() > 0, "the index was not used");
            }
            let best = measured.sweep.points.last().unwrap();
            assert!(best.recall > 0.9, "{system:?} finds only {}", best.recall);
            assert!(measured.memory.unwrap().held_bytes > 10 << 20);
            assert!(measured.disk_bytes.unwrap() > 1 << 20);
            assert!(measured.image.unwrap().contains("sha256:"));
            assert!(seen.insert(measured.system));
        }
    }
}
