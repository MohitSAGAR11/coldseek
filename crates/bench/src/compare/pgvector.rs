//! Postgres with pgvector, following the setup its README recommends: load with
//! binary COPY, then build an HNSW index in parallel, then query by inner product.

use std::{
    future::poll_fn,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures::pin_mut;
use pgvector::Vector;
use serde_json::{Value, json};
use tokio_postgres::{AsyncMessage, Client, NoTls, binary_copy::BinaryCopyInWriter, types::Type};

use super::{Measured, docker::Compose, sweep::Workload};

const SERVICE: &str = "postgres";
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// The image restarts Postgres once while it sets up, so one answer isn't enough.
const STABLE_CONNECTS: usize = 3;
const PLAN_WIDTH: usize = 100;
const SETTINGS: [&str; 6] = [
    "shared_buffers",
    "maintenance_work_mem",
    "max_parallel_maintenance_workers",
    "work_mem",
    "effective_cache_size",
    "random_page_cost",
];

#[derive(Debug, Clone, Copy)]
pub enum Profile {
    Vector,
    /// Half-precision index, which pgvector offers to make indexes smaller.
    Halfvec,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Self::Vector => "pgvector, HNSW index",
            Self::Halfvec => "pgvector, HNSW index on half-precision vectors",
        }
    }

    /// `m` and `ef_construction` are spelled out, but are pgvector's defaults.
    fn index(self, dim: usize) -> String {
        let column = match self {
            Self::Vector => "embedding vector_ip_ops".to_string(),
            Self::Halfvec => format!("(embedding::halfvec({dim})) halfvec_ip_ops"),
        };
        format!("CREATE INDEX papers_embedding ON papers USING hnsw ({column}) WITH (m = 16, ef_construction = 64)")
    }

    fn query(self, dim: usize) -> String {
        match self {
            Self::Vector => "SELECT id FROM papers ORDER BY embedding <#> $1 LIMIT $2".into(),
            Self::Halfvec => {
                format!(
                    "SELECT id FROM papers ORDER BY embedding::halfvec({dim}) <#> $1::vector::halfvec({dim}) LIMIT $2"
                )
            }
        }
    }
}

pub struct Pgvector<'a> {
    pub url: String,
    pub compose: &'a Compose,
}

type Notices = Arc<Mutex<Vec<String>>>;

