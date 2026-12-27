//! `publish`: copies a finished namespace from this machine to the store named by
//! the environment.
//!
//! Files that are already there are skipped, so an interrupted run can simply be
//! started again. The manifest goes last: until then no server sees anything.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use coldseek_core::{Error, FileRef, Manifest, SegmentMeta, keys::Namespace};
use coldseek_storage::{ManifestStore, WalReader, store_from_env};
use futures::TryStreamExt;
use object_store::{
    Error as StoreError, ObjectStore, ObjectStoreExt, WriteMultipart, local::LocalFileSystem, path::Path,
};

/// Small enough to finish well within the client's timeout over a slow line.
const PART: usize = 8 << 20;
const PARTS_AT_ONCE: usize = 4;
const ATTEMPTS: u32 = 4;
const PAUSE: Duration = Duration::from_secs(5);
const REPORT_EVERY: Duration = Duration::from_secs(30);

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Directory of the local store, as given to `load` in COLDSEEK_STORE=local:<directory>.
    #[arg(long)]
    pub from: PathBuf,
    #[arg(long)]
    pub namespace: String,
}

pub async fn run(args: &Args) -> Result<()> {
    let from = LocalFileSystem::new_with_prefix(&args.from).with_context(|| format!("{}", args.from.display()))?;
    copy(Arc::new(from), store_from_env()?, &Namespace::new(&args.namespace)?).await
}

