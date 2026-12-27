//! Everything the engine takes from outside besides the object store: random
//! numbers, the wall clock, and threads for CPU-bound work. A simulation replaces
//! all three, so that one seed always gives the same run.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use coldseek_core::{Error, Result};
use rand::{Rng, SeedableRng, rngs::StdRng};
use tokio::time::Instant;

/// Clones share one source.
#[derive(Clone, Default)]
pub struct Env(Option<Arc<Simulated>>);

struct Simulated {
    rng: Mutex<StdRng>,
    clock_ms: u64,
    started: Instant,
}

impl Env {
    /// Random numbers come from `seed`. The wall clock starts at `clock_ms` and
    /// follows tokio's clock, which can be paused. CPU-bound work runs inline.
    pub fn simulated(seed: u64, clock_ms: u64) -> Self {
        let rng = Mutex::new(StdRng::seed_from_u64(seed));
        Self(Some(Arc::new(Simulated { rng, clock_ms, started: Instant::now() })))
    }

    pub(crate) fn random_id(&self) -> u128 {
        match &self.0 {
            Some(s) => s.rng.lock().unwrap_or_else(PoisonError::into_inner).random(),
            None => rand::random(),
        }
    }

    pub(crate) fn random_seed(&self) -> u64 {
        self.random_id() as u64
    }

    pub(crate) fn now_ms(&self) -> u64 {
        match &self.0 {
            Some(s) => s.clock_ms + s.started.elapsed().as_millis() as u64,
            None => SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
        }
    }

    pub(crate) async fn off_thread<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        match &self.0 {
            Some(_) => work(),
            None => tokio::task::spawn_blocking(work).await.map_err(Error::storage)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn heavy_work_leaves_the_runtime_thread_unless_simulated() {
        let here = std::thread::current().id();
        let where_run = |env: Env| async move { env.off_thread(|| Ok(std::thread::current().id())).await.unwrap() };
        assert_ne!(where_run(Env::default()).await, here);
        assert_eq!(where_run(Env::simulated(1, 0)).await, here);
    }
}
