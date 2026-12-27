//! The documents clients write, and what a reply says about them.

use std::collections::BTreeMap;

use coldseek_core::{
    AttrValue, Attrs, Document, Filter,
    service::{Mode, SearchHit, SearchRequest},
};
use coldseek_engine::StoredDoc;
use rand::{Rng, SeedableRng, rngs::StdRng};

use crate::{
    history::{Key, Source, Version},
    plan::DIM,
};

/// More than there are documents and clusters, so searches are exhaustive.
const EVERYTHING: usize = 100;

pub fn id(key: Key) -> String {
    format!("d{key}")
}

/// Everything in it depends on the version, so a mixture of two shows.
pub fn document(key: Key, version: Version) -> Document {
    Document {
        id: id(key),
        vector: vector(u64::from(version)),
        title: format!("unique{key}"),
        text: format!("shared v{version}"),
        attrs: Attrs::from([
            ("version".into(), AttrValue::Int(i64::from(version))),
            ("half".into(), AttrValue::Str(half(key).into())),
        ]),
    }
}

fn half(key: Key) -> &'static str {
    if key % 2 == 0 { "even" } else { "odd" }
}

fn vector(seed: u64) -> Vec<f32> {
    let mut rng = StdRng::seed_from_u64(seed);
    (0..DIM).map(|_| rng.random_range(-1.0..1.0)).collect()
}

/// The version an operation in the log wrote, for traces.
pub fn version_of(d: &Document) -> &str {
    d.text.rsplit(' ').next().unwrap_or_default()
}

/// A search that has to find every document among `keys`.
pub fn request(how: Source, keys: &[Key], seed: u64, fresh: bool) -> SearchRequest {
    let (mode, text) = match how {
        Source::Word => (Mode::Text, format!("unique{}", keys[0])),
        Source::Vector | Source::Filtered => (Mode::Vector, String::new()),
        Source::Hybrid => (Mode::Hybrid, "shared".into()),
        Source::Text | Source::Get => (Mode::Text, "shared".into()),
    };
    let filter = (how == Source::Filtered)
        .then(|| Filter::Eq { attr: "half".into(), value: AttrValue::Str(half(keys[0]).into()) });
    let vector = (mode != Mode::Text).then(|| vector(seed));
    SearchRequest { mode, text, vector, k: EVERYTHING, filter, probes: Some(EVERYTHING), fresh }
}

/// Which keys a search of this kind reports on.
pub fn scope(how: Source, keys: Key, choice: Key) -> Vec<Key> {
    match how {
        Source::Get | Source::Word => vec![choice],
        Source::Filtered => (0..keys).filter(|k| k % 2 == choice % 2).collect(),
        Source::Text | Source::Vector | Source::Hybrid => (0..keys).collect(),
    }
}

/// Checks that every hit is one intact document that belongs in this result.
pub fn found(keys: &[Key], hits: Vec<SearchHit>) -> Result<BTreeMap<Key, Version>, String> {
    let mut all = BTreeMap::new();
    for h in hits {
        let doc = StoredDoc { id: h.id, title: h.title, text: h.text, attrs: h.attrs };
        let (key, version) = intact(&doc)?;
        if !keys.contains(&key) {
            return Err(format!("a search for {keys:?} returned {}", doc.id));
        }
        if all.insert(key, version).is_some() {
            return Err(format!("a search returned {} twice", doc.id));
        }
    }
    Ok(all)
}

pub fn intact(doc: &StoredDoc) -> Result<(Key, Version), String> {
    let parsed = || Some((doc.id.strip_prefix('d')?.parse().ok()?, doc.text.strip_prefix("shared v")?.parse().ok()?));
    let (key, version) = parsed().ok_or_else(|| format!("nobody wrote this document: {doc:?}"))?;
    let want = document(key, version);
    if (&want.id, &want.title, &want.attrs) != (&doc.id, &doc.title, &doc.attrs) {
        return Err(format!("this document mixes several versions: {doc:?}"));
    }
    Ok((key, version))
}
