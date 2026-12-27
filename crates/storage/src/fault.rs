//! Wraps a store and injects the failures real object storage produces.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::{FutureExt, StreamExt, TryStreamExt, stream::BoxStream};
use object_store::{
    CopyOptions, Error, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result, UploadPart, path::Path,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use tokio::time::sleep;

/// Probabilities in 0.0..=1.0, all driven by `seed`, so any failure replays.
#[derive(Debug, Clone, Default)]
pub struct FaultPlan {
    pub seed: u64,
    /// The request fails and had no effect.
    pub fail_before: f64,
    /// The write succeeded but the reply was lost. The dangerous one.
    pub fail_after: f64,
    /// 429 Too Many Requests.
    pub throttle: f64,
    pub max_latency_ms: u64,
    /// The call takes up to `stall_ms` instead. A write may then land long after
    /// its caller gave up on it.
    pub stall: f64,
    pub stall_ms: u64,
}

/// Every call draws its fate when it is made, so runs that make the same calls in
/// the same order see the same faults. Clones share the draws and the kill switch.
#[derive(Clone)]
pub struct FaultStore {
    inner: Arc<dyn ObjectStore>,
    plan: Arc<FaultPlan>,
    rng: Arc<Mutex<StdRng>>,
    killed: Arc<AtomicBool>,
    healed: Arc<AtomicBool>,
}

/// What will happen to one call.
#[derive(Default)]
struct Fate {
    before: Duration,
    after: Duration,
    throttled: bool,
    fail_before: bool,
    fail_after: bool,
}

impl FaultStore {
    pub fn new(inner: Arc<dyn ObjectStore>, plan: FaultPlan) -> Self {
        let rng = Arc::new(Mutex::new(StdRng::seed_from_u64(plan.seed)));
        Self { inner, plan: Arc::new(plan), rng, killed: Arc::default(), healed: Arc::default() }
    }

    /// After this, every call fails, as if the process lost its network. A write
    /// already on its way may still take effect, but its caller sees an error.
    pub fn kill(&self) {
        self.killed.store(true, SeqCst);
    }

    /// From now on every call succeeds at once.
    pub fn heal(&self) {
        self.healed.store(true, SeqCst);
    }

    /// Always draws the same number of values, whatever the plan says.
    fn fate(&self) -> Fate {
        if self.healed.load(SeqCst) {
            return Fate::default();
        }
        let mut rng = self.rng.lock().unwrap_or_else(PoisonError::into_inner);
        let mut hit = |p: f64| rng.random::<f64>() < p;
        let (throttled, fail_before, fail_after) =
            (hit(self.plan.throttle), hit(self.plan.fail_before), hit(self.plan.fail_after));
        let most_ms = if hit(self.plan.stall) { self.plan.stall_ms } else { self.plan.max_latency_ms };
        let latency = rng.random_range(0..=most_ms.saturating_mul(1_000));
        let before = rng.random_range(0..=latency);
        Fate {
            before: Duration::from_micros(before),
            after: Duration::from_micros(latency - before),
            throttled,
            fail_before,
            fail_after,
        }
    }

    fn alive(&self) -> Result<()> {
        if self.killed.load(SeqCst) { Err(fault("the network is gone")) } else { Ok(()) }
    }

    async fn read<T>(&self, call: impl Future<Output = Result<T>>) -> Result<T> {
        self.alive()?;
        let fate = self.fate();
        sleep(fate.before).await;
        fate.check_request()?;
        let reply = call.await;
        sleep(fate.after).await;
        self.alive()?;
        reply
    }

    /// Runs in a task of its own. A caller that times out stops waiting, but that
    /// doesn't recall a request that has already been sent.
    async fn write<T: Send + 'static>(&self, call: impl Future<Output = Result<T>> + Send + 'static) -> Result<T> {
        self.alive()?;
        let (fate, store) = (self.fate(), self.clone());
        let request = tokio::spawn(async move {
            sleep(fate.before).await;
            fate.check_request()?;
            let reply = call.await?;
            sleep(fate.after).await;
            store.alive()?;
            if fate.fail_after { Err(fault("connection reset before the reply")) } else { Ok(reply) }
        });
        request.await?
    }
}

impl Fate {
    fn check_request(&self) -> Result<()> {
        if self.throttled {
            return Err(fault("429 Too Many Requests"));
        }
        if self.fail_before {
            return Err(fault("connection refused"));
        }
        Ok(())
    }
}

fn fault(message: &'static str) -> Error {
    Error::Generic { store: "FaultStore", source: message.into() }
}

impl fmt::Debug for FaultStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl fmt::Display for FaultStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FaultStore({}, {:?})", self.inner, self.plan)
    }
}

#[async_trait]
impl ObjectStore for FaultStore {
    async fn put_opts(&self, at: &Path, payload: PutPayload, opts: PutOptions) -> Result<PutResult> {
        let (inner, at) = (self.inner.clone(), at.clone());
        self.write(async move { inner.put_opts(&at, payload, opts).await }).await
    }
    async fn put_multipart_opts(&self, at: &Path, opts: PutMultipartOptions) -> Result<Box<dyn MultipartUpload>> {
        let upload = self.read(self.inner.put_multipart_opts(at, opts)).await?;
        Ok(Box::new(FaultUpload { upload, store: self.clone() }))
    }
    async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
        self.read(self.inner.get_opts(at, options)).await
    }
    fn delete_stream(&self, keys: BoxStream<'static, Result<Path>>) -> BoxStream<'static, Result<Path>> {
        let store = self.clone();
        keys.then(move |key| {
            let store = store.clone();
            async move {
                let (key, inner) = (key?, store.inner.clone());
                let target = key.clone();
                store.write(async move { inner.delete(&target).await }).await?;
                Ok(key)
            }
        })
        .boxed()
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        let (store, prefix) = (self.clone(), prefix.cloned());
        async move {
            let inner = store.inner.clone();
            store.read(async move { Ok(inner.list(prefix.as_ref())) }).await
        }
        .into_stream()
        .try_flatten()
        .boxed()
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.read(self.inner.list_with_delimiter(prefix)).await
    }
    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        let (inner, from, to) = (self.inner.clone(), from.clone(), to.clone());
        self.write(async move { inner.copy_opts(&from, &to, options).await }).await
    }
}

/// The parts and the completion of a multipart upload can fail as well.
#[derive(Debug)]
struct FaultUpload {
    upload: Box<dyn MultipartUpload>,
    store: FaultStore,
}

#[async_trait]
impl MultipartUpload for FaultUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        let (part, store) = (self.upload.put_part(data), self.store.clone());
        async move { store.write(part).await }.boxed()
    }
    async fn complete(&mut self) -> Result<PutResult> {
        self.store.alive()?;
        let fate = self.store.fate();
        sleep(fate.before).await;
        fate.check_request()?;
        let done = self.upload.complete().await?;
        sleep(fate.after).await;
        self.store.alive()?;
        if fate.fail_after { Err(fault("connection reset before the reply")) } else { Ok(done) }
    }
    async fn abort(&mut self) -> Result<()> {
        self.store.read(self.upload.abort()).await
    }
}
