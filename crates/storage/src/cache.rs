//! Byte-bounded block cache, and a per-query reader that records a trace.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::{ops::Range, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use coldseek_core::{BlobReader, Error, Result, service::StorageRead};
use futures::future::{BoxFuture, FutureExt, Shared, join_all};
use moka::sync::Cache;
use object_store::{ObjectStore, ObjectStoreExt, path::Path};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::retry::{share, storage_error};

/// Ranges closer together than this are fetched as one, because the unwanted
/// bytes cost less than another request.
const MAX_GAP: u64 = 64 << 10;
/// Ranges are not joined into requests larger than this.
const MAX_JOINED: u64 = 8 << 20;
/// Requests in flight at once, over all queries.
const MAX_CONCURRENT: usize = 32;
/// On top of the retries inside the S3 client.
const ATTEMPTS: u32 = 3;
const RETRY_PAUSE: Duration = Duration::from_millis(50);
/// Rough size of a key and moka's bookkeeping, so that many tiny blocks can't
/// use far more memory than the limit says.
const ENTRY_OVERHEAD: usize = 128;

#[derive(Clone, PartialEq, Eq, Hash)]
struct BlockKey {
    object: Arc<str>,
    start: u64,
    end: u64,
}

impl BlockKey {
    fn new(object: &Arc<str>, r: &Range<u64>) -> Self {
        Self { object: object.clone(), start: r.start, end: r.end }
    }
}

/// One GET, covering one or more blocks. Every query that needs one of them waits
/// on the same `done`.
#[derive(Clone)]
struct Fetch {
    span: Range<u64>,
    done: Shared<BoxFuture<'static, Fetched>>,
}

#[derive(Clone)]
struct Fetched {
    requests: u32,
    data: Result<Bytes, Arc<Error>>,
}

type InFlight = Arc<Mutex<HashMap<BlockKey, Fetch>>>;

/// Shared by all queries. Segment files are immutable, so entries never go stale.
#[derive(Clone)]
pub struct BlockCache {
    store: Arc<dyn ObjectStore>,
    blocks: Cache<BlockKey, Bytes>,
    in_flight: InFlight,
    slots: Arc<Semaphore>,
}

/// Where the bytes for one requested range will come from.
enum Source {
    Ready(Bytes),
    Wait(Fetch),
}

struct Plan {
    sources: Vec<Source>,
    /// The fetches this call started. Others are charged to whoever did.
    started: Vec<Fetch>,
    cache_hits: u32,
}

impl BlockCache {
    pub fn new(store: Arc<dyn ObjectStore>, max_bytes: u64) -> Self {
        let blocks = Cache::builder()
            .max_capacity(max_bytes)
            .weigher(|_, block: &Bytes| u32::try_from(block.len() + ENTRY_OVERHEAD).unwrap_or(u32::MAX))
            .build();
        Self { store, blocks, in_flight: InFlight::default(), slots: Arc::new(Semaphore::new(MAX_CONCURRENT)) }
    }

    /// A reader for one query. With `fresh`, it neither reads nor fills the cache.
    pub fn reader(&self, fresh: bool) -> TracedReader {
        let query = Query { cache: self.clone(), started: Instant::now(), reads: Mutex::default() };
        TracedReader { query: Arc::new(query), fresh, trip: 0, label: "".into() }
    }

    pub fn clear(&self) {
        // Not `invalidate_all`, which only marks entries and frees them later.
        for (key, _) in &self.blocks {
            self.blocks.invalidate(key.as_ref());
        }
        self.blocks.run_pending_tasks();
    }

    /// Includes a fixed allowance per block for bookkeeping.
    pub fn bytes_used(&self) -> u64 {
        self.blocks.run_pending_tasks();
        self.blocks.weighted_size()
    }

    /// Decides under one lock where each range comes from. A block is in the
    /// cache before it leaves `in_flight`, so looking there second can't miss it.
    fn plan(&self, object: &Arc<str>, ranges: &[Range<u64>]) -> Plan {
        let mut in_flight = lock(&self.in_flight);
        let mut missing: Vec<Range<u64>> = vec![];
        let mut cache_hits = 0;
        let found: Vec<Option<Source>> = ranges
            .iter()
            .map(|r| {
                let key = BlockKey::new(object, r);
                let source = match in_flight.get(&key) {
                    Some(fetch) => Some(Source::Wait(fetch.clone())),
                    None => self.blocks.get(&key).map(Source::Ready),
                };
                match source {
                    Some(_) => cache_hits += 1,
                    None => missing.push(r.clone()),
                }
                source
            })
            .collect();
        let started: Vec<_> = coalesce(missing).into_iter().map(|g| self.start(object, g, &mut in_flight)).collect();
        drop(in_flight);
        Plan { sources: resolve(found, ranges, &started), started, cache_hits }
    }

