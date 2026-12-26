//! Reads the log forward from a known position.

use std::sync::Arc;
use std::time::Duration;

use coldseek_core::{Error, Result, keys::Namespace, wal::WalEntry};
use futures::future::join_all;
use object_store::{ObjectStore, path::Path};

use crate::manifest_store::ManifestStore;
use crate::retry::Retry;

const ATTEMPTS: u32 = 5;
const TIMEOUT: Duration = Duration::from_secs(10);
const BACKOFF: Duration = Duration::from_millis(100);
/// The usual tail is short or empty, so reading starts narrow and widens only
/// while entries keep turning up.
const FIRST_WINDOW: u64 = 2;
const MAX_WINDOW: u64 = 16;

pub struct WalReader {
    store: Arc<dyn ObjectStore>,
    ns: Namespace,
    manifests: ManifestStore,
    retry: Retry,
}

impl WalReader {
    pub fn new(store: Arc<dyn ObjectStore>, ns: Namespace) -> Self {
        Self::with_seed(store, ns, rand::random())
    }

    /// Fixes the retry delays, so that a simulated run replays exactly.
    pub fn with_seed(store: Arc<dyn ObjectStore>, ns: Namespace, seed: u64) -> Self {
        let manifests = ManifestStore::with_seed(store.clone(), ns.clone(), seed);
        Self { store, ns, manifests, retry: Retry::new(ATTEMPTS, TIMEOUT, BACKOFF, seed) }
    }

    /// For loading the manifest that goes with this log. `requests` includes it.
    pub fn manifests(&self) -> &ManifestStore {
        &self.manifests
    }

    /// Requests sent so far for the log and the manifest, repeats included.
    pub fn requests(&self) -> u64 {
        self.retry.requests() + self.manifests.requests()
    }

    /// How many steps, each waiting for the one before, a `tail` that found this
    /// many entries took: one per window, then the manifest.
    pub fn steps(entries: usize) -> u32 {
        let (mut covered, mut width, mut windows) = (0, FIRST_WINDOW, 0);
        while covered <= entries as u64 {
            covered += width;
            width = (width * 2).min(MAX_WINDOW);
            windows += 1;
        }
        windows + 1
    }

    /// Every entry after `after`, in order, found by reading forward until a key
    /// is missing. Uses GETs, not LISTs, which cost ten times more on R2.
    ///
    /// Fails with `Error::Conflict` if entries after `after` may have been deleted.
    /// They are in segments that the caller doesn't know about yet, so it must
    /// load the manifest again and continue from its `wal_indexed`.
    pub async fn tail(&self, after: u64) -> Result<Vec<WalEntry>> {
        let first = after.saturating_add(1);
        let entries = self.run_from(first).await?;
        // A missing key is the end of the log only if it was never deleted, and
        // a key that was deleted may since have been filled by a writer that is
        // about to notice and append again elsewhere. Either way some position
        // from `first` on is below the floor. The floor is published before
        // anything is deleted, so a manifest read AFTER those GETs shows it.
        let Some((manifest, _)) = self.manifests.load().await? else {
            return Err(Error::NotFound(format!("namespace {}", self.ns.as_str())));
        };
        if first < manifest.wal_floor {
            return Err(Error::Conflict(format!("log entries below {} may be deleted", manifest.wal_floor)));
        }
        Ok(entries)
    }

    /// The contiguous run of entries starting at `next`.
    async fn run_from(&self, mut next: u64) -> Result<Vec<WalEntry>> {
        let mut entries = vec![];
        let mut width = FIRST_WINDOW;
        loop {
            let window = next..next.saturating_add(width);
            if window.is_empty() {
                return Ok(entries);
            }
            next = window.end;
            for entry in join_all(window.map(|seq| self.read(seq))).await {
                match entry? {
                    Some(entry) => entries.push(entry),
                    None => return Ok(entries),
                }
            }
            width = (width * 2).min(MAX_WINDOW);
        }
    }

    async fn read(&self, seq: u64) -> Result<Option<WalEntry>> {
        let key = Path::from(self.ns.wal(seq));
        let Some(object) = self.retry.read(self.store.as_ref(), &key).await? else { return Ok(None) };
        let entry = WalEntry::decode(&object.bytes)?;
        if entry.seq != seq {
            return Err(Error::corrupt(format!("wal: {key} holds entry {}", entry.seq)));
        }
        Ok(Some(entry))
    }
}
