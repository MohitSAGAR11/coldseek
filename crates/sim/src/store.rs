//! The one store all servers share. It records every change, and checks on each
//! that the protocol in docs/CONTRACTS.md is being followed.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use coldseek_core::{Manifest, SegmentMeta, WalOp, keys::Namespace, wal::WalEntry};
use futures::{StreamExt, stream::BoxStream};
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result, memory::InMemory, path::Path,
};
use tokio::time::Instant;

use crate::{documents::version_of, history::History};

/// Everything that happened, and everything wrong with it.
#[derive(Default)]
pub struct Log {
    pub history: History,
    /// Broken promises between servers. Clients may not have noticed yet.
    pub protocol: Vec<String>,
    /// Replies no correct server gives, whatever else happened.
    pub replies: Vec<String>,
    manifest: Option<Manifest>,
    /// Every log position ever written.
    stored: BTreeSet<u64>,
}

pub struct World {
    pub ns: Namespace,
    objects: InMemory,
    log: Mutex<Log>,
    started: Instant,
}

impl World {
    pub fn new() -> Arc<Self> {
        let ns = Namespace::new("sim").expect("a valid name");
        Arc::new(Self { ns, objects: InMemory::new(), log: Mutex::default(), started: Instant::now() })
    }
    pub fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
    pub fn note(&self, text: String) {
        let ms = self.now_ms();
        self.log().history.note(ms, text);
    }
    /// The store as one server sees it. `who` appears in the trace.
    pub fn store(self: &Arc<Self>, who: String) -> Arc<dyn ObjectStore> {
        Arc::new(Recorder { world: self.clone(), who })
    }
    pub fn acknowledged(&self, seq: u64) {
        let mut log = self.log();
        if !log.stored.contains(&seq) {
            log.protocol.push(format!("acknowledged position {seq}, where nothing is stored"));
        }
    }

    /// Every object, with its size.
    pub async fn listing(&self) -> Vec<(String, u64)> {
        let all: Vec<_> = self.objects.list(None).collect().await;
        all.into_iter().flatten().map(|o| (o.location.to_string(), o.size)).collect()
    }
    pub fn manifest(&self) -> Option<Manifest> {
        self.log().manifest.clone()
    }

    async fn on_put(&self, who: &str, key: &str, bytes: &[u8]) {
        if key == self.ns.manifest() {
            let missing = self.missing_files(bytes).await;
            self.on_manifest(who, bytes, missing);
        } else if let Some(seq) = self.position(key) {
            self.on_entry(who, seq, bytes);
        }
    }

    async fn missing_files(&self, manifest: &[u8]) -> Vec<String> {
        let Ok(next) = serde_json::from_slice::<Manifest>(manifest) else { return vec![] };
        let mut missing = vec![];
        for (key, _) in next.segments.iter().flat_map(files) {
            if self.objects.head(&Path::from(key.as_str())).await.is_err() {
                missing.push(key);
            }
        }
        missing
    }

    fn on_manifest(&self, who: &str, bytes: &[u8], missing: Vec<String>) {
        let ms = self.now_ms();
        let mut log = self.log();
        let next: Manifest = match serde_json::from_slice(bytes) {
            Ok(m) => m,
            Err(e) => return log.protocol.push(format!("{who} stored an unreadable manifest: {e}")),
        };
        let segments: Vec<_> = next.segments.iter().map(|s| format!("{}({} rows)", &s.id[..6], s.rows)).collect();
        let text = format!(
            "{who} published epoch {}: indexed {}, floor {}, segments [{}]",
            next.epoch,
            next.wal_indexed,
            next.wal_floor,
            segments.join(" ")
        );
        log.history.note(ms, text);
        let problems = manifest_problems(log.manifest.as_ref(), &next, log.stored.last().copied().unwrap_or(0));
        log.protocol.extend(problems.into_iter().map(|p| format!("{who}: epoch {}: {p}", next.epoch)));
        log.protocol
            .extend(missing.into_iter().map(|key| format!("{who}: epoch {} names a missing {key}", next.epoch)));
        log.manifest = Some(next);
    }