    /// Runs the fetch in its own task, so it completes and fills the cache even if
    /// the query that wanted it first is cancelled.
    fn start(&self, object: &Arc<str>, group: Group, in_flight: &mut HashMap<BlockKey, Fetch>) -> Fetch {
        let keys: Vec<_> = group.blocks.iter().map(|r| BlockKey::new(object, r)).collect();
        let landing = Landing { keys: keys.clone(), in_flight: self.in_flight.clone() };
        let (cache, object, span) = (self.clone(), object.clone(), group.span.clone());
        let task = tokio::spawn(async move {
            let fetched = cache.fetch(&object, span.clone()).await;
            if let Ok(data) = &fetched.data {
                for key in &landing.keys {
                    // A copy, because a slice would keep the whole response alive.
                    let block = slice(data, &span, &(key.start..key.end)).map(|b| Bytes::copy_from_slice(&b));
                    if let Some(block) = block {
                        cache.blocks.insert(key.clone(), block);
                    }
                }
                cache.blocks.run_pending_tasks();
            }
            drop(landing);
            fetched
        });
        let done = task.map(|r| r.unwrap_or_else(|e| Fetched { requests: 1, data: Err(Arc::new(Error::storage(e))) }));
        let fetch = Fetch { span: group.span, done: done.boxed().shared() };
        in_flight.extend(keys.into_iter().map(|key| (key, fetch.clone())));
        fetch
    }

    async fn fetch(&self, object: &str, span: Range<u64>) -> Fetched {
        let mut requests = 0;
        loop {
            requests += 1;
            let result = {
                // The semaphore is never closed, so this always holds a slot.
                let _slot = self.slots.acquire().await;
                self.store.get_range(&Path::from(object), span.clone()).await
            };
            let error = match result {
                Ok(data) => return Fetched { requests, data: Ok(data) },
                Err(error) => error,
            };
            let hopeless = matches!(error, object_store::Error::NotFound { .. });
            if hopeless || requests >= ATTEMPTS {
                return Fetched { requests, data: Err(Arc::new(storage_error(error))) };
            }
            tokio::time::sleep(RETRY_PAUSE * requests).await;
        }
    }

    /// The same requests as a cold query would make, sharing nothing.
    fn plan_fresh(&self, object: &Arc<str>, ranges: &[Range<u64>]) -> Plan {
        let start = |group: Group| {
            let (cache, object, span) = (self.clone(), object.clone(), group.span.clone());
            let done = async move { cache.fetch(&object, span).await };
            Fetch { span: group.span, done: done.boxed().shared() }
        };
        let started: Vec<_> = coalesce(ranges.to_vec()).into_iter().map(start).collect();
        let sources = resolve(ranges.iter().map(|_| None).collect(), ranges, &started);
        Plan { sources, started, cache_hits: 0 }
    }
}

/// Removes its blocks from `in_flight` when dropped, so that not even a panic can
/// leave a block that every later query waits for in vain.
struct Landing {
    keys: Vec<BlockKey>,
    in_flight: InFlight,
}

