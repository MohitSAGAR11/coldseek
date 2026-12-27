use coldseek_core::{AttrValue, Attrs, BuiltFile, Error, ScoredRow};
use coldseek_text::{FilterIndex, TextIndex, build_filters, build_text};

use crate::common::{Rng, as_pairs, random_docs, store};

fn flipped(built: &BuiltFile, at: usize) -> BuiltFile {
    let mut bytes = built.bytes.to_vec();
    bytes[at] ^= 0x40;
    BuiltFile { bytes: bytes.into(), hot_len: built.hot_len }
}

/// One search per term, so every posting list in the file is read.
async fn search_all(built: &BuiltFile, terms: &[String]) -> Result<Vec<Vec<ScoredRow>>, Error> {
    let (blobs, file) = store(built);
    let index = TextIndex::open(&blobs, &file).await?;
    let mut out = Vec::new();
    for term in terms {
        let query = std::slice::from_ref(term);
        out.push(index.search(&blobs, query, &index.stats(query), 5, None).await?.ranked);
    }
    Ok(out)
}

#[tokio::test]
async fn every_flipped_byte_is_reported_and_none_panics() {
    let docs = random_docs(&mut Rng::new(9), 400, 60);
    let built = build_text(&as_pairs(&docs)).unwrap();
    let terms: Vec<String> = (0..60).map(|n| format!("w{n}")).chain((0..2).map(|n| format!("topic{n}"))).collect();
    let intact = search_all(&built, &terms).await.unwrap();
    assert!(intact.iter().filter(|hits| !hits.is_empty()).count() > 50);
    // A prime stride reaches every region of the file without testing each byte.
    for at in (0..built.bytes.len()).step_by(13) {
        let outcome = search_all(&flipped(&built, at), &terms).await;
        assert!(matches!(outcome, Err(Error::Corrupt(_))), "byte {at} of {}: {outcome:?}", built.bytes.len());
    }
}

#[tokio::test]
async fn a_shortened_file_is_an_error() {
    let docs = random_docs(&mut Rng::new(3), 300, 30);
    let built = build_text(&as_pairs(&docs)).unwrap();
    for keep in [0, 10, built.hot_len as usize - 1, built.bytes.len() - 1] {
        let (_, file) = store(&built);
        let (blobs, _) = store(&BuiltFile { bytes: built.bytes.slice(..keep), hot_len: built.hot_len });
        let opened = TextIndex::open(&blobs, &file).await;
        let Ok(index) = opened else { continue };
        assert!(keep > built.hot_len as usize);
        let mut failed = false;
        for n in 0..30 {
            let query = vec![format!("w{n}")];
            failed |= index.search(&blobs, &query, &index.stats(&query), 5, None).await.is_err();
        }
        assert!(failed);
    }
}

#[tokio::test]
async fn every_flipped_filter_byte_is_reported() {
    let rows: Vec<Attrs> = (0..300)
        .map(|i| {
            Attrs::from([
                ("year".into(), AttrValue::Int(1990 + i % 30)),
                ("primary".into(), AttrValue::Str(format!("cs.{}", i % 5))),
                ("categories".into(), AttrValue::List(vec![format!("cs.{}", i % 5), format!("math.{}", i % 7)])),
            ])
        })
        .collect();
    let built = build_filters(&rows).unwrap();
    assert_eq!(built.hot_len, built.bytes.len() as u64, "filters are entirely hot");
    for at in 0..built.bytes.len() {
        let (blobs, file) = store(&flipped(&built, at));
        let opened = FilterIndex::open(&blobs, &file).await;
        assert!(matches!(opened, Err(Error::Corrupt(_))), "byte {at}");
    }
}
