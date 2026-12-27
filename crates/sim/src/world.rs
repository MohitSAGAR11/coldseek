//! Servers that come and go, and clients that use whichever is up.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use coldseek_core::{
    Error,
    service::{SearchService, WriteAck},
};
use coldseek_engine::{Engine, Env};
use coldseek_storage::FaultStore;
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IteratorRandom};
use tokio::{
    sync::Notify,
    time::{Instant, sleep, timeout},
};

use crate::{
    documents,
    history::{Call, Key, Reply, Source, Version},
    plan::{Plan, ServerPlan},
    store::World,
};

/// Any fixed date. The engine only subtracts one clock reading from another.
pub const EPOCH_MS: i64 = 1_700_000_000_000;
const MAX_BATCH: usize = 3;

#[derive(Clone)]
pub struct Server {
    pub number: usize,
    pub engine: Arc<Engine>,
    store: FaultStore,
    crash: Arc<Crash>,
}

/// Not a `watch` channel, because that wakes its receivers in random order.
#[derive(Default)]
struct Crash {
    happened: AtomicBool,
    bell: Notify,
}

impl Crash {
    fn happen(&self) {
        self.happened.store(true, SeqCst);
        self.bell.notify_waiters();
    }
    async fn wait(&self) {
        let bell = self.bell.notified();
        if !self.happened.load(SeqCst) {
            bell.await;
        }
    }
}

pub struct Cluster {
    pub world: Arc<World>,
    pub plan: Plan,
    up: Mutex<Vec<Option<Server>>>,
    /// Decides schedules and seeds that belong to no particular client.
    rng: Mutex<StdRng>,
    versions: Mutex<Version>,
}

impl Cluster {
    pub fn new(world: Arc<World>, plan: Plan, seed: u64) -> Arc<Self> {
        let up = Mutex::new(vec![None; plan.servers.len()]);
        let rng = Mutex::new(StdRng::seed_from_u64(!seed));
        let cluster = Self { world, plan, up, rng, versions: Mutex::new(0) };
        (0..cluster.plan.servers.len()).for_each(|i| cluster.start(i));
        Arc::new(cluster)
    }

    fn random<T>(&self, draw: impl FnOnce(&mut StdRng) -> T) -> T {
        draw(&mut locked(&self.rng))
    }

    /// A new process: empty memory, a new identity, its own luck.
    fn start(&self, number: usize) {
        let ServerPlan { faults, clock_skew_ms } = self.plan.servers[number].clone();
        let (fault_seed, engine_seed, life) = self.random(|r| (r.random(), r.random(), r.random::<u16>()));
        let recorded = self.world.store(format!("server {number}/{life:04x}"));
        let store = FaultStore::new(recorded, coldseek_storage::FaultPlan { seed: fault_seed, ..faults });
        let clock = EPOCH_MS + clock_skew_ms + self.world.now_ms() as i64;
        let env = Env::simulated(engine_seed, clock as u64);
        let engine = Arc::new(Engine::with_env(Arc::new(store.clone()), self.plan.engine.clone(), env));
        let server = Server { number, engine, store, crash: Arc::default() };
        locked(&self.up)[number] = Some(server);
        self.world.note(format!("server {number}/{life:04x} started"));
    }

    /// Cuts the server off and drops whatever it was doing, half way.
    pub fn crash(&self, number: usize) {
        let Some(server) = locked(&self.up)[number].take() else { return };
        server.store.kill();
        self.world.note(format!("server {number} crashed"));
        server.crash.happen();
    }

    /// Gives every server that is still up a perfect connection.
    pub fn heal(&self) -> Vec<Server> {
        let up: Vec<Server> = locked(&self.up).iter().flatten().cloned().collect();
        up.iter().for_each(|server| server.store.heal());
        up
    }

    fn any_up(&self, rng: &mut StdRng) -> Option<Server> {
        locked(&self.up).iter().flatten().choose(rng).cloned()
    }

