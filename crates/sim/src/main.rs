//! `coldseek-sim --start S --seeds N [--threads T] [--clients-only] [--keep-going]`
//!
//! Exits with 1 if any seed fails, after printing its trace.

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use coldseek_sim::{Options, Totals, run};

const USAGE: &str = "usage: coldseek-sim --start S --seeds N [--threads T] [--clients-only] [--keep-going] [--trace]";

struct Args {
    start: u64,
    seeds: u64,
    threads: usize,
    options: Options,
    /// Report every failing seed, not just the first, and only by its reason.
    keep_going: bool,
    /// Print the trace even if the seed passes.
    trace: bool,
}

fn parse() -> Result<Args, String> {
    let mut args =
        Args { start: 0, seeds: 1, threads: 1, options: Options::default(), keep_going: false, trace: false };
    let mut words = std::env::args().skip(1);
    while let Some(word) = words.next() {
        let mut number = || {
            let value = words.next().ok_or_else(|| format!("{word} needs a number"))?;
            value.parse::<u64>().map_err(|e| format!("{word} {value}: {e}"))
        };
        match word.as_str() {
            "--start" => args.start = number()?,
            "--seeds" => args.seeds = number()?,
            "--threads" => args.threads = number()?.clamp(1, 64) as usize,
            "--clients-only" => args.options.clients_only = true,
            "--keep-going" => args.keep_going = true,
            "--trace" => args.trace = true,
            _ => return Err(format!("unknown argument {word}")),
        }
    }
    Ok(args)
}

#[derive(Default)]
struct Shared {
    next: AtomicU64,
    stop: AtomicBool,
    result: Mutex<(Totals, u64, Vec<u64>, Duration)>,
}

fn work(args: &Args, shared: &Shared) {
    while !shared.stop.load(SeqCst) {
        let offset = shared.next.fetch_add(1, SeqCst);
        if offset >= args.seeds {
            return;
        }
        let started = Instant::now();
        let outcome = run(args.start + offset, args.options);
        let took = started.elapsed();
        let mut result = shared.result.lock().unwrap_or_else(PoisonError::into_inner);
        result.1 += 1;
        result.3 = result.3.max(took);
        if !outcome.passed() {
            result.2.push(outcome.seed);
            if args.keep_going {
                let reason = outcome.problems.first().map_or("the checker gave up", String::as_str);
                println!("seed {}: {}", outcome.seed, reason.lines().next().unwrap_or_default());
            } else {
                println!("{}", outcome.report());
                shared.stop.store(true, SeqCst);
            }
        } else if args.trace {
            println!("{}", outcome.history.trace(None));
        }
        result.0 += outcome.totals;
    }
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(args) => args,
        Err(why) => {
            eprintln!("{why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let (shared, started) = (Shared::default(), Instant::now());
    std::thread::scope(|s| (0..args.threads).for_each(|_| drop(s.spawn(|| work(&args, &shared)))));
    let elapsed = started.elapsed().as_secs_f64();
    let (totals, done, failed, slowest) = shared.result.into_inner().unwrap_or_else(PoisonError::into_inner);
    println!(
        "{done} seeds from {}, {} failed, {elapsed:.1} s, {:.0} seeds/s, slowest {} ms",
        args.start,
        failed.len(),
        done as f64 / elapsed,
        slowest.as_millis()
    );
    println!("{totals:?}");
    if failed.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(1) }
}
