//! Counts what the process reads from object storage, for whatever reason, and
//! leaves storage alone when it asks for that.

use std::{
    error::Error,
    fmt,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use futures::stream::BoxStream;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMultipartOptions,
    PutOptions, PutPayload, PutResult, RenameOptions, Result, RetryError, path::Path,
};
use prometheus_client::metrics::counter::Counter;

use crate::budget::Clock;

/// After 429. The S3 client drops the `Retry-After` header, and providers count
/// over minutes, so anything short would only be refused again.
const AFTER_TOO_MANY: Duration = Duration::from_secs(60);
/// After 503, which is more often over soon.
const AFTER_UNAVAILABLE: Duration = Duration::from_secs(10);

/// Shared by the store that counts and everyone who wants to know.
#[derive(Clone)]
pub struct Meter {
    pub reads: Counter,
    /// Bytes downloaded.
    pub fetched: Counter,
    paused_until: Arc<Mutex<Option<SystemTime>>>,
    clock: Clock,
}

impl Meter {
    pub fn new(reads: Counter, fetched: Counter, clock: Clock) -> Self {
        Self { reads, fetched, paused_until: Arc::default(), clock }
    }

    /// How much longer storage wants to be left alone.
    pub fn pause(&self) -> Option<Duration> {
        let until = (*self.paused_until.lock().unwrap_or_else(PoisonError::into_inner))?;
        until.duration_since((self.clock)()).ok().filter(|left| !left.is_zero())
    }

    pub fn pause_for(&self, time: Duration) {
        let until = (self.clock)() + time;
        *self.paused_until.lock().unwrap_or_else(PoisonError::into_inner) = Some(until);
    }

    fn watch<T>(&self, result: Result<T>) -> Result<T> {
        if let Some(time) = result.as_ref().err().and_then(pause_after) {
            tracing::warn!(seconds = time.as_secs(), "storage refused a request, so it gets a pause");
            self.pause_for(time);
        }
        result
    }
}

fn pause_after(error: &object_store::Error) -> Option<Duration> {
    let mut next: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(error) = next {
        if let Some(failed) = error.downcast_ref::<RetryError>() {
            return match failed.status()?.as_u16() {
                429 => Some(AFTER_TOO_MANY),
                503 => Some(AFTER_UNAVAILABLE),
                _ => None,
            };
        }
        next = error.source();
    }
    None
}

#[derive(Debug, thiserror::Error)]
#[error("storage asked for a pause, which lasts another {0:?}")]
struct Paused(Duration);

/// Every read ends up in `get_opts`: `get_ranges` and `head` are built on it.
/// Lists aren't counted, because nothing on the way of a request makes one, and
/// neither are retries inside the S3 client, which no wrapper can see.
pub struct MeteredStore {
    inner: Arc<dyn ObjectStore>,
    meter: Meter,
}

impl MeteredStore {
    pub fn new(inner: Arc<dyn ObjectStore>, meter: Meter) -> Self {
        Self { inner, meter }
    }
}

impl fmt::Debug for MeteredStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl fmt::Display for MeteredStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Metered({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for MeteredStore {
    async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
        if let Some(left) = self.meter.pause() {
            return Err(object_store::Error::Generic { store: "coldseek", source: Paused(left).into() });
        }
        // Before the call, so that a cancelled one counts.
        self.meter.reads.inc();
        let found = self.meter.watch(self.inner.get_opts(at, options).await)?;
        self.meter.fetched.inc_by(found.range.end - found.range.start);
        Ok(found)
    }
    async fn put_opts(&self, at: &Path, payload: PutPayload, opts: PutOptions) -> Result<PutResult> {
        self.meter.watch(self.inner.put_opts(at, payload, opts).await)
    }
    async fn put_multipart_opts(&self, at: &Path, opts: PutMultipartOptions) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(at, opts).await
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
