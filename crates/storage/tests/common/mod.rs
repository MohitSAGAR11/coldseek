//! Test support: a store whose every call can be scripted, so that one exact
//! interleaving can be forced instead of hoped for.
#![allow(dead_code)]

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use coldseek_core::{Attrs, Document, Manifest, WalOp, keys::Namespace, wal::WalEntry};
use coldseek_storage::{ManifestStore, WalConfig, WalReader, WalWriter};
use futures::{FutureExt, StreamExt, stream::BoxStream};
use object_store::{
    CopyOptions, Error, GetOptions, GetRange, GetResult, GetResultPayload, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result, memory::InMemory,
    path::Path,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Put,
    Get,
    Head,
}

pub enum Act {
    Pass,
    /// Fails without any effect.
    FailBefore,
    /// Takes effect, then the reply is lost.
    FailAfter,
    /// `AlreadyExists` although nothing was written, which is what the S3 client
    /// returns when it runs out of retries on a 409.
    FalseExists,
    /// Takes effect this much later, whether or not the caller is still waiting.
    Late(Duration),
}

type Script = Box<dyn FnMut(Op, &str, &InMemory) -> Act + Send>;

/// Bytes of GET responses in memory, each counted from the start of its request, as
/// a body takes up room while it arrives.
#[derive(Default)]
pub struct Held {
    now: AtomicUsize,
    most: AtomicUsize,
}

impl Held {
    pub fn now(&self) -> usize {
        self.now.load(SeqCst)
    }
    pub fn most(&self) -> usize {
        self.most.load(SeqCst)
    }
}

/// A response that knows when it is dropped.
struct Response {
    data: Bytes,
    size: usize,
    held: Arc<Held>,
}

impl Response {
    fn expected(size: usize, held: &Arc<Held>) -> Self {
        let now = held.now.fetch_add(size, SeqCst) + size;
        held.most.fetch_max(now, SeqCst);
        Self { data: Bytes::new(), size, held: held.clone() }
    }
}

impl AsRef<[u8]> for Response {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for Response {
    fn drop(&mut self) {
        self.held.now.fetch_sub(self.size, SeqCst);
    }
}

/// The script sees each call before it runs and may change the store itself.
pub struct ScriptStore {
    pub inner: Arc<InMemory>,
    pub held: Arc<Held>,
    script: Mutex<Script>,
    log: Mutex<Vec<(Op, String)>>,
}

impl ScriptStore {
    pub fn new(script: impl FnMut(Op, &str, &InMemory) -> Act + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemory::new()),
            held: Arc::default(),
            script: Mutex::new(Box::new(script)),
            log: Mutex::new(vec![]),
        })
    }
    pub fn passing() -> Arc<Self> {
        Self::new(|_, _, _| Act::Pass)
    }
    pub fn set(&self, script: impl FnMut(Op, &str, &InMemory) -> Act + Send + 'static) {
        *self.script.lock().unwrap() = Box::new(script);
    }
    pub fn count(&self, op: Op, part: &str) -> usize {
        self.log.lock().unwrap().iter().filter(|(o, k)| *o == op && k.contains(part)).count()
    }
    pub fn clear_log(&self) {
        self.log.lock().unwrap().clear();
    }
    fn act(&self, op: Op, key: &Path) -> Act {
        self.log.lock().unwrap().push((op, key.to_string()));
        (self.script.lock().unwrap())(op, key.as_ref(), &self.inner)
    }
}

impl fmt::Debug for ScriptStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ScriptStore")
    }
}
impl fmt::Display for ScriptStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ScriptStore")
    }
}

fn lost() -> Error {
    Error::Generic { store: "script", source: "connection reset".into() }
}

