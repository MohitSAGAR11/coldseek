//! A store that writes down what is asked of it. Used by several test files.
#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

use async_trait::async_trait;
use coldseek_core::{Attrs, Document, keys::Namespace};
use futures::{TryStreamExt, stream::BoxStream};
use object_store::{
    CopyOptions, Error, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result, memory::InMemory, path::Path,
};

/// Each read takes a moment, so that concurrent callers overlap.
#[derive(Debug, Default)]
pub struct Recorder {
    pub inner: InMemory,
    reads: Mutex<Vec<String>>,
    /// On top of the usual moment.
    pub delay_ms: AtomicU64,
    /// Writes to keys that end like this fail.
    pub refuse: Mutex<Option<&'static str>>,
}

impl Recorder {
    /// The keys read since the last call.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.reads.lock().unwrap())
    }

    pub async fn keys(&self) -> BTreeMap<String, u64> {
        self.inner.list(None).map_ok(|o| (o.location.to_string(), o.size)).try_collect().await.unwrap()
    }

    pub async fn remove(&self, key: &str) {
        self.inner.delete(&Path::from(key)).await.unwrap();
    }
}

impl fmt::Display for Recorder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Recorder")
    }
}

#[async_trait]
impl ObjectStore for Recorder {
    async fn put_opts(&self, at: &Path, payload: PutPayload, opts: PutOptions) -> Result<PutResult> {
        let refused = self.refuse.lock().unwrap().is_some_and(|end| at.as_ref().ends_with(end));
        if refused {
            return Err(Error::Generic { store: "Recorder", source: "refused".into() });
        }
        self.inner.put_opts(at, payload, opts).await
    }
    async fn put_multipart_opts(&self, at: &Path, opts: PutMultipartOptions) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(at, opts).await
    }
    async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
        self.reads.lock().unwrap().push(at.to_string());
        tokio::time::sleep(Duration::from_millis(2 + self.delay_ms.load(SeqCst))).await;
        self.inner.get_opts(at, options).await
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
    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

pub fn ns() -> Namespace {
    Namespace::new("test").unwrap()
}

pub fn docs(range: std::ops::Range<u32>) -> Vec<Document> {
    let doc = |i: u32| Document {
        id: format!("doc-{i}"),
        vector: vec![(i as f32).cos(), (i as f32).sin()],
        title: format!("word{i}"),
        text: "shared".into(),
        attrs: Attrs::new(),
    };
    range.map(doc).collect()
}
