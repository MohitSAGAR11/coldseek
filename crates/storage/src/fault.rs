//! Wraps a store and injects the failures real object storage produces.

use std::sync::Arc;

use object_store::ObjectStore;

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
}

/// Worker 1 implements `ObjectStore` for this type.
pub struct FaultStore {}

impl FaultStore {
    pub fn new(_inner: Arc<dyn ObjectStore>, _plan: FaultPlan) -> Self {
        todo!("worker 1")
    }
    /// After this, every call fails, as if the process lost its network.
    pub fn kill(&self) {
        todo!("worker 1")
    }
}
