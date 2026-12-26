//! Load and compare-and-swap the manifest.

use std::sync::Arc;

use coldseek_core::{Manifest, Result, keys::Namespace};
use object_store::ObjectStore;

/// Opaque token from a load, required to replace what was loaded.
#[derive(Debug, Clone)]
pub struct ManifestVersion(pub object_store::UpdateVersion);

#[derive(Clone)]
pub struct ManifestStore {}

impl ManifestStore {
    pub fn new(_store: Arc<dyn ObjectStore>, _ns: Namespace) -> Self {
        todo!("worker 1")
    }
    pub async fn load(&self) -> Result<Option<(Manifest, ManifestVersion)>> {
        todo!("worker 1")
    }
    /// Fails with `Error::Conflict` if one already exists.
    pub async fn create(&self, _m: &Manifest) -> Result<ManifestVersion> {
        todo!("worker 1")
    }
    /// Fails with `Error::Conflict` if the manifest changed since `expected`.
    /// If the reply is lost, reloads and compares before deciding.
    pub async fn swap(&self, _next: &Manifest, _expected: &ManifestVersion) -> Result<ManifestVersion> {
        todo!("worker 1")
    }
}