    fn on_entry(&self, who: &str, seq: u64, bytes: &[u8]) {
        let ms = self.now_ms();
        let mut log = self.log();
        let what = match WalEntry::decode(bytes) {
            Ok(e) => {
                let ops: Vec<_> = e.ops.iter().map(describe).collect();
                format!("batch {:06x}/{} [{}]", e.id.writer >> 104, e.id.batch, ops.join(" "))
            }
            Err(e) => format!("unreadable entry: {e}"),
        };
        log.history.note(ms, format!("{who} stored log entry {seq}: {what}"));
        if seq > 1 && !log.stored.contains(&(seq - 1)) {
            log.protocol.push(format!("{who} stored log entry {seq} and left a gap before it"));
        }
        log.stored.insert(seq);
    }

    fn on_delete(&self, who: &str, key: &str) {
        let ms = self.now_ms();
        let mut log = self.log();
        log.history.note(ms, format!("{who} deleted {}", key.trim_start_matches("ns/sim/")));
        let Some(current) = &log.manifest else { return };
        let problem = match self.position(key) {
            Some(seq) if seq >= current.wal_floor => {
                Some(format!("{who} deleted log entry {seq}, but the floor is {}", current.wal_floor))
            }
            None if current.segments.iter().flat_map(files).any(|(k, _)| k == key) => {
                Some(format!("{who} deleted {key}, which epoch {} still uses", current.epoch))
            }
            _ => None,
        };
        log.protocol.extend(problem);
    }

    pub fn position(&self, key: &str) -> Option<u64> {
        key.strip_prefix(&format!("ns/{}/wal/", self.ns.as_str()))?.parse().ok()
    }
}

fn describe(op: &WalOp) -> String {
    match op {
        WalOp::Upsert(d) => format!("{}={}", d.id, version_of(d)),
        WalOp::Delete(id) => format!("{id}=gone"),
    }
}

fn manifest_problems(old: Option<&Manifest>, next: &Manifest, last: u64) -> Vec<String> {
    let mut wrong = vec![];
    if let Some(old) = old {
        if next.epoch != old.epoch + 1 {
            wrong.push(format!("follows epoch {}", old.epoch));
        }
        if next.wal_floor < old.wal_floor {
            wrong.push(format!("the floor went back from {}", old.wal_floor));
        }
        if next.wal_indexed < old.wal_indexed {
            wrong.push(format!("the indexed position went back from {}", old.wal_indexed));
        }
    }
    if next.wal_floor > next.wal_indexed + 1 {
        wrong.push(format!("floor {} is above what is indexed, {}", next.wal_floor, next.wal_indexed));
    }
    if next.wal_indexed > last {
        wrong.push(format!("indexed {}, but the log ends at {last}", next.wal_indexed));
    }
    wrong
}

/// Every object a segment needs, with its size.
pub fn files(s: &SegmentMeta) -> Vec<(String, u64)> {
    let always = [&s.vectors, &s.text, &s.filters, &s.docs];
    let all = always.into_iter().chain(&s.raw).chain(&s.tombstones);
    all.map(|f| (f.key.clone(), f.len)).collect()
}

struct Recorder {
    world: Arc<World>,
    who: String,
}

impl fmt::Debug for Recorder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Recorder({})", self.who)
    }
}
impl fmt::Display for Recorder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

#[async_trait]
impl ObjectStore for Recorder {
    async fn put_opts(&self, at: &Path, payload: PutPayload, opts: PutOptions) -> Result<PutResult> {
        let done = self.world.objects.put_opts(at, payload.clone(), opts).await?;
        self.world.on_put(&self.who, at.as_ref(), &bytes_of(&payload)).await;
        Ok(done)
    }
    async fn put_multipart_opts(&self, at: &Path, opts: PutMultipartOptions) -> Result<Box<dyn MultipartUpload>> {
        self.world.objects.put_multipart_opts(at, opts).await
    }
    async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
        self.world.objects.get_opts(at, options).await
    }
    fn delete_stream(&self, keys: BoxStream<'static, Result<Path>>) -> BoxStream<'static, Result<Path>> {
        let (world, who) = (self.world.clone(), self.who.clone());
        keys.then(move |key| {
            let (world, who) = (world.clone(), who.clone());
            async move {
                let key = key?;
                // Deleting what is already gone happens on every sweep.
                if world.objects.head(&key).await.is_ok() {
                    world.objects.delete(&key).await?;
                    world.on_delete(&who, key.as_ref());
                }
                Ok(key)
            }
        })
        .boxed()
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.world.objects.list(prefix)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.world.objects.list_with_delimiter(prefix).await
    }
    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.world.objects.copy_opts(from, to, options).await
    }
}

fn bytes_of(payload: &PutPayload) -> Vec<u8> {
    payload.iter().flat_map(|part| part.iter().copied()).collect()
}
