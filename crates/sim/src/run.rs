//! One seed, from an empty bucket to a verdict.

use std::cell::{Cell, RefCell};
use std::ops::AddAssign;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Once;
use std::time::Duration;

use futures::future::{Either, join_all, select};

use crate::{
    checker::{Verdict, check, culprit},
    finish::{self, Litter},
    history::{History, Reply},
    logs::Collector,
    plan::Plan,
    store::World,
    world::Cluster,
};

/// Longer than any request can stay in flight, so nothing lands afterwards.
const DRAIN: Duration = Duration::from_secs(4 * 3600);

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Judge only by what clients were told, not by the protocol between servers.
    pub clients_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Totals {
    pub operations: u64,
    pub acknowledged: u64,
    pub unknown_writes: u64,
    pub reads: u64,
    pub crashes: u64,
    pub manifests: u64,
    pub orphans: u64,
    /// Seeds in which nothing excuses an orphan, so that one is a failure.
    pub tidy: u64,
}

impl AddAssign for Totals {
    fn add_assign(&mut self, o: Self) {
        self.operations += o.operations;
        self.acknowledged += o.acknowledged;
        self.unknown_writes += o.unknown_writes;
        self.reads += o.reads;
        self.crashes += o.crashes;
        self.manifests += o.manifests;
        self.orphans += o.orphans;
        self.tidy += o.tidy;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub seed: u64,
    pub problems: Vec<String>,
    pub undecided: bool,
    pub history: History,
    pub totals: Totals,
}

impl Outcome {
    pub fn passed(&self) -> bool {
        self.problems.is_empty() && !self.undecided
    }

    /// Everything needed to understand a failure and to repeat it.
    pub fn report(&self) -> String {
        let key = self.problems.iter().find_map(|p| culprit(p));
        let verdict = if self.undecided { "the checker gave up\n".into() } else { String::new() };
        format!(
            "seed {} failed\n{verdict}{}\n\nplan: {:#?}\n\n{}\nrepeat with: coldseek-sim --start {} --seeds 1\n",
            self.seed,
            self.problems.join("\n"),
            Plan::new(self.seed),
            self.history.trace(key),
            self.seed
        )
    }
}

thread_local! {
    static SIMULATING: Cell<bool> = const { Cell::new(false) };
    /// A panic inside a spawned task never reaches the caller, so it is kept here.
    static PANICS: RefCell<Vec<String>> = const { RefCell::new(vec![]) };
}

fn collect_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if SIMULATING.get() {
                PANICS.with_borrow_mut(|all| all.push(format!("panic: {info}")));
            } else {
                usual(info);
            }
        }));
    });
}

/// Index builds use rayon. A pool made of just this thread keeps them on it,
/// which is both repeatable and faster for a handful of documents.
fn single_threaded_rayon() {
    thread_local!(static POOL: Option<rayon::ThreadPool> =
        rayon::ThreadPoolBuilder::new().num_threads(1).use_current_thread().build().ok());
    POOL.with(|_| ());
}

pub fn run(seed: u64, options: Options) -> Outcome {
    collect_panics();
    single_threaded_rayon();
    SIMULATING.set(true);
    let outcome = catch_unwind(AssertUnwindSafe(|| simulate(seed, options)));
    SIMULATING.set(false);
    let panics = PANICS.take();
    let mut outcome = outcome.unwrap_or_else(|_| Outcome {
        seed,
        problems: vec![],
        undecided: false,
        history: History::default(),
        totals: Totals::default(),
    });
    outcome.problems.extend(panics);
    outcome
}

fn simulate(seed: u64, options: Options) -> Outcome {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("a runtime without I/O always starts");
    runtime.block_on(async {
        let world = World::new();
        let _logs = tracing::subscriber::set_default(Collector(world.clone()));
        let cluster = Cluster::new(world.clone(), Plan::new(seed), seed);
        let clients = (0..cluster.plan.clients)
            .map(|c| tokio::spawn(cluster.clone().client(c, seed.wrapping_mul(1_000) + c as u64)));
        let clients = join_all(clients.collect::<Vec<_>>());
        let chaos = Box::pin(cluster.chaos());
        if let Either::Left((finished, _)) = select(clients, chaos).await {
            // A panicking client is reported through the panic hook.
            drop(finished);
        }
        // Some runs end with every server dead, the others just go quiet.
        if seed % 2 == 0 && !cluster.plan.calm {
            (0..cluster.plan.servers.len()).for_each(|i| cluster.crash(i));
        }
        tokio::time::sleep(DRAIN).await;
        let finished = finish::finish(&cluster, seed).await;
        judge(seed, options, &world, finished, finish::litter(&cluster, seed).await)
    })
}

fn judge(seed: u64, options: Options, world: &World, finished: Vec<String>, litter: Litter) -> Outcome {
    let mut log = world.log();
    let history = std::mem::take(&mut log.history);
    let verdict = check(&history);
    let mut problems = vec![];
    if let Verdict::Violation(why) = &verdict {
        problems.push(why.clone());
    }
    problems.append(&mut log.replies);
    problems.extend(finished);
    let tidy = !history.excuses_orphans();
    if !options.clients_only {
        problems.append(&mut log.protocol);
        problems.extend(litter.problems);
        problems.extend(litter.orphans.iter().filter(|_| tidy).map(|key| format!("nobody will ever delete {key}")));
    }
    let totals = totals(&history, litter.orphans.len(), tidy);
    Outcome { seed, problems, undecided: verdict == Verdict::Undecided, history, totals }
}

fn totals(history: &History, orphans: usize, tidy: bool) -> Totals {
    let count = |keep: &dyn Fn(&crate::history::Op) -> bool| history.ops.iter().filter(|op| keep(op)).count() as u64;
    let noted = |text: &str| history.notes.iter().filter(|n| n.text.contains(text)).count() as u64;
    Totals {
        operations: history.ops.len() as u64,
        acknowledged: count(&|op| matches!(op.reply, Some(Reply::Written(_)))),
        unknown_writes: count(&|op| op.is_write() && !op.is_certain()),
        reads: count(&|op| !op.is_write() && op.is_certain()),
        crashes: noted(" crashed"),
        manifests: noted(" published epoch"),
        orphans: orphans as u64,
        tidy: u64::from(tidy),
    }
}
