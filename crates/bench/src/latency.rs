//! `latency`: response times over HTTP against a running server.
//!
//! Queries run one after another. That measures how long one visitor waits, not
//! how much load the server can take.

use std::path::PathBuf;

use anyhow::{Result, ensure};
use coldseek_core::{keys::Namespace, service::Mode};
use serde::Serialize;

use crate::{
    api::{Api, SearchBody, Timed},
    corpus::{QueryRow, read_rows},
    recall::QUERY_SOURCE,
    report::{Origin, RESULTS_DIR, Report},
    stats::Summary,
};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Base URL of the server, for example http://127.0.0.1:8080
    #[arg(long)]
    pub url: String,
    #[arg(long)]
    pub namespace: String,
    /// Queries file written by `prepare`.
    #[arg(long)]
    pub queries: PathBuf,
    /// Different queries sent first, to fill the cache the way other visitors would.
    #[arg(long, default_value_t = 200)]
    pub warmup: usize,
    /// Queries measured in each condition.
    #[arg(long, default_value_t = 200)]
    pub measured: usize,
    #[arg(long, value_delimiter = ',', default_values = ["hybrid"], value_parser = parse_mode)]
    pub modes: Vec<Mode>,
    #[arg(long, default_value_t = 10)]
    pub k: usize,
    #[arg(long)]
    pub probes: Option<usize>,
    /// Where the server and its storage run, for example "laptop, R2 in WEUR".
    #[arg(long)]
    pub setup: String,
    #[arg(long, default_value = RESULTS_DIR)]
    pub out: PathBuf,
}

fn parse_mode(s: &str) -> Result<Mode, String> {
    serde_json::from_value(s.into()).map_err(|_| "expected hybrid, vector or text".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Condition {
    /// The server has answered other queries, but not this one.
    Warm,
    /// The server has just answered this very query.
    Repeated,
    /// `fresh: true`: every block comes from object storage.
    Cold,
}

#[derive(Debug, Serialize)]
struct Measurement {
    mode: Mode,
    condition: Condition,
    client_us: Option<Summary>,
    server_us: Option<Summary>,
    embed_us: Option<Summary>,
    round_trips: Option<Summary>,
    bytes_fetched: Option<Summary>,
    storage_requests: Option<Summary>,
    rate_limited: u32,
}

pub async fn run(args: &Args) -> Result<()> {
    let origin = Origin::capture()?;
    let api = Api::new(&args.url, &Namespace::new(&args.namespace)?)?;
    let queries: Vec<String> = read_rows::<QueryRow>(&args.queries)?.map(|q| Ok(q?.query)).collect::<Result<_>>()?;
    let needed = args.warmup + args.measured;
    ensure!(args.measured > 0 && queries.len() >= needed, "need {needed} queries, the file has {}", queries.len());
    let (warmup, rest) = queries.split_at(args.warmup);

    let mut results = Vec::new();
    for mode in &args.modes {
        let plan = Plan { api: &api, mode: *mode, k: args.k, probes: args.probes };
        results.extend(plan.run(warmup, &rest[..args.measured]).await?);
    }
    let parameters = serde_json::json!({
        "url": args.url,
        "setup": args.setup,
        "namespace": args.namespace,
        "warmup_queries": args.warmup,
        "measured_queries": args.measured,
        "k": args.k,
        "probes": args.probes,
        "concurrency": 1,
        "query_source": QUERY_SOURCE,
    });
    let notes = vec![
        "client_us is what the caller waits for, network included. server_us is the server's own search time, and \
         embed_us the time to embed the query."
            .into(),
        "warm: other queries ran before, this one didn't. repeated: this query just ran, the best case. cold: the \
         block cache is skipped, but the parts of the index kept in memory are already loaded."
            .into(),
        "Percentiles are nearest rank. p95 needs 20 samples and p99 needs 100, otherwise they are null.".into(),
    ];
    Report::new(origin, "latency", parameters, notes, results).write(&args.out)?;
    Ok(())
}

struct Plan<'a> {
    api: &'a Api,
    mode: Mode,
    k: usize,
    probes: Option<usize>,
}

impl Plan<'_> {
    async fn run(&self, warmup: &[String], measured: &[String]) -> Result<Vec<Measurement>> {
        self.pass(warmup, false).await?;
        let mut out = Vec::new();
        for condition in [Condition::Warm, Condition::Repeated, Condition::Cold] {
            let timed = self.pass(measured, condition == Condition::Cold).await?;
            let row = summarize(self.mode, condition, &timed);
            if let Some(c) = &row.client_us {
                eprintln!("{:?} {condition:?}: p50 {} us, p95 {:?}, p99 {:?}", self.mode, c.p50, c.p95, c.p99);
            }
            out.push(row);
        }
        Ok(out)
    }

    async fn pass(&self, queries: &[String], fresh: bool) -> Result<Vec<Timed>> {
        let mut out = Vec::with_capacity(queries.len());
        for query in queries {
            let body = SearchBody { query, mode: self.mode, k: self.k, probes: self.probes, fresh };
            out.push(self.api.search(&body).await?);
        }
        Ok(out)
    }
}

fn summarize(mode: Mode, condition: Condition, timed: &[Timed]) -> Measurement {
    let of = |value: fn(&Timed) -> u64| Summary::of(&timed.iter().map(value).collect::<Vec<_>>());
    Measurement {
        mode,
        condition,
        client_us: of(|t| t.client_us),
        server_us: of(|t| t.reply.trace.total_us),
        embed_us: of(|t| t.reply.embed_us),
        round_trips: of(|t| t.reply.trace.round_trips.into()),
        bytes_fetched: of(|t| t.reply.trace.bytes_fetched),
        storage_requests: of(|t| t.reply.trace.reads.iter().map(|r| u64::from(r.requests)).sum()),
        rate_limited: timed.iter().map(|t| t.rate_limited).sum(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::tests::serve, testing::FakeEngine};

    #[tokio::test]
    async fn a_run_writes_warm_repeated_and_cold_results() {
        let dir = tempfile::tempdir().unwrap();
        let queries = dir.path().join("q.jsonl");
        let line = |i| format!("{{\"id\":\"q{i}\",\"query\":\"subject number{i}\"}}\n");
        std::fs::write(&queries, (0..30).map(line).collect::<String>()).unwrap();
        let args = Args {
            url: serve(FakeEngine::new(50), 2).await,
            namespace: "test".into(),
            queries,
            warmup: 5,
            measured: 25,
            modes: vec![Mode::Text],
            k: 5,
            probes: None,
            setup: "test".into(),
            out: dir.path().join("out"),
        };

        run(&args).await.unwrap();

        let file = std::fs::read_dir(&args.out).unwrap().next().unwrap().unwrap().path();
        let report: serde_json::Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        let results = report["results"].as_array().unwrap();
        let conditions: Vec<_> = results.iter().map(|r| r["condition"].as_str().unwrap()).collect();
        assert_eq!(conditions, ["warm", "repeated", "cold"]);
        assert_eq!(results[0]["bytes_fetched"]["p50"], 0);
        assert_eq!(results[2]["bytes_fetched"]["p50"], 4096);
        assert_eq!(results[2]["round_trips"]["max"], 1);
        assert_eq!(results[2]["storage_requests"]["p50"], 2);
        assert_eq!(results[0]["client_us"]["samples"], 25);
        assert!(results[0]["client_us"]["p99"].is_null(), "25 samples can't give a p99");
    }

    #[test]
    fn modes_are_spelled_as_in_the_api() {
        assert_eq!(parse_mode("vector"), Ok(Mode::Vector));
        assert!(parse_mode("Keyword").is_err());
    }
}
