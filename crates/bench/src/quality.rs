//! `quality`: how often a search finds the one paper the query was taken from.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Result, ensure};
use coldseek_core::{
    keys::Namespace,
    service::{Mode, SearchRequest, SearchService},
};
use coldseek_engine::{Engine, EngineConfig};
use futures::{StreamExt, TryStreamExt, stream};
use serde::Serialize;

use crate::{
    corpus::{DocRow, read_rows},
    embed::ModelArgs,
    prepare::id_hash,
    report::{Origin, RESULTS_DIR, Report},
};

const K: usize = 10;
const CONCURRENT: usize = 8;
const WORDS: std::ops::RangeInclusive<usize> = 8..=40;

const BIAS: &str = "This query type favours keyword search. Each query is a sentence copied from the abstract it should \
                    find, so the exact words are always there to match. People rarely search that way, and these \
                    numbers don't show how well a mode handles a question in other words.";

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The documents that were loaded into the namespace.
    #[arg(long)]
    pub docs: PathBuf,
    #[arg(long)]
    pub namespace: String,
    #[arg(long, default_value_t = 1000)]
    pub queries: usize,
    #[command(flatten)]
    pub model: ModelArgs,
    #[arg(long, default_value = RESULTS_DIR)]
    pub out: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KnownItem {
    id: String,
    sentence: String,
}

#[derive(Debug, Serialize)]
struct Quality {
    mode: Mode,
    queries: usize,
    /// Mean of 1/rank, counting 0 when the paper isn't in the first ten.
    mrr_at_10: f64,
    hit_at_1: f64,
    hit_at_10: f64,
}

pub async fn run(args: &Args) -> Result<()> {
    let origin = Origin::capture()?;
    let ns = Namespace::new(&args.namespace)?;
    let docs = read_rows::<DocRow>(&args.docs)?;
    let items = choose(docs, args.queries)?;
    ensure!(!items.is_empty(), "no abstract has a usable sentence");
    let embedder = args.model.load()?;
    let vectors = embedder.encode(&items.iter().map(|i| i.sentence.clone()).collect::<Vec<_>>())?;
    let config = EngineConfig { dim: embedder.dim(), ..EngineConfig::default() };
    let engine = Engine::new(coldseek_storage::store_from_env()?, config);

    let mut results = Vec::new();
    for mode in [Mode::Vector, Mode::Text, Mode::Hybrid] {
        let quality = measure(&engine, &ns, mode, &items, &vectors).await?;
        eprintln!("{mode:?}: MRR@10 {:.4}, hit@10 {:.4}", quality.mrr_at_10, quality.hit_at_10);
        results.push(quality);
    }
    let stats = engine.stats(&ns).await?;
    let parameters = serde_json::json!({
        "documents": stats.documents,
        "dim": stats.dim,
        "queries": items.len(),
        "query_source": "One sentence of 8 to 40 words from the abstract of an indexed paper. Papers and sentences are \
                         picked by hashing the paper id.",
        "k": K,
    });
    eprintln!("{BIAS}");
    Report::new(origin, "quality", parameters, vec![BIAS.into()], results).write(&args.out)?;
    Ok(())
}

/// Picks papers by a hash other than the sampling one, so the choice doesn't
/// follow from how the sample was drawn.
fn choose(docs: impl Iterator<Item = Result<DocRow>>, count: usize) -> Result<Vec<KnownItem>> {
    let mut chosen: BTreeMap<u128, KnownItem> = BTreeMap::new();
    for doc in docs {
        let doc = doc?;
        let hash = id_hash(&format!("quality:{}", doc.id));
        let full = chosen.len() >= count;
        if full && chosen.last_key_value().is_none_or(|(worst, _)| hash > *worst) {
            continue;
        }
        let sentences = sentences(&doc.text);
        if sentences.is_empty() {
            continue;
        }
        let sentence = sentences[(hash % sentences.len() as u128) as usize].to_string();
        chosen.insert(hash, KnownItem { id: doc.id, sentence });
        if full {
            chosen.pop_last();
        }
    }
    Ok(chosen.into_values().collect())
}

/// Splits where a full stop, question or exclamation mark is followed by a
/// capital letter, unless the word before it looks like an abbreviation.
fn sentences(text: &str) -> Vec<&str> {
    let words: Vec<&str> = text.split(' ').collect();
    let mut out = Vec::new();
    let (mut start, mut first_word, mut at) = (0, 0, 0);
    for (i, word) in words.iter().enumerate() {
        let end = at + word.len();
        let next_is_capital = words.get(i + 1).is_none_or(|w| w.starts_with(char::is_uppercase));
        if ends_sentence(word) && next_is_capital {
            if WORDS.contains(&(i + 1 - first_word)) {
                out.push(&text[start..end]);
            }
            (start, first_word) = (end + 1, i + 1);
        }
        at = end + 1;
    }
    out
}