    /// Runs until dropped.
    pub async fn chaos(&self) {
        let Some(every) = self.plan.crash_every_ms else { return std::future::pending().await };
        let mut restarts: Vec<(Instant, usize)> = vec![];
        loop {
            let next = Instant::now() + Duration::from_millis(self.random(|r| r.random_range(0..=every * 2)));
            restarts.sort();
            while let Some((at, number)) = restarts.first().copied().filter(|(at, _)| *at <= next) {
                tokio::time::sleep_until(at).await;
                restarts.remove(0);
                self.start(number);
            }
            tokio::time::sleep_until(next).await;
            let number = self.random(|r| r.random_range(0..self.plan.servers.len()));
            if locked(&self.up)[number].is_some() {
                self.crash(number);
                let down = Duration::from_millis(self.random(|r| r.random_range(0..=self.plan.down_ms)));
                restarts.push((Instant::now() + down, number));
            }
        }
    }

    pub async fn client(self: Arc<Self>, number: usize, seed: u64) {
        let mut rng = StdRng::seed_from_u64(seed);
        for turn in 0..self.plan.ops_per_client {
            sleep(Duration::from_millis(rng.random_range(0..=self.plan.think_ms))).await;
            let server = loop {
                match self.any_up(&mut rng) {
                    Some(server) => break server,
                    None => sleep(Duration::from_millis(1 + self.plan.down_ms / 4)).await,
                }
            };
            if rng.random_bool(0.03) {
                server.engine.drop_cache().await;
            }
            let load = number == 0 && turn == 0 && self.plan.bulk_load;
            let call = if load { self.everything() } else { self.pick_call(&mut rng) };
            // Spread over many scales, to stop at every possible step.
            let patience = rng.random_bool(self.plan.give_up).then(|| 1 << rng.random_range(0..14));
            self.issue(number, &server, call, rng.random(), patience).await;
        }
    }

    fn pick_call(&self, rng: &mut StdRng) -> Call {
        let some = |rng: &mut StdRng| {
            let mut keys = (0..self.plan.keys).choose_multiple(rng, MAX_BATCH);
            keys.truncate(rng.random_range(1..=MAX_BATCH));
            keys.sort_unstable();
            keys
        };
        if rng.random_bool(self.plan.writes) {
            return match rng.random_range(0..10) {
                0..6 => Call::Upsert(some(rng).into_iter().map(|k| (k, self.new_version())).collect()),
                6..9 => Call::Delete(some(rng)),
                _ => Call::Compact,
            };
        }
        let how = match rng.random_range(0..11) {
            0..4 => Source::Get,
            4..6 => Source::Vector,
            6 => Source::Text,
            7 => Source::Word,
            8 => Source::Hybrid,
            9 => Source::Filtered,
            _ => return Call::Count,
        };
        let choice = rng.random_range(0..self.plan.keys);
        Call::Read { how, keys: documents::scope(how, self.plan.keys, choice) }
    }

    fn everything(&self) -> Call {
        Call::Load((0..self.plan.keys).map(|k| (k, self.new_version())).collect())
    }

    fn new_version(&self) -> Version {
        let mut last = locked(&self.versions);
        *last += 1;
        *last
    }

    /// Sends one request and records what became of it.
    pub async fn issue(&self, client: usize, server: &Server, call: Call, seed: u64, patience: Option<u64>) -> Reply {
        let op = self.world.log().history.call(client, server.number, call.clone(), self.world.now_ms());
        let work = perform(&self.world, &server.engine, &call, seed);
        let patience = patience.map_or(Duration::MAX, Duration::from_millis);
        // In order, never at random: a reply that is ready counts.
        let reply = tokio::select! {
            biased;
            done = timeout(patience, work) => done.unwrap_or_else(|_| Reply::Failed("the client gave up".into())),
            () = server.crash.wait() => Reply::Crashed,
        };
        let ms = self.world.now_ms();
        self.world.log().history.reply(op, reply.clone(), ms);
        if self.plan.calm && !excusable(&call, &reply) {
            self.world.log().replies.push(format!("{call} failed without a fault: {reply}"));
        }
        reply
    }
}

