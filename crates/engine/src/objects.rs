//! Writes and deletes of objects whose names are unique, so retrying is safe.

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use coldseek_core::{Error, Result};
use futures::StreamExt;
use object_store::{Error as StoreError, ObjectStore, ObjectStoreExt, WriteMultipart, path::Path};

const ATTEMPTS: u32 = 5;
const MULTIPART_ABOVE: usize = 32 << 20;
const PART: usize = 16 << 20;
const PARTS_IN_FLIGHT: usize = 4;
const DELETES_IN_FLIGHT: usize = 16;

pub async fn put(store: &Arc<dyn ObjectStore>, key: &str, bytes: Bytes) -> Result<()> {
    let path = Path::from(key);
    let mut attempt = 0;
    loop {
        let outcome = if bytes.len() > MULTIPART_ABOVE {
            put_multipart(store, &path, &bytes).await
        } else {
            store.put(&path, bytes.clone().into()).await.map(|_| ())
        };
        attempt += 1;
        match outcome {
            Ok(()) => return Ok(()),
            Err(e) if attempt >= ATTEMPTS => return Err(Error::storage(e)),
            Err(e) => {
                tracing::warn!(key, attempt, error = %e, "upload failed, retrying");
                tokio::time::sleep(Duration::from_millis(100 << attempt)).await;
            }
        }
    }
}

async fn put_multipart(store: &Arc<dyn ObjectStore>, path: &Path, bytes: &Bytes) -> Result<(), StoreError> {
    let mut upload = WriteMultipart::new_with_chunk_size(store.put_multipart(path).await?, PART);
    for start in (0..bytes.len()).step_by(PART) {
        upload.wait_for_capacity(PARTS_IN_FLIGHT).await?;
        upload.put(bytes.slice(start..(start + PART).min(bytes.len())));
    }
    upload.finish().await.map(|_| ())
}

/// Best effort. A leftover object costs storage, never correctness.
pub async fn delete_all(store: &Arc<dyn ObjectStore>, keys: impl IntoIterator<Item = String>) {
    futures::stream::iter(keys)
        .for_each_concurrent(DELETES_IN_FLIGHT, |key| async move {
            match store.delete(&Path::from(key.as_str())).await {
                Ok(()) | Err(StoreError::NotFound { .. }) => {}
                Err(e) => tracing::warn!(key, error = %e, "delete failed, object left behind"),
            }
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::memory::InMemory;

    #[tokio::test]
    async fn a_large_object_is_stored_whole() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let bytes: Bytes = (0..MULTIPART_ABOVE + PART + 12_345).map(|i| (i % 251) as u8).collect::<Vec<_>>().into();
        put(&store, "large", bytes.clone()).await.unwrap();
        let stored = store.get(&Path::from("large")).await.unwrap().bytes().await.unwrap();
        assert!(stored == bytes, "{} bytes stored of {}", stored.len(), bytes.len());
    }
}