impl Drop for Landing {
    fn drop(&mut self) {
        let mut in_flight = lock(&self.in_flight);
        for key in &self.keys {
            in_flight.remove(key);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Blocks that will be fetched with one request.
struct Group {
    span: Range<u64>,
    blocks: Vec<Range<u64>>,
}

fn coalesce(mut ranges: Vec<Range<u64>>) -> Vec<Group> {
    ranges.sort_unstable_by_key(|r| (r.start, r.end));
    ranges.dedup();
    let mut groups: Vec<Group> = vec![];
    for r in ranges {
        match groups.last_mut() {
            Some(g)
                if r.start <= g.span.end.saturating_add(MAX_GAP)
                    && r.end.max(g.span.end) - g.span.start <= MAX_JOINED =>
            {
                g.span.end = g.span.end.max(r.end);
                g.blocks.push(r);
            }
            _ => groups.push(Group { span: r.clone(), blocks: vec![r] }),
        }
    }
    groups
}

/// Points every range without a source at the fetch that covers it.
fn resolve(found: Vec<Option<Source>>, ranges: &[Range<u64>], started: &[Fetch]) -> Vec<Source> {
    let covering = |r: &Range<u64>| started.iter().find(|f| f.span.start <= r.start && r.end <= f.span.end);
    let empty = || Source::Ready(Bytes::new());
    found
        .into_iter()
        .zip(ranges)
        .map(|(source, r)| source.unwrap_or_else(|| covering(r).map_or_else(empty, |f| Source::Wait(f.clone()))))
        .collect()
}

/// `None` if the store returned fewer bytes than were asked for.
fn slice(data: &Bytes, span: &Range<u64>, block: &Range<u64>) -> Option<Bytes> {
    let start = usize::try_from(block.start - span.start).ok()?;
    let end = usize::try_from(block.end - span.start).ok()?;
    (end <= data.len()).then(|| data.slice(start..end))
}

struct Query {
    cache: BlockCache,
    started: Instant,
    reads: Mutex<Vec<StorageRead>>,
}

/// Clones share one trace. `stage` labels reads and groups them into trips.
#[derive(Clone)]
pub struct TracedReader {
    query: Arc<Query>,
    fresh: bool,
    trip: u32,
    label: Arc<str>,
}

impl TracedReader {
    /// Reads through the returned reader are recorded under this label and trip.
    #[must_use]
    pub fn stage(&self, trip: u32, label: &str) -> Self {
        Self { query: self.query.clone(), fresh: self.fresh, trip, label: label.into() }
    }

    /// Reads through the returned reader bypass the cache, in the same trace.
    #[must_use]
    pub fn uncached(&self) -> Self {
        Self { fresh: true, ..self.clone() }
    }

    /// Time since the query began. Pass it to `record`.
    pub fn elapsed(&self) -> Duration {
        self.query.started.elapsed()
    }

    /// Adds requests that were made without this reader. With none, someone
    /// else's were waited for, which counts as a cache hit.
    pub fn record(&self, key: &str, requests: u32, since: Duration) {
        self.push(key, requests, 0, u32::from(requests == 0), since);
    }

    fn push(&self, key: &str, requests: u32, bytes: u64, cache_hits: u32, since: Duration) {
        lock(&self.query.reads).push(StorageRead {
            trip: self.trip,
            stage: self.label.to_string(),
            key: key.into(),
            requests,
            bytes,
            cache_hits,
            start_us: micros(since),
            took_us: micros(self.elapsed().saturating_sub(since)),
        });
    }

    /// One entry per `read_ranges` call that has finished, in order of trip and
    /// start. `requests` and `bytes` are what the call itself caused, including
    /// retries and the gaps between joined ranges. A range that was in the cache,
    /// or that another query was already fetching, counts as a cache hit.
    pub fn reads(&self) -> Vec<StorageRead> {
        let mut reads = lock(&self.query.reads).clone();
        reads.sort_by_key(|r| (r.trip, r.start_us));
        reads
    }
}

#[async_trait]
impl BlobReader for TracedReader {
    async fn read_ranges(&self, key: &str, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        if let Some(r) = ranges.iter().find(|r| r.start > r.end) {
            return Err(Error::corrupt(format!("reversed range {r:?} of {key}")));
        }
        let since = self.elapsed();
        let (object, wanted): (Arc<str>, Vec<_>) =
            (key.into(), ranges.iter().filter(|r| !r.is_empty()).cloned().collect());
        let plan = match self.fresh {
            true => self.query.cache.plan_fresh(&object, &wanted),
            false => self.query.cache.plan(&object, &wanted),
        };
        // Everything is waited for before looking at errors, so the trace counts
        // the requests of a failed call as well.
        let fetched = join_all(plan.started.iter().map(|f| f.done.clone())).await;
        let mut blocks =
            join_all(plan.sources.into_iter().zip(&wanted).map(|(s, r)| receive(key, s, r))).await.into_iter();
        let bytes = fetched.iter().filter_map(|f| f.data.as_ref().ok()).map(|d| d.len() as u64).sum();
        self.push(key, fetched.iter().map(|f| f.requests).sum(), bytes, plan.cache_hits, since);
        let mut next = || blocks.next().unwrap_or_else(|| Err(Error::corrupt("reader returned no data")));
        ranges.iter().map(|r| if r.is_empty() { Ok(Bytes::new()) } else { next() }).collect()
    }
}

async fn receive(key: &str, source: Source, range: &Range<u64>) -> Result<Bytes> {
    let fetch = match source {
        Source::Ready(block) => return Ok(block),
        Source::Wait(fetch) => fetch,
    };
    let data = fetch.done.await.data.map_err(|e| share(&e))?;
    slice(&data, &fetch.span, range).ok_or_else(|| Error::corrupt(format!("{key} ends before {}", range.end)))
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}
