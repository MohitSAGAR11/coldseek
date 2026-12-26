//! Qdrant over its REST API.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Method};
use serde_json::{Value, json};

use super::{Measured, docker::Compose, sweep::Workload};

const SERVICE: &str = "qdrant";
const COLLECTION: &str = "papers";
const BATCH: usize = 1000;
const START_TIMEOUT: Duration = Duration::from_secs(120);
const INDEX_TIMEOUT: Duration = Duration::from_secs(3 * 3600);
const POLL: Duration = Duration::from_secs(1);
/// Indexing starts a moment after the upload, so one "green" isn't enough.
const STABLE_POLLS: usize = 5;

#[derive(Debug, Clone, Copy)]
pub enum Profile {
    /// Everything in memory, all settings at their defaults.
    Default,
    /// What the Qdrant documentation recommends for low memory use: int8
    /// vectors in memory, full vectors on disk.
    Int8,
}

impl Profile {
    fn collection(self, dim: usize) -> Value {
        // The vectors have unit length, where dot product equals cosine.
        match self {
            Self::Default => json!({"vectors": {"size": dim, "distance": "Dot"}}),
            Self::Int8 => json!({
                "vectors": {"size": dim, "distance": "Dot", "on_disk": true},
                "quantization_config": {"scalar": {"type": "int8", "quantile": 0.99, "always_ram": true}},
            }),
        }
    }

    /// int8 scores alone stop short of full recall however far the search goes.
    /// Qdrant's documentation advises fetching more candidates and scoring them
    /// again with the full vectors.
    fn search_params(self, ef: usize) -> Value {
        match self {
            Self::Default => json!({"hnsw_ef": ef}),
            Self::Int8 => json!({"hnsw_ef": ef, "quantization": {"rescore": true, "oversampling": 2.0}}),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Default => "qdrant, default settings",
            Self::Int8 => "qdrant, int8 vectors in memory and full vectors on disk",
        }
    }
}

pub struct Qdrant<'a> {
    pub url: String,
    pub compose: &'a Compose,
}

impl Qdrant<'_> {
    pub async fn measure(&self, work: &Workload<'_>, profile: Profile, ef: &[usize]) -> Result<Measured> {
        self.compose.up(SERVICE)?;
        let api = Rest { client: Client::new(), url: &self.url };
        let version = api.ready().await?;
        api.call(Method::PUT, &format!("/collections/{COLLECTION}"), Some(&profile.collection(work.vectors.dim)))
            .await?;

        let started = Instant::now();
        api.upload(work).await?;
        let load_ms = started.elapsed().as_millis() as u64;
        api.wait_until_indexed(work.vectors.rows() as u64).await?;
        let ready_ms = started.elapsed().as_millis() as u64;

        self.compose.restart(SERVICE)?;
        api.ready().await?;
        let info = api.wait_until_indexed(work.vectors.rows() as u64).await?;
        let sweep = work
            .sweep("hnsw_ef", ef, async |_| Ok(()), async |q, ef| api.query(work, q, profile.search_params(ef)).await)
            .await?;
        Ok(Measured {
            system: profile.name().into(),
            version: format!("qdrant {version}"),
            image: Some(self.compose.image(SERVICE)?),
            access: "REST, one keep-alive connection",
            load_ms: Some(load_ms),
            load_and_index_ms: Some(ready_ms),
            settings: json!({
                "collection": info["config"],
                "indexed_vectors": info["indexed_vectors_count"],
                "search_params": profile.search_params(sweep.points[0].value),
            }),
            sweep,
            memory: Some(self.compose.memory(SERVICE)?),
            disk_bytes: Some(self.compose.disk_bytes(SERVICE, "/qdrant/storage")?),
        })
    }
}

struct Rest<'a> {
    client: Client,
    url: &'a str,
}

impl Rest<'_> {
    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let mut request = self.client.request(method, format!("{}{path}", self.url));
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await?;
        let status = response.status();
        let reply: Value = response.json().await?;
        ensure!(status.is_success(), "qdrant {path} answered {status}: {}", reply["status"]);
        Ok(reply)
    }

    async fn ready(&self) -> Result<String> {
        let started = Instant::now();
        loop {
            if let Ok(reply) = self.call(Method::GET, "/", None).await {
                return Ok(reply["version"].as_str().unwrap_or_default().to_string());
            }
            ensure!(started.elapsed() < START_TIMEOUT, "qdrant did not start");
            tokio::time::sleep(POLL).await;
        }
    }

    async fn upload(&self, work: &Workload<'_>) -> Result<()> {
        let rows = work.vectors.rows();
        for start in (0..rows).step_by(BATCH) {
            let end = (start + BATCH).min(rows);
            let vectors: Vec<&[f32]> = (start..end).map(|r| work.vectors.row(r)).collect();
            let body = json!({"batch": {"ids": (start..end).collect::<Vec<_>>(), "vectors": vectors}});
            // Only the last batch waits. Updates are applied in order, so all
            // the others are done by then.
            let path = format!("/collections/{COLLECTION}/points?wait={}", end == rows);
            self.call(Method::PUT, &path, Some(&body)).await?;
        }
        Ok(())
    }

    async fn wait_until_indexed(&self, rows: u64) -> Result<Value> {
        let started = Instant::now();
        let mut green = 0;
        while started.elapsed() < INDEX_TIMEOUT {
            let mut info = self.call(Method::GET, &format!("/collections/{COLLECTION}"), None).await?["result"].take();
            green = if info["status"] == "green" { green + 1 } else { 0 };
            if info["status"] == "grey" {
                // After a restart, Qdrant holds back pending work until the next
                // update. Its documentation suggests an empty one.
                let nothing = json!({"optimizers_config": {}});
                self.call(Method::PATCH, &format!("/collections/{COLLECTION}"), Some(&nothing)).await?;
            }
            if green == STABLE_POLLS {
                ensure!(info["points_count"] == rows, "qdrant has {} of {rows} points", info["points_count"]);
                return Ok(info.take());
            }
            tokio::time::sleep(POLL).await;
        }
        bail!("qdrant was still indexing after {INDEX_TIMEOUT:?}")
    }

    async fn query(&self, work: &Workload<'_>, q: usize, params: Value) -> Result<Vec<String>> {
        let body = json!({"query": work.queries.row(q), "limit": work.k, "params": params});
        let reply = self.call(Method::POST, &format!("/collections/{COLLECTION}/points/query"), Some(&body)).await?;
        let points = reply["result"]["points"].as_array().context("no points in the reply")?;
        let id = |p: &Value| Some(work.ids.get(p["id"].as_u64()? as usize)?.clone());
        points.iter().map(|p| id(p).context("unknown id in the reply")).collect()
    }
}
