//! What one seed does: how many servers, how unreliable, how hurried.

use std::time::Duration;

use coldseek_engine::EngineConfig;
use coldseek_storage::{FaultPlan, WalConfig};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};

use crate::history::{Key, MAX_KEYS};

pub const DIM: usize = 8;
const MINUTE_MS: u64 = 60_000;

#[derive(Debug, Clone)]
pub struct Plan {
    /// No faults, no crashes, no hurry: here every operation has to succeed.
    pub calm: bool,
    pub servers: Vec<ServerPlan>,
    pub clients: usize,
    pub ops_per_client: usize,
    pub keys: Key,
    /// One client begins by loading every document at once.
    pub bulk_load: bool,
    /// Longest pause between two operations of one client.
    pub think_ms: u64,
    /// Average time between crashes, and longest time a server stays down.
    pub crash_every_ms: Option<u64>,
    pub down_ms: u64,
    /// Chance that a client gives up on an operation, which cancels it half way.
    pub give_up: f64,
    /// Share of operations that write.
    pub writes: f64,
    pub engine: EngineConfig,
}

#[derive(Debug, Clone)]
pub struct ServerPlan {
    /// Its seed is replaced on every start.
    pub faults: FaultPlan,
    pub clock_skew_ms: i64,
}

impl Plan {
    pub fn new(seed: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let calm = rng.random_bool(0.1);
        let crashes = !calm && rng.random_bool(0.7);
        let give_up = !calm && rng.random_bool(0.3);
        // Everything is a multiple of how long a request takes. Independent times
        // would mostly give servers that never finish anything, or never overlap.
        let trip_ms = pick(&mut rng, &[1, 10, 100, 1_000]);
        let servers = (0..rng.random_range(2..=4)).map(|_| ServerPlan::new(&mut rng, trip_ms, calm)).collect();
        Self {
            calm,
            servers,
            clients: rng.random_range(2..=5),
            ops_per_client: rng.random_range(8..=24),
            keys: rng.random_range(2..=MAX_KEYS as Key - 2),
            bulk_load: rng.random_bool(0.2),
            think_ms: trip_ms * pick(&mut rng, &[0, 1, 10, 50]),
            crash_every_ms: crashes.then(|| trip_ms * pick(&mut rng, &[30, 150, 1_000])),
            down_ms: trip_ms * pick(&mut rng, &[1, 20]),
            give_up: if give_up { 0.15 } else { 0.0 },
            writes: rng.random_range(0.3..0.8),
            engine: engine(&mut rng, trip_ms, calm),
        }
    }
}

impl ServerPlan {
    /// Each server gets its own, so that a slow one competes with fast ones.
    fn new(rng: &mut StdRng, trip_ms: u64, calm: bool) -> Self {
        if calm {
            let max_latency_ms = trip_ms.min(100);
            return Self { faults: FaultPlan { max_latency_ms, ..FaultPlan::default() }, clock_skew_ms: 0 };
        }
        let mut chance = |most: f64| if rng.random_bool(0.4) { 0.0 } else { rng.random_range(0.0..most) };
        let (fail_before, fail_after, throttle, stall) = (chance(0.2), chance(0.3), chance(0.1), chance(0.1));
        let max_latency_ms = trip_ms * pick(rng, &[0, 1, 1, 1, 20]);
        let stall_ms = trip_ms * pick(rng, &[20, 200, 2_000]);
        let skewed = rng.random_bool(0.15);
        let skew = 20 * MINUTE_MS as i64;
        Self {
            faults: FaultPlan { seed: 0, fail_before, fail_after, throttle, max_latency_ms, stall, stall_ms },
            clock_skew_ms: if skewed { rng.random_range(-skew..=skew) } else { 0 },
        }
    }
}

/// Small limits, so that merging, trimming and deleting happen all the time.
fn engine(rng: &mut StdRng, trip_ms: u64, calm: bool) -> EngineConfig {
    let put_timeout_ms = if calm { 10_000 } else { trip_ms * pick(rng, &[2, 20, 2_000]) };
    let wal = WalConfig {
        linger: Duration::from_millis(trip_ms * pick(rng, &[0, 1, 10])),
        max_batch_ops: pick(rng, &[1, 4, 1_000]),
        put_timeout: Duration::from_millis(put_timeout_ms),
        max_attempts: pick(rng, &[2, 4, 8]),
        ..WalConfig::default()
    };
    let grace_ms = pick(rng, &[0, 0, trip_ms * 5, MINUTE_MS, 15 * MINUTE_MS]);
    EngineConfig {
        dim: DIM,
        // Never evicts. Evictions depend on a randomly seeded hash, so they would
        // differ between two runs of a seed. Clients empty the cache instead.
        cache_bytes: 64 << 20,
        wal,
        compact_after: pick(rng, &[None, Some(1), Some(2), Some(5)]),
        merge_max_rows: pick(rng, &[2, 1_000, 1_000]),
        merge_fanin: rng.random_range(1..=4),
        retire_grace: Duration::from_millis(if calm { 15 * MINUTE_MS } else { grace_ms }),
        // Without any slack a reader may lose the race against trimming for ever.
        wal_keep: if calm { 16 } else { pick(rng, &[0, 0, 1, 3, 64]) },
        compact_after_docs: pick(rng, &[4, 4_000]),
        ..EngineConfig::default()
    }
}

fn pick<T: Clone>(rng: &mut StdRng, options: &[T]) -> T {
    options.choose(rng).expect("options are never empty").clone()
}
