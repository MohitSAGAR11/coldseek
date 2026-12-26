//! Opens the object store named by the environment. See docs/CONTRACTS.md.

use std::sync::Arc;

use coldseek_core::Result;
use object_store::ObjectStore;

/// `COLDSEEK_STORE` is `s3`, `memory` or `local:<path>`.
pub fn store_from_env() -> Result<Arc<dyn ObjectStore>> {
    todo!("worker 1")
}
