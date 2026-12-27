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
    /// The same, but one after another, for a service that checks the condition
    /// first and writes later. Two writes at once can then both succeed there, and
    /// one of them is lost. Correct if a single process does all the writing.
    InTurn(Arc<dyn ObjectStore>, Arc<Mutex<()>>),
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
            (Conditional::InTurn(once, turn), _) => {
                let (once, turn, at) = (once.clone(), turn.clone(), at.clone());
                // In its own task, because the service may carry on with a write that
                // its caller gave up on. The next one has to wait for the end of it.
                let write = tokio::spawn(async move {
                    let _turn = turn.lock().await;
                    once.put_opts(&at, payload, opts).await
                });
                write.await.map_err(|e| Error::Generic { store: "S3", source: Box::new(e) })?
            }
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

#[cfg(test)]
mod tests {
    use futures::future::join_all;
    use object_store::memory::InMemory;

    use super::*;

    /// Checks the condition, and writes a little later whatever happened since.
    /// Hugging Face Storage Buckets behaved like this in December 2026.
    #[derive(Debug, Default)]
    struct ChecksThenWrites(InMemory);

    impl fmt::Display for ChecksThenWrites {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("ChecksThenWrites")
        }
    }

    impl ChecksThenWrites {
        async fn write(memory: InMemory, at: Path, payload: PutPayload, mode: PutMode) -> Result<PutResult> {
            let found = memory.head(&at).await.ok().and_then(|meta| meta.e_tag);
            let refused = match mode {
                PutMode::Create => found.is_some(),
                PutMode::Update(expected) => found != expected.e_tag,
                PutMode::Overwrite => false,
            };
            if refused {
                return Err(Error::Precondition { path: at.to_string(), source: "refused".into() });
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            memory.put_opts(&at, payload, PutMode::Overwrite.into()).await
        }
    }

    #[async_trait]
    impl ObjectStore for ChecksThenWrites {
        async fn put_opts(&self, at: &Path, payload: PutPayload, opts: PutOptions) -> Result<PutResult> {
            // Like a real service, it finishes even if nobody waits for the reply.
            let memory = self.0.clone();
            tokio::spawn(Self::write(memory, at.clone(), payload, opts.mode)).await.unwrap()
        }
        async fn put_multipart_opts(&self, at: &Path, opts: PutMultipartOptions) -> Result<Box<dyn MultipartUpload>> {
            self.0.put_multipart_opts(at, opts).await
        }
        async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
            self.0.get_opts(at, options).await
        }
        fn delete_stream(&self, keys: BoxStream<'static, Result<Path>>) -> BoxStream<'static, Result<Path>> {
            self.0.delete_stream(keys)
        }
        fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
            self.0.list(prefix)
        }
        async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
            self.0.list_with_delimiter(prefix).await
        }
        async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
            self.0.copy_opts(from, to, options).await
        }
    }

    async fn winners(store: &dyn ObjectStore, at: &Path, mode: PutMode) -> usize {
        let writes = (0..8).map(|i| store.put_opts(at, format!("{i}").into(), mode.clone().into()));
        join_all(writes).await.iter().filter(|r| r.is_ok()).count()
    }

    #[tokio::test]
    async fn taking_turns_leaves_one_winner_where_the_service_would_allow_many() {
        let racy = Arc::new(ChecksThenWrites::default());
        let in_turn = |inner: &Arc<ChecksThenWrites>| ConditionalStore {
            inner: inner.clone(),
            conditional: Conditional::InTurn(inner.clone(), Arc::default()),
        };
        assert!(winners(&*racy, &"direct".into(), PutMode::Create).await > 1, "the stand-in has to be racy");

        let (store, at) = (in_turn(&racy), Path::from("a"));
        assert_eq!(winners(&store, &at, PutMode::Create).await, 1);
        let e_tag = store.head(&at).await.unwrap().e_tag;
        let update = PutMode::Update(UpdateVersion { e_tag, version: None });
        assert_eq!(winners(&store, &at, update).await, 1);
    }

    #[tokio::test]
    async fn an_abandoned_write_is_over_before_the_next_begins() {
        let racy = Arc::new(ChecksThenWrites::default());
        let conditional = Conditional::InTurn(racy.clone(), Arc::default());
        let (store, at) = (ConditionalStore { inner: racy, conditional }, Path::from("a"));

        let first = store.put_opts(&at, "first".into(), PutMode::Create.into());
        assert!(tokio::time::timeout(Duration::from_millis(5), first).await.is_err());
        let second = store.put_opts(&at, "second".into(), PutMode::Create.into()).await;
        assert!(second.is_err(), "both writes succeeded");
        assert_eq!(store.get(&at).await.unwrap().bytes().await.unwrap(), "first");
    }
}