/// "al.", "Fig.", "e.g." and initials don't end a sentence.
fn ends_sentence(word: &str) -> bool {
    match word.strip_suffix('.') {
        Some(stem) => stem.chars().count() > 3 && !stem.contains('.'),
        None => word.ends_with(['?', '!']),
    }
}

async fn measure(
    service: &dyn SearchService,
    ns: &Namespace,
    mode: Mode,
    items: &[KnownItem],
    vectors: &[Vec<f32>],
) -> Result<Quality> {
    let rank = |i: usize| async move {
        let request = SearchRequest {
            mode,
            text: items[i].sentence.clone(),
            vector: Some(vectors[i].clone()),
            k: K,
            filter: None,
            probes: None,
            fresh: false,
        };
        let hits = service.search(ns, request).await?.hits;
        anyhow::Ok(hits.iter().take(K).position(|h| h.id == items[i].id).map(|p| p + 1))
    };
    let ranks: Vec<Option<usize>> =
        stream::iter(0..items.len()).map(rank).buffer_unordered(CONCURRENT).try_collect().await?;
    Ok(score(mode, &ranks))
}

fn score(mode: Mode, ranks: &[Option<usize>]) -> Quality {
    let found = || ranks.iter().flatten();
    let share = |sum: f64| sum / ranks.len().max(1) as f64;
    Quality {
        mode,
        queries: ranks.len(),
        mrr_at_10: share(found().fold(0.0, |sum, r| sum + 1.0 / *r as f64)),
        hit_at_1: share(found().filter(|r| **r == 1).count() as f64),
        hit_at_10: share(found().count() as f64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeEngine;

    fn rows(engine: &FakeEngine) -> Vec<DocRow> {
        let row = |d: &coldseek_core::Document| DocRow {
            id: d.id.clone(),
            title: d.title.clone(),
            text: d.text.clone(),
            attrs: d.attrs.clone(),
        };
        engine.docs.iter().map(row).collect()
    }

    #[test]
    fn scores_match_a_worked_example() {
        let q = score(Mode::Text, &[Some(1), Some(4), None, Some(2)]);
        assert_eq!((q.mrr_at_10, q.hit_at_1, q.hit_at_10), ((1.0 + 0.25 + 0.5) / 4.0, 0.25, 0.75));
        assert_eq!(score(Mode::Text, &[]).mrr_at_10, 0.0);
        // `sum` of no floats is -0.0, which looks wrong in a report.
        assert!(score(Mode::Text, &[None]).mrr_at_10.is_sign_positive());
    }

    #[test]
    fn sentences_are_split_at_real_ends_only() {
        let text = "We extend the method of Smith et al. to graphs with $n > 3$ vertices, e.g. trees and cycles. \
                    Too short. Does the bound in Eq. 3 still hold for every connected graph we tried? \
                    The last sentence of an abstract counts as well, of course.";
        assert_eq!(
            sentences(text),
            [
                "We extend the method of Smith et al. to graphs with $n > 3$ vertices, e.g. trees and cycles.",
                "Does the bound in Eq. 3 still hold for every connected graph we tried?",
                "The last sentence of an abstract counts as well, of course.",
            ]
        );
        assert!(sentences("").is_empty());
    }

    #[test]
    fn sentences_with_accents_and_no_final_stop_are_safe() {
        let text = "Théorème de Poincaré généralisé à des variétés élémentaires très générales. Fin sans point final é";
        assert_eq!(sentences(text).len(), 1);
    }

    #[test]
    fn the_choice_is_repeatable_and_does_not_depend_on_order() {
        let docs = rows(&FakeEngine::new(300));
        let forward = choose(docs.iter().cloned().map(Ok), 40).unwrap();
        let backward = choose(docs.iter().rev().cloned().map(Ok), 40).unwrap();
        assert_eq!(forward.len(), 40);
        assert_eq!(forward, backward);
        assert_eq!(choose(docs.into_iter().map(Ok), 1000).unwrap().len(), 300);
    }

    #[tokio::test]
    async fn known_items_are_looked_up_in_the_requested_mode() {
        let engine = FakeEngine::new(100);
        let ns = Namespace::new("test").unwrap();
        let item =
            |i: usize| KnownItem { id: format!("d{i}"), sentence: format!("about subject number{i} and nothing") };
        let (items, vectors) = ([item(7), item(60)], [vec![1.0; 8], vec![1.0; 8]]);

        let text = measure(&engine, &ns, Mode::Text, &items, &vectors).await.unwrap();
        assert_eq!((text.mrr_at_10, text.hit_at_10, text.queries), (1.0, 1.0, 2));

        // Both vectors are the same, so at most one paper can rank first.
        let vector = measure(&engine, &ns, Mode::Vector, &items, &vectors).await.unwrap();
        assert!(vector.hit_at_1 <= 0.5);
    }
}
