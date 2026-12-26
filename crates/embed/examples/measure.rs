//! Prints load time, resident memory (Linux only) and query encode time.
//!
//! `cargo run --release -p coldseek-embed --example measure -- ./model 256`

use std::{env, error::Error, fs, hint::black_box, path::Path, time::Instant};

use coldseek_embed::Embedder;

const ROUNDS: usize = 20_000;
const QUERY: &str = "approximate nearest neighbour search over object storage";

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let dir = args.next().unwrap_or_else(|| "model".into());
    let dim = args.next().map_or(Ok(256), |dim| dim.parse())?;

    println!("resident before: {}", resident());
    let started = Instant::now();
    let embedder = Embedder::load(Path::new(&dir), dim)?;
    println!("load: {:?}", started.elapsed());
    println!("resident after load: {}", resident());

    let query = [QUERY.to_owned()];
    let started = Instant::now();
    black_box(embedder.encode(&query)?);
    println!("first query: {:?}", started.elapsed());

    let mut times = Vec::with_capacity(ROUNDS);
    for _ in 0..ROUNDS {
        let started = Instant::now();
        black_box(embedder.encode(black_box(&query))?);
        times.push(started.elapsed());
    }
    times.sort_unstable();
    println!(
        "query of {} words: p50 {:?}, p99 {:?}",
        QUERY.split(' ').count(),
        times[ROUNDS / 2],
        times[ROUNDS * 99 / 100]
    );
    println!("resident after queries: {}", resident());
    Ok(())
}

fn resident() -> String {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"));
    line.map_or_else(|| "unknown on this system".into(), |rss| rss.trim().to_owned())
}