impl Pgvector<'_> {
    pub async fn measure(&self, work: &Workload<'_>, profile: Profile, ef: &[usize]) -> Result<Measured> {
        self.compose.up(SERVICE)?;
        let notices = Notices::default();
        let dim = work.vectors.dim;
        let index = profile.index(dim);
        let (load_ms, ready_ms) = {
            let mut db = self.ready(&notices).await?;
            let started = Instant::now();
            upload(&mut db, work).await?;
            let load_ms = started.elapsed().as_millis() as u64;
            db.batch_execute(&index).await?;
            db.batch_execute("VACUUM ANALYZE papers").await?;
            db.batch_execute("CHECKPOINT").await?;
            (load_ms, started.elapsed().as_millis() as u64)
        };

        self.compose.restart(SERVICE)?;
        let db = self.ready(&notices).await?;
        let settings = settings(&db, &profile, dim, &index, &notices, work).await?;
        let statement = db.prepare(&profile.query(dim)).await?;
        let set = async |ef: usize| Ok(db.batch_execute(&format!("SET hnsw.ef_search = {ef}")).await?);
        let search = async |q: usize, _| {
            let query = Vector::from(work.queries.row(q).to_vec());
            let rows = db.query(&statement, &[&query, &(work.k as i64)]).await?;
            rows.iter().map(|r| work.ids.get(r.get::<_, i32>(0) as usize).cloned().context("unknown id")).collect()
        };
        let sweep = work.sweep("hnsw.ef_search", ef, set, search).await?;
        let version: String =
            db.query_one("SELECT extversion FROM pg_extension WHERE extname = 'vector'", &[]).await?.get(0);
        Ok(Measured {
            system: profile.name().into(),
            version: format!("pgvector {version}"),
            image: Some(self.compose.image(SERVICE)?),
            access: "Postgres protocol, one connection, prepared statement",
            load_ms: Some(load_ms),
            load_and_index_ms: Some(ready_ms),
            settings,
            sweep,
            memory: Some(self.compose.memory(SERVICE)?),
            disk_bytes: Some(size(&db, "SELECT pg_database_size(current_database())").await?),
        })
    }

    async fn ready(&self, notices: &Notices) -> Result<Client> {
        let started = Instant::now();
        let mut stable = 0;
        loop {
            match connect(&self.url, notices).await {
                Ok(db) => {
                    stable += 1;
                    if stable == STABLE_CONNECTS {
                        return Ok(db);
                    }
                }
                Err(e) => {
                    stable = 0;
                    ensure!(started.elapsed() < START_TIMEOUT, "postgres did not start: {e:#}");
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// Keeps what the server says, such as pgvector's warning that an index no
/// longer fits in `maintenance_work_mem`. That would make the comparison unfair.
async fn connect(url: &str, notices: &Notices) -> Result<Client> {
    let (client, mut connection) = tokio_postgres::connect(url, NoTls).await?;
    let notices = notices.clone();
    tokio::spawn(async move {
        while let Some(message) = poll_fn(|cx| connection.poll_message(cx)).await {
            match message {
                Ok(AsyncMessage::Notice(n)) => {
                    notices.lock().unwrap_or_else(PoisonError::into_inner).push(format!(
                        "{}: {}",
                        n.severity(),
                        n.message()
                    ));
                }
                Ok(_) => {}
                // The client sees the same failure on its next query.
                Err(_) => break,
            }
        }
    });
    client.simple_query("SELECT 1").await?;
    Ok(client)
}

async fn upload(db: &mut Client, work: &Workload<'_>) -> Result<()> {
    let dim = work.vectors.dim;
    db.batch_execute("CREATE EXTENSION IF NOT EXISTS vector").await?;
    db.batch_execute(&format!("CREATE TABLE papers (id integer PRIMARY KEY, embedding vector({dim}))")).await?;
    let vector_type = db.query_one("SELECT 'vector'::regtype::oid", &[]).await?.get::<_, u32>(0);
    let statement = db.prepare("SELECT $1::vector").await?;
    let vector: Type = statement.params()[0].clone();
    ensure!(vector.oid() == vector_type, "unexpected type for vectors");

    let sink = db.copy_in("COPY papers (id, embedding) FROM STDIN BINARY").await?;
    let writer = BinaryCopyInWriter::new(sink, &[Type::INT4, vector]);
    pin_mut!(writer);
    for row in 0..work.vectors.rows() {
        let embedding = Vector::from(work.vectors.row(row).to_vec());
        writer.as_mut().write(&[&(row as i32), &embedding]).await?;
    }
    let copied = writer.finish().await?;
    ensure!(copied == work.vectors.rows() as u64, "copied {copied} of {} rows", work.vectors.rows());
    Ok(())
}

async fn size(db: &Client, sql: &str) -> Result<u64> {
    Ok(db.query_one(sql, &[]).await?.get::<_, i64>(0) as u64)
}

async fn settings(
    db: &Client,
    profile: &Profile,
    dim: usize,
    index: &str,
    notices: &Notices,
    work: &Workload<'_>,
) -> Result<Value> {
    let mut server = serde_json::Map::new();
    for name in SETTINGS {
        let value: String = db.query_one("SELECT current_setting($1)", &[&name]).await?.get(0);
        server.insert(name.into(), value.into());
    }
    let explain = db.prepare(&format!("EXPLAIN {}", profile.query(dim))).await?;
    let query = Vector::from(work.queries.row(0).to_vec());
    let rows = db.query(&explain, &[&query, &(work.k as i64)]).await?;
    // The plan repeats the whole query vector, which is only noise here.
    let line = |row: &tokio_postgres::Row| row.get::<_, String>(0).chars().take(PLAN_WIDTH).collect::<String>();
    let plan: Vec<String> = rows.iter().map(line).collect();
    // Without the index Postgres scans everything, and the result would be
    // perfect recall at a misleading speed.
    ensure!(plan.iter().any(|l| l.contains("papers_embedding")), "the index is not used: {plan:?}");
    Ok(json!({
        "server": server,
        "postgres": db.query_one("SELECT version()", &[]).await?.get::<_, String>(0),
        "index": index,
        "query": profile.query(dim),
        "plan": plan,
        "index_bytes": size(db, "SELECT pg_relation_size('papers_embedding')").await?,
        "server_messages": *notices.lock().unwrap_or_else(PoisonError::into_inner),
    }))
}