#[async_trait]
impl ObjectStore for ScriptStore {
    async fn put_opts(&self, at: &Path, payload: PutPayload, opts: PutOptions) -> Result<PutResult> {
        match self.act(Op::Put, at) {
            Act::Pass => self.inner.put_opts(at, payload, opts).await,
            Act::FailBefore => Err(lost()),
            Act::FailAfter => {
                self.inner.put_opts(at, payload, opts).await?;
                Err(lost())
            }
            Act::FalseExists => Err(Error::AlreadyExists { path: at.to_string(), source: "409 Conflict".into() }),
            Act::Late(delay) => {
                let (inner, at) = (self.inner.clone(), at.clone());
                let write = tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    inner.put_opts(&at, payload, opts).await
                });
                write.await.unwrap()
            }
        }
    }
    async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
        let (head, range) = (options.head, options.range.clone());
        let act = self.act(if head { Op::Head } else { Op::Get }, at);
        let size = if let Some(GetRange::Bounded(r)) = range { (r.end - r.start) as usize } else { 0 };
        let mut response = Response::expected(size, &self.held);
        match act {
            Act::Pass => {}
            Act::Late(delay) => tokio::time::sleep(delay).await,
            _ => return Err(lost()),
        }
        let result = self.inner.get_opts(at, options).await?;
        if head {
            return Ok(result);
        }
        let (meta, range, attributes) = (result.meta.clone(), result.range.clone(), result.attributes.clone());
        response.data = result.bytes().await?;
        let body = futures::stream::iter([Ok(Bytes::from_owner(response))]).boxed();
        Ok(GetResult {
            payload: GetResultPayload::Stream(body),
            meta,
            range,
            attributes,
            extensions: Default::default(),
        })
    }
    async fn put_multipart_opts(&self, at: &Path, o: PutMultipartOptions) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(at, o).await
    }
    fn delete_stream(&self, keys: BoxStream<'static, Result<Path>>) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(keys)
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(&self, from: &Path, to: &Path, o: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, o).await
    }
}

pub fn ns() -> Namespace {
    Namespace::new("t").unwrap()
}
pub fn op(id: impl fmt::Display) -> WalOp {
    WalOp::Delete(id.to_string())
}
pub fn upsert(id: &str, title: &str) -> WalOp {
    WalOp::Upsert(Document {
        id: id.into(),
        vector: vec![1.0],
        title: title.into(),
        text: String::new(),
        attrs: Attrs::new(),
    })
}
pub fn id_of(op: &WalOp) -> String {
    match op {
        WalOp::Delete(id) => id.clone(),
        WalOp::Upsert(doc) => doc.id.clone(),
    }
}
pub fn ids(entries: &[WalEntry]) -> Vec<String> {
    entries.iter().flat_map(|e| e.ops.iter().map(id_of)).collect()
}
pub fn cfg() -> WalConfig {
    WalConfig { linger: Duration::from_millis(5), put_timeout: Duration::from_secs(2), ..WalConfig::default() }
}

/// Creates the namespace directly in the backing store, past any script.
pub async fn create_ns(store: &Arc<ScriptStore>) {
    ManifestStore::new(store.inner.clone(), ns()).create(&Manifest::empty(1)).await.unwrap();
}
pub async fn writer(store: &Arc<ScriptStore>) -> WalWriter {
    WalWriter::open(store.clone(), ns(), cfg()).await.unwrap()
}
/// Reads the log from the backing store, past any script.
pub async fn tail(store: &Arc<ScriptStore>, after: u64) -> coldseek_core::Result<Vec<WalEntry>> {
    WalReader::new(store.inner.clone(), ns()).tail(after).await
}

/// `InMemory` never waits, so its futures finish on the first poll. That lets a
/// script call it from a synchronous closure.
fn now<T>(f: impl Future<Output = T>) -> T {
    f.now_or_never().expect("InMemory futures are always ready")
}

/// What the engine does after indexing: publish the new floor FIRST, then delete.
pub fn index_and_delete(store: &InMemory, upto: u64) {
    raise_floor(store, upto);
    for seq in 1..=upto {
        now(store.delete(&Path::from(ns().wal(seq)))).unwrap();
    }
}
pub fn raise_floor(store: &InMemory, upto: u64) {
    let manifests = ManifestStore::new(Arc::new(store.clone()), ns());
    let (m, version) = now(manifests.load()).unwrap().unwrap();
    let next = Manifest { epoch: m.epoch + 1, wal_indexed: upto, wal_floor: upto + 1, ..m };
    now(manifests.swap(&next, &version)).unwrap();
}
