//! Load and compare-and-swap the manifest.

use std::sync::Arc;
use std::time::Duration;

use coldseek_core::{Error, Manifest, Result, keys::Namespace};
use object_store::{ObjectStore, PutMode, PutPayload, path::Path};
use serde::{Deserialize, Serialize};

use crate::retry::Retry;

const ATTEMPTS: u32 = 8;
const TIMEOUT: Duration = Duration::from_secs(10);
/// R2 accepts about one write per second to the same key and answers 429 above
/// that, so the first retry already waits for about that long.
const BACKOFF: Duration = Duration::from_secs(1);

/// Opaque token from a load, required to replace what was loaded.
#[derive(Debug, Clone)]
pub struct ManifestVersion(pub object_store::UpdateVersion);

/// The manifest as stored. One changed digit in `wal_floor` would still be valid
/// JSON and could lose a write, so the fields are covered by a checksum.
#[derive(Serialize, Deserialize)]
struct Stored {
    #[serde(flatten)]
    manifest: Manifest,
    crc32: u32,
}

#[derive(Clone)]
pub struct ManifestStore {
    store: Arc<dyn ObjectStore>,
    key: Path,
    retry: Retry,
}

impl ManifestStore {
    pub fn new(store: Arc<dyn ObjectStore>, ns: Namespace) -> Self {
        Self::with_seed(store, ns, rand::random())
    }

    /// Fixes the retry delays, so that a simulated run replays exactly.
    pub fn with_seed(store: Arc<dyn ObjectStore>, ns: Namespace, seed: u64) -> Self {
        Self { store, key: Path::from(ns.manifest()), retry: Retry::new(ATTEMPTS, TIMEOUT, BACKOFF, seed) }
    }

    pub(crate) fn requests(&self) -> u64 {
        self.retry.requests()
    }

    pub async fn load(&self) -> Result<Option<(Manifest, ManifestVersion)>> {
        let Some(object) = self.retry.read(self.store.as_ref(), &self.key).await? else { return Ok(None) };
        Ok(Some((decode(&object.bytes)?, ManifestVersion(object.version))))
    }

    /// Fails with `Error::Conflict` if one already exists, and with
    /// `Error::Uncertain` under the same rule as [`swap`](Self::swap).
    pub async fn create(&self, m: &Manifest) -> Result<ManifestVersion> {
        self.write(m, PutMode::Create).await
    }

    /// Fails with `Error::Conflict` only if this swap definitely did not take
    /// effect, because the manifest had already changed since `expected`.
    ///
    /// Fails with `Error::Uncertain` if it may have. The segment files named in
    /// `next` may then be live, even if the current manifest is not `next`, so
    /// load the manifest and check before deleting any of them.
    pub async fn swap(&self, next: &Manifest, expected: &ManifestVersion) -> Result<ManifestVersion> {
        self.write(next, PutMode::Update(expected.0.clone())).await
    }

    /// Writes until the outcome is known.
    ///
    /// `ambiguous` records whether any attempt might have taken effect without
    /// our knowing. Until then a failed precondition is proof that nothing of
    /// ours was written: each attempt is one request (`store_from_env` turns off
    /// the client's own retries for conditional writes) and each was refused.
    ///
    /// Afterwards the current manifest decides. If it equals ours, we are done.
    /// If it is something else, ours may have been written and then replaced by a
    /// swap built on top of it. Only the caller can sort that out.
    async fn write(&self, m: &Manifest, mode: PutMode) -> Result<ManifestVersion> {
        check(m)?;
        let payload = PutPayload::from(encode(m)?);
        let mut ambiguous = false;
        let mut last = String::new();
        for attempt in 0..self.retry.max_attempts {
            if attempt > 0 {
                self.retry.pause(attempt - 1).await;
            }
            let put = self.retry.put(self.store.as_ref(), &self.key, payload.clone(), mode.clone().into()).await;
            let failure = match put {
                Ok(done) => return Ok(ManifestVersion(done.into())),
                Err(failure) => failure,
            };
            ambiguous |= !is_refusal(&failure.error);
            last = failure.error.to_string();
            match self.settle(m, &mode, ambiguous).await {
                Ok(Some(version)) => return Ok(version),
                Ok(None) if failure.permanent => break,
                Ok(None) => {}
                Err(decided) => return Err(decided),
            }
        }
        Err(Error::Uncertain(format!("manifest {}: gave up: {last}", self.key)))
    }

    /// Reads the manifest back after a failed write. `None` means that it is
    /// still as it was before, so the write can be repeated.
    async fn settle(&self, ours: &Manifest, mode: &PutMode, ambiguous: bool) -> Result<Option<ManifestVersion>> {
        let conflict = || Error::Conflict(format!("manifest {} was changed by another writer", self.key));
        let current = match self.load().await {
            Err(Error::Storage(_)) if !ambiguous => return Err(conflict()),
            Err(Error::Storage(e)) => {
                return Err(Error::Uncertain(format!("manifest {}: could not be read back: {e}", self.key)));
            }
            current => current?,
        };
        let unchanged = match (&current, mode) {
            (None, PutMode::Create) => true,
            (Some((_, version)), PutMode::Update(expected)) => version.0.e_tag == expected.e_tag,
            _ => false,
        };
        match current {
            _ if unchanged => Ok(None),
            _ if !ambiguous => Err(conflict()),
            Some((manifest, version)) if manifest == *ours => Ok(Some(version)),
            _ => Err(Error::Uncertain(format!(
                "manifest {} was replaced by another writer, possibly after our write took effect",
                self.key
            ))),
        }
    }
}

/// The store answered, and the answer was that nothing was written.
fn is_refusal(error: &object_store::Error) -> bool {
    use object_store::Error::{AlreadyExists, Precondition};
    matches!(error, AlreadyExists { .. } | Precondition { .. })
}

/// Entries below the floor get deleted. One that no segment contains would be an
/// acknowledged write lost, so such a manifest is never written.
fn check(m: &Manifest) -> Result<()> {
    if m.wal_floor > m.wal_indexed.saturating_add(1) {
        return Err(Error::invalid(format!("wal_floor {} is past wal_indexed {}", m.wal_floor, m.wal_indexed)));
    }
    Ok(())
}

pub(crate) fn encode(m: &Manifest) -> Result<Vec<u8>> {
    let failed = |e| Error::invalid(format!("manifest encode: {e}"));
    let crc32 = crc32fast::hash(&serde_json::to_vec(m).map_err(failed)?);
    serde_json::to_vec(&Stored { manifest: m.clone(), crc32 }).map_err(failed)
}

pub(crate) fn decode(bytes: &[u8]) -> Result<Manifest> {
    let bad = |why: String| Error::corrupt(format!("manifest: {why}"));
    let Stored { manifest, crc32 } = serde_json::from_slice(bytes).map_err(|e| bad(e.to_string()))?;
    if manifest.format != Manifest::FORMAT {
        return Err(bad(format!("unsupported format {}", manifest.format)));
    }
    let again = serde_json::to_vec(&manifest).map_err(|e| bad(e.to_string()))?;
    if crc32fast::hash(&again) != crc32 {
        return Err(bad("checksum mismatch".into()));
    }
    Ok(manifest)
}
