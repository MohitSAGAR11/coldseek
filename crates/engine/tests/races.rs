//! Interleavings of two servers that the simulator in crates/sim found.

use std::{sync::Arc, time::Duration};

use coldseek_core::{Attrs, Document, Error, keys::Namespace, service::SearchService};
use coldseek_engine::{Engine, EngineConfig, Env};
use coldseek_storage::{FaultPlan, FaultStore};
use object_store::{ObjectStore, memory::InMemory};

fn cfg() -> EngineConfig {
    EngineConfig {
        dim: 2,
        compact_after: None,
        merge_fanin: 1,
        retire_grace: Duration::ZERO,
        wal_keep: 0,
        ..EngineConfig::default()
    }
}

fn doc(i: u32) -> Document {
    Document {
        id: format!("doc-{i}"),
        vector: vec![1.0, i as f32],
        title: "title".into(),
        text: "text".into(),
        attrs: Attrs::new(),
    }
}

/// A new server has read the manifest when another one replaces the segments it
/// names and deletes their files. "Not found" would tell the client that its
/// document doesn't exist.
#[tokio::test(start_paused = true)]
async fn a_file_deleted_under_a_reader_does_not_make_its_documents_missing() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let ns = Namespace::new("test").unwrap();
    let busy = Engine::with_env(store.clone(), cfg(), Env::simulated(1, 0));
    busy.upsert(&ns, vec![doc(0)]).await.unwrap();
    busy.compact(&ns).await.unwrap();

    let replace_segments = async {
        loop {
            for i in 1..=3 {
                busy.upsert(&ns, vec![doc(i)]).await.unwrap();
                busy.compact(&ns).await.unwrap();
            }
        }
    };
    let read_from_new_servers = async {
        for seed in 0..100 {
            let slow = FaultStore::new(store.clone(), FaultPlan { seed, max_latency_ms: 300, ..FaultPlan::default() });
            let new = Engine::with_env(Arc::new(slow), cfg(), Env::simulated(seed, 0));
            match new.get(&ns, "doc-0").await {
                Ok(found) => assert!(found.is_some(), "seed {seed}"),
                Err(e) => assert!(matches!(e, Error::Conflict(_)), "seed {seed}: {e}"),
            }
        }
    };
    tokio::select! {
        () = read_from_new_servers => {}
        () = replace_segments => {}
    }
}