/// Two servers may always compact at once, and then one of them has to lose. A
/// bulk load loses to any earlier write.
fn excusable(call: &Call, reply: &Reply) -> bool {
    match reply {
        Reply::Failed(why) => {
            why.starts_with("conflict") && matches!(call, Call::Compact | Call::Load(_)) || is_missing(why)
        }
        _ => true,
    }
}

const MISSING: &str = "not found: namespace";

fn is_missing(why: &str) -> bool {
    why.starts_with(MISSING)
}

async fn perform(world: &World, engine: &Engine, call: &Call, seed: u64) -> Reply {
    let ns = &world.ns;
    let written = |ack: Result<WriteAck, Error>| {
        ack.map(|ack| {
            world.acknowledged(ack.seq);
            Reply::Written(ack.seq)
        })
    };
    let build = |docs: &BTreeMap<_, _>| docs.iter().map(|(&k, &v)| documents::document(k, v)).collect();
    let outcome = match call {
        Call::Upsert(docs) => written(engine.upsert(ns, build(docs)).await),
        Call::Load(docs) => engine.bulk_load(ns, build(docs)).await.map(|()| Reply::Loaded),
        Call::Delete(keys) => written(engine.delete(ns, keys.iter().map(|&k| documents::id(k)).collect()).await),
        Call::Read { how: Source::Get, keys } => {
            engine.get(ns, &documents::id(keys[0])).await.map(|doc| wellformed(world, get_reply(keys, doc)))
        }
        Call::Read { how, keys } => {
            let request = documents::request(*how, keys, seed, seed % 4 == 0);
            let hits = engine.search(ns, request).await.map(|r| r.hits);
            hits.map(|hits| wellformed(world, documents::found(keys, hits)))
        }
        Call::Count => engine.stats(ns).await.map(|s| Reply::Counted(s.documents)),
        Call::Compact => engine.compact(ns).await.map(|report| Reply::Compacted(format!("{report:?}"))),
    };
    match outcome {
        Ok(reply) => reply,
        Err(e) => failed(world, call, &e),
    }
}

fn get_reply(keys: &[Key], doc: Option<coldseek_engine::StoredDoc>) -> Result<BTreeMap<Key, Version>, String> {
    let Some(doc) = doc else { return Ok(BTreeMap::new()) };
    let (key, version) = documents::intact(&doc)?;
    if keys != [key] {
        return Err(format!("asked for {keys:?} and got {}", doc.id));
    }
    Ok([(key, version)].into())
}

fn wellformed(world: &World, found: Result<BTreeMap<Key, Version>, String>) -> Reply {
    match found {
        Ok(docs) => Reply::Found(docs),
        Err(why) => {
            world.log().replies.push(why.clone());
            Reply::Failed(why)
        }
    }
}

fn failed(world: &World, call: &Call, e: &Error) -> Reply {
    let why = e.to_string();
    if matches!(e, Error::Corrupt(_) | Error::InvalidInput(_)) {
        world.log().replies.push(format!("{call}: {why}"));
    }
    match call {
        // Clients read this as "no such document", so it has to be true.
        Call::Read { .. } if matches!(e, Error::NotFound(_)) => Reply::Found(BTreeMap::new()),
        Call::Count if matches!(e, Error::NotFound(_)) => Reply::Counted(0),
        _ => Reply::Failed(why),
    }
}

/// A server with a perfect connection, for checking what is left at the end.
pub fn healthy(world: &Arc<World>, plan: &Plan, number: usize, seed: u64) -> Server {
    let store = FaultStore::new(world.store(format!("checker {number}")), coldseek_storage::FaultPlan::default());
    let env = Env::simulated(seed, (EPOCH_MS + world.now_ms() as i64) as u64);
    let engine = Arc::new(Engine::with_env(Arc::new(store.clone()), plan.engine.clone(), env));
    Server { number, engine, store, crash: Arc::default() }
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
