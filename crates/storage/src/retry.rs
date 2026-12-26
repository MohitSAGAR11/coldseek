//! Backoff, timeouts and single-object reads shared by the log and the manifest.

use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicU64, Ordering::Relaxed},
};
use std::time::Duration;

use bytes::Bytes;
use coldseek_core::{Error, Result};
use object_store::{GetOptions, ObjectStore, PutOptions, PutPayload, PutResult, UpdateVersion, path::Path};
use rand::{Rng, SeedableRng, rngs::StdRng};
use tokio::time::{sleep, timeout};

/// Clones share one jitter source, so a seeded run draws the same delays again.
/// They also share the request count.
#[derive(Clone)]
pub(crate) struct Retry {
    pub max_attempts: u32,
    pub timeout: Duration,
    pub base: Duration,
    pub cap: Duration,
    jitter: Arc<Mutex<StdRng>>,
    requests: Arc<AtomicU64>,
}

pub(crate) struct Object {
    pub bytes: Bytes,
    pub version: UpdateVersion,
}

/// Why one request failed, reduced to what decides the next step.
#[derive(Debug)]
pub(crate) struct Failure {
    pub error: object_store::Error,
    /// Trying again can't help, for example because access was denied.
    pub permanent: bool,
}

impl Retry {
    pub fn new(max_attempts: u32, timeout: Duration, base: Duration, seed: u64) -> Self {
        let jitter = Arc::new(Mutex::new(StdRng::seed_from_u64(seed)));
        Self {
            max_attempts: max_attempts.max(1),
            timeout,
            base,
            cap: Duration::from_secs(5),
            jitter,
            requests: Arc::default(),
        }
    }

    /// Requests sent so far, repeats included.
    pub fn requests(&self) -> u64 {
        self.requests.load(Relaxed)
    }

    /// Exponential backoff. The jitter keeps writers that failed together from
    /// colliding again in step.
    pub async fn pause(&self, failures: u32) {
        let ceiling = self.base.saturating_mul(1 << failures.min(10)).min(self.cap);
        let factor = self.jitter.lock().unwrap_or_else(PoisonError::into_inner).random_range(0.5..=1.0);
        sleep(ceiling.mul_f64(factor)).await;
    }

    pub async fn put(
        &self,
        store: &dyn ObjectStore,
        key: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult, Failure> {
        self.limit(store.put_opts(key, payload, opts)).await
    }

    /// One attempt. `None` means the key does not exist.
    pub async fn try_read(&self, store: &dyn ObjectStore, key: &Path) -> Result<Option<Object>, Failure> {
        let read = async {
            let found = store.get_opts(key, GetOptions::default()).await?;
            let version = UpdateVersion { e_tag: found.meta.e_tag.clone(), version: found.meta.version.clone() };
            Ok(Object { bytes: found.bytes().await?, version })
        };
        none_if_missing(self.limit(read).await)
    }

    pub async fn read(&self, store: &dyn ObjectStore, key: &Path) -> Result<Option<Object>> {
        self.persist(|| self.try_read(store, key)).await
    }

    pub async fn exists(&self, store: &dyn ObjectStore, key: &Path) -> Result<bool> {
        let head = || async {
            let options = GetOptions { head: true, ..GetOptions::default() };
            none_if_missing(self.limit(store.get_opts(key, options)).await)
        };
        Ok(self.persist(head).await?.is_some())
    }

    /// Repeats a read, which unlike a write is always safe to repeat.
    async fn persist<T, F: Future<Output = Result<T, Failure>>>(&self, attempt: impl Fn() -> F) -> Result<T> {
        let mut failures = 0;
        loop {
            match attempt().await {
                Ok(value) => return Ok(value),
                Err(f) if f.permanent || failures + 1 >= self.max_attempts => return Err(storage_error(f.error)),
                Err(_) => self.pause(failures).await,
            }
            failures += 1;
        }
    }

    async fn limit<T>(&self, request: impl Future<Output = object_store::Result<T>>) -> Result<T, Failure> {
        self.requests.fetch_add(1, Relaxed);
        let error = match timeout(self.timeout, request).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => error,
            Err(elapsed) => object_store::Error::Generic { store: "coldseek", source: elapsed.into() },
        };
        Err(Failure { permanent: is_permanent(&error), error })
    }
}

fn none_if_missing<T>(result: Result<T, Failure>) -> Result<Option<T>, Failure> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Failure { error: object_store::Error::NotFound { .. }, .. }) => Ok(None),
        Err(failure) => Err(failure),
    }
}

fn is_permanent(error: &object_store::Error) -> bool {
    use object_store::Error::*;
    matches!(
        error,
        InvalidPath { .. }
            | NotSupported { .. }
            | NotImplemented { .. }
            | PermissionDenied { .. }
            | Unauthenticated { .. }
            | UnknownConfigurationKey { .. }
    )
}

/// Converts a store error without its credentials. S3 answers a bad signature
/// with a body that repeats the access key and the string that was signed.
pub(crate) fn storage_error(error: object_store::Error) -> Error {
    use object_store::Error::*;
    match error {
        NotFound { path, .. } => Error::NotFound(path),
        PermissionDenied { path, .. } | Unauthenticated { path, .. } => {
            Error::storage(std::io::Error::other(format!("access to {path} was denied, check the S3 credentials")))
        }
        other => Error::storage(other),
    }
}

/// `Error` can't be cloned, but one failure may have several waiters.
pub(crate) fn share(error: &Arc<Error>) -> Error {
    match error.as_ref() {
        Error::InvalidInput(m) => Error::InvalidInput(m.clone()),
        Error::NotFound(m) => Error::NotFound(m.clone()),
        Error::Conflict(m) => Error::Conflict(m.clone()),
        Error::Corrupt(m) => Error::Corrupt(m.clone()),
        Error::Uncertain(m) => Error::Uncertain(m.clone()),
        Error::Storage(_) => Error::Storage(Box::new(error.clone())),
    }
}
