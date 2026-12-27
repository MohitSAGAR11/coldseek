//! The part of the simulation that runs with every `cargo test`.

use coldseek_sim::{Options, run};

/// Includes seed 57, which found that a file replaced during a read was reported
/// to clients as "not found".
const SEEDS: u64 = 300;
const THREADS: u64 = 4;

#[test]
fn no_seed_breaks_a_promise() {
    let check = |first: u64| {
        for seed in (first..SEEDS).step_by(THREADS as usize) {
            let outcome = run(seed, Options::default());
            assert!(outcome.passed(), "{}", outcome.report());
        }
    };
    std::thread::scope(|s| (0..THREADS).for_each(|t| drop(s.spawn(move || check(t)))));
}

/// Without this a failing seed could not be examined.
#[test]
fn a_seed_replays_exactly() {
    for seed in 1_000..1_025 {
        let (first, again) = (run(seed, Options::default()), run(seed, Options::default()));
        assert!(first == again, "seed {seed} differs:\n{}\n----\n{}", first.report(), again.report());
    }
}

#[test]
fn seeds_differ_and_reach_the_interesting_cases() {
    let mut seen = coldseek_sim::Totals::default();
    for seed in 2_000..2_050 {
        seen += run(seed, Options::default()).totals;
    }
    assert!(seen.crashes > 20 && seen.unknown_writes > 50 && seen.manifests > 200, "{seen:?}");
    assert!(seen.acknowledged > 300 && seen.reads > 500, "{seen:?}");
}
