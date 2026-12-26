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
        let think_ms = pick(&mut rng, &[0, 20, 200, 2_000]);
        let servers = (0..rng.random_range(2..=4)).map(|_| ServerPlan::new(&mut rng, calm)).collect();
        Self {
            calm,
            servers,
            clients: rng.random_range(2..=5),
            ops_per_client: rng.random_range(8..=24),
            keys: rng.random_range(2..=MAX_KEYS as Key - 2),
            think_ms,
            crash_every_ms: crashes.then(|| pick(&mut rng, &[200, 1_000, 5_000, 30_000])),
            down_ms: pick(&mut rng, &[10, 500, 10_000]),
            give_up: if give_up { 0.15 } else { 0.0 },
            writes: rng.random_range(0.3..0.8),
            engine: engine(&mut rng, calm),
        }
    }
}

impl ServerPlan {
    /// Each server gets its own, so that a slow one competes with fast ones.
    fn new(rng: &mut StdRng, calm: bool) -> Self {
        if calm {
            let max_latency_ms = pick(rng, &[0, 10, 100]);
            return Self { faults: FaultPlan { max_latency_ms, ..FaultPlan::default() }, clock_skew_ms: 0 };
        }
        let mut chance = |most: f64| if rng.random_bool(0.4) { 0.0 } else { rng.random_range(0.0..most) };
        let (fail_before, fail_after, throttle) = (chance(0.2), chance(0.3), chance(0.1));
        let max_latency_ms = pick(rng, &[0, 10, 10, 100, 100, 1_000, 1_000, 10_000, 60_000, 400_000]);
        let skewed = rng.random_bool(0.15);
        let skew = 20 * MINUTE_MS as i64;
        Self {
            faults: FaultPlan { seed: 0, fail_before, fail_after, throttle, max_latency_ms },
            clock_skew_ms: if skewed { rng.random_range(-skew..=skew) } else { 0 },
        }
    }
}

/// Small limits, so that merging, trimming and deleting happen all the time.
fn engine(rng: &mut StdRng, calm: bool) -> EngineConfig {
    let wal = WalConfig {
        linger: Duration::from_millis(pick(rng, &[0, 5, 200])),
        max_batch_ops: pick(rng, &[1, 4, 1_000]),
        put_timeout: Duration::from_millis(if calm { 10_000 } else { pick(rng, &[300, 2_000, 10_000, 600_000]) }),
        max_attempts: pick(rng, &[2, 4, 8]),
        ..WalConfig::default()
    };
    EngineConfig {
        dim: DIM,
        // Never evicts. Evictions depend on a randomly seeded hash, so they would
        // differ between two runs of a seed. Clients empty the cache instead.
        cache_bytes: 64 << 20,
        wal,
        compact_after: pick(rng, &[None, Some(1), Some(2), Some(5)]),
        merge_max_rows: pick(rng, &[2, 1_000, 1_000]),
        merge_fanin: rng.random_range(1..=4),
        retire_grace: Duration::from_millis(if calm {
            15 * MINUTE_MS
        } else {
            pick(rng, &[0, 0, 1_000, MINUTE_MS, 15 * MINUTE_MS])
        }),
        // Without any slack a reader may lose the race against trimming for ever.
        wal_keep: if calm { 16 } else { pick(rng, &[0, 0, 1, 3, 64]) },
        ..EngineConfig::default()
    }
}

fn pick<T: Clone>(rng: &mut StdRng, options: &[T]) -> T {
    options.choose(rng).expect("options are never empty").clone()
}
