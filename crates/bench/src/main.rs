//! Prepares the arXiv data for Coldseek and measures the result.
//!
//! Every measurement ends up as a JSON file in `bench/results`, together with
//! the machine, the time, the commit and all parameters.

mod api;
mod compare;
mod corpus;
mod embed;
mod filters;
mod judged;
mod latency;
mod load;
mod prepare;
mod publish;
mod quality;
mod recall;
mod report;
mod stats;
#[cfg(test)]
mod testing;
mod truth;
mod vecfile;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "coldseek-bench", version, about = "Loads arXiv papers into Coldseek and measures it")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Pick a sample of papers and held-out queries from the arXiv snapshot
    Prepare(prepare::Args),
    /// Compute embeddings for papers or queries
    Embed(embed::Args),
    /// Build a namespace in the store named by the environment
    Load(load::Args),
    /// Copy a finished namespace from this machine to the store named by the environment
    Publish(publish::Args),
    /// Compare vector search with exact search
    Recall(recall::Args),
    /// Time queries against a running server
    Latency(latency::Args),
    /// Search for papers by a sentence from their abstract
    Quality(quality::Args),
    /// Search collections with relevance judgements, in the BEIR layout
    Judged(judged::Args),
    /// Run the same queries in Qdrant and pgvector, using Docker
    Compare(compare::Args),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Prepare(args) => prepare::run(&args),
        Command::Embed(args) => embed::run(&args),
        Command::Load(args) => load::run(&args).await,
        Command::Publish(args) => publish::run(&args).await,
        Command::Recall(args) => recall::run(&args).await,
        Command::Latency(args) => latency::run(&args).await,
        Command::Quality(args) => quality::run(&args).await,
        Command::Judged(args) => judged::run(&args).await,
        Command::Compare(args) => compare::run(&args).await,
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    #[test]
    fn the_command_line_is_consistent() {
        super::Cli::command().debug_assert();
    }
}