async fn copy(from: Arc<dyn ObjectStore>, to: Arc<dyn ObjectStore>, ns: &Namespace) -> Result<()> {
    let name = ns.as_str();
    let (source, _) =
        ManifestStore::new(from.clone(), ns.clone()).load().await?.with_context(|| format!("no {name}"))?;
    let unindexed = WalReader::new(from.clone(), ns.clone()).tail(source.wal_indexed).await?.len();
    ensure!(unindexed == 0, "{name} has {unindexed} log entries that aren't indexed, and only the index is copied");
    let target = ManifestStore::new(to.clone(), ns.clone());
    ensure!(target.load().await?.is_none(), "{name} already exists there");

    for file in source.segments.iter().flat_map(files) {
        copy_file(&from, &to, file).await?;
    }
    // The log and its history stay behind, so this is a new namespace.
    let manifest = Manifest { segments: source.segments, ..Manifest::empty(source.dim) };
    match target.create(&manifest).await {
        Ok(_) => println!("{name} is published"),
        Err(Error::Conflict(_)) => bail!("somebody else created {name} meanwhile"),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn files(segment: &SegmentMeta) -> impl Iterator<Item = &FileRef> {
    let always = [&segment.filters, &segment.text, &segment.vectors, &segment.docs];
    always.into_iter().chain(&segment.raw).chain(&segment.tombstones)
}

async fn copy_file(from: &Arc<dyn ObjectStore>, to: &Arc<dyn ObjectStore>, file: &FileRef) -> Result<()> {
    let at = Path::from(file.key.as_str());
    let mut attempt = 1;
    loop {
        if size(to, &at).await? == Some(file.len) {
            println!("{at}: there, {} MB", file.len >> 20);
            return Ok(());
        }
        match upload(from, to, file).await {
            Ok(()) => {}
            Err(e) if attempt == ATTEMPTS => return Err(e.context(format!("uploading {at}"))),
            Err(e) => {
                eprintln!("{at}: attempt {attempt} failed, trying again: {e:#}");
                tokio::time::sleep(PAUSE * attempt).await;
            }
        }
        attempt += 1;
        ensure!(attempt <= ATTEMPTS + 1, "{at} still has the wrong size after {ATTEMPTS} uploads");
    }
}

async fn size(store: &Arc<dyn ObjectStore>, at: &Path) -> Result<Option<u64>> {
    match store.head(at).await {
        Ok(meta) => Ok(Some(meta.size)),
        Err(StoreError::NotFound { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Holds a few parts in memory, never the whole file.
async fn upload(from: &Arc<dyn ObjectStore>, to: &Arc<dyn ObjectStore>, file: &FileRef) -> Result<()> {
    let at = Path::from(file.key.as_str());
    let found = from.get(&at).await?;
    ensure!(found.meta.size == file.len, "{at} has {} bytes here, but the manifest says {}", found.meta.size, file.len);
    let (started, sent) = (Instant::now(), AtomicU64::new(0));
    let mut parts = WriteMultipart::new_with_chunk_size(to.put_multipart(&at).await?, PART);
    let mut bytes = found.into_stream();
    let mut reported = Instant::now();
    while let Some(chunk) = bytes.try_next().await? {
        parts.wait_for_capacity(PARTS_AT_ONCE).await?;
        sent.fetch_add(chunk.len() as u64, Relaxed);
        parts.write(&chunk);
        if reported.elapsed() >= REPORT_EVERY {
            reported = Instant::now();
            let (sent, seconds) = (sent.load(Relaxed), started.elapsed().as_secs_f64());
            println!("{at}: {} of {} MB, {:.1} MB/s", sent >> 20, file.len >> 20, sent as f64 / 1e6 / seconds);
        }
    }
    parts.finish().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use coldseek_core::{
        Document,
        service::{Mode, SearchRequest, SearchService},
    };
    use coldseek_engine::{Engine, EngineConfig};
    use object_store::memory::InMemory;

    use super::*;

    fn ns() -> Namespace {
        Namespace::new("papers").unwrap()
    }
    fn engine(store: &Arc<dyn ObjectStore>) -> Engine {
        Engine::new(store.clone(), EngineConfig { dim: 2, compact_after: None, ..EngineConfig::default() })
    }
    fn document(i: usize) -> Document {
        let (id, title) = (i.to_string(), format!("Paper {i}"));
        Document { id, vector: vec![1.0, i as f32], title, text: "About search".into(), attrs: Default::default() }
    }
    async fn source() -> Arc<dyn ObjectStore> {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        engine(&store).bulk_load(&ns(), (0..300).map(document).collect()).await.unwrap();
        store
    }
    async fn found(store: &Arc<dyn ObjectStore>, text: &str) -> Vec<String> {
        let (mode, text) = (Mode::Text, text.into());
        let request = SearchRequest { mode, text, vector: None, k: 1, filter: None, probes: None, fresh: false };
        engine(store).search(&ns(), request).await.unwrap().hits.into_iter().map(|h| h.id).collect()
    }

    #[tokio::test]
    async fn the_copy_answers_like_the_original_and_accepts_writes() {
        let (from, to) = (source().await, Arc::new(InMemory::new()) as Arc<dyn ObjectStore>);
        copy(from, to.clone(), &ns()).await.unwrap();
        assert_eq!(found(&to, "paper 123").await, ["123"]);
        engine(&to).upsert(&ns(), vec![document(999)]).await.unwrap();
        assert_eq!(found(&to, "paper 999").await, ["999"]);
    }

    #[tokio::test]
    async fn an_interrupted_copy_continues_and_replaces_a_damaged_file() {
        let (from, to) = (source().await, Arc::new(InMemory::new()) as Arc<dyn ObjectStore>);
        let (manifest, _) = ManifestStore::new(from.clone(), ns()).load().await.unwrap().unwrap();
        let segment = &manifest.segments[0];
        // One file has arrived, and of another only a part.
        let (whole, part) = (Path::from(segment.filters.key.as_str()), Path::from(segment.text.key.as_str()));
        to.put(&whole, from.get(&whole).await.unwrap().bytes().await.unwrap().into()).await.unwrap();
        to.put(&part, "half".into()).await.unwrap();
        let before = to.head(&whole).await.unwrap();

        copy(from, to.clone(), &ns()).await.unwrap();
        assert_eq!(to.head(&whole).await.unwrap().e_tag, before.e_tag, "a complete file was sent again");
        assert_eq!(found(&to, "paper 7").await, ["7"]);
    }

    #[tokio::test]
    async fn it_never_replaces_a_namespace_or_leaves_writes_behind() {
        let (from, to) = (source().await, source().await);
        assert!(copy(from.clone(), to, &ns()).await.unwrap_err().to_string().contains("already exists"));

        engine(&from).upsert(&ns(), vec![document(999)]).await.unwrap();
        let empty: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        assert!(copy(from, empty.clone(), &ns()).await.unwrap_err().to_string().contains("aren't indexed"));
        assert!(ManifestStore::new(empty, ns()).load().await.unwrap().is_none());
    }
}
