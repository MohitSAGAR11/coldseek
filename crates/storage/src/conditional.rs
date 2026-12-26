//! Sends conditional writes down a different path from everything else.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use object_store::{
    CopyOptions, Error, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt,
    PutMode, PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions, Result, UpdateVersion, path::Path,
};
use tokio::sync::Mutex;

/// How `PutMode::Create` and `PutMode::Update` are carried out.
pub(crate) enum Conditional {
    /// By a client that never repeats a request on its own.
    ///
    /// A client that does can lose the reply to a write that took effect, send it
    /// again, and report only the second answer: "precondition failed". That is
    /// our own success disguised as somebody else's. Without hidden retries,
    /// "precondition failed" always means this request changed nothing, and an
    /// unknown outcome is visible as an error. The transport underneath resends
    /// only requests that the server never processed.
    Unrepeated(Arc<dyn ObjectStore>),
    /// By comparing and writing under a lock, for the local file system, which
    /// has no conditional replace. Correct within one process only.
    Locked(Mutex<()>),
}

pub(crate) struct ConditionalStore {
    pub inner: Arc<dyn ObjectStore>,
    pub conditional: Conditional,
}

impl ConditionalStore {
    async fn update_locked(&self, at: &Path, payload: PutPayload, expected: UpdateVersion) -> Result<PutResult> {
        let failed = |why: &str| Error::Precondition { path: at.to_string(), source: why.into() };
        let current = match self.inner.head(at).await {
            Err(Error::NotFound { .. }) => return Err(failed("the object does not exist")),
            other => other?.e_tag,
        };
        if current != expected.e_tag {
            return Err(failed("the object has changed"));
        }
        // A file's ETag is its size and modification time, and the clock may not
        // have moved since the last write. Repeat until the tag is a new one.
        loop {
            let put = self.inner.put_opts(at, payload.clone(), PutMode::Overwrite.into()).await?;
            if put.e_tag != current {
                return Ok(put);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

impl fmt::Debug for ConditionalStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl fmt::Display for ConditionalStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Conditional({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for ConditionalStore {
    async fn put_opts(&self, at: &Path, payload: PutPayload, opts: PutOptions) -> Result<PutResult> {
        match (&self.conditional, &opts.mode) {
            (_, PutMode::Overwrite) => self.inner.put_opts(at, payload, opts).await,
            (Conditional::Unrepeated(once), _) => once.put_opts(at, payload, opts).await,
            (Conditional::Locked(lock), PutMode::Update(expected)) => {
                let _writing = lock.lock().await;
                self.update_locked(at, payload, expected.clone()).await
            }
            (Conditional::Locked(_), PutMode::Create) => self.inner.put_opts(at, payload, opts).await,
        }
    }
    async fn put_multipart_opts(&self, at: &Path, opts: PutMultipartOptions) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(at, opts).await
    }
    async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
        self.inner.get_opts(at, options).await
    }
    fn delete_stream(&self, keys: BoxStream<'static, Result<Path>>) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(keys)
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }
    fn list_with_offset(&self, prefix: Option<&Path>, offset: &Path) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
    async fn rename_opts(&self, from: &Path, to: &Path, options: RenameOptions) -> Result<()> {
        self.inner.rename_opts(from, to, options).await
    }
}
