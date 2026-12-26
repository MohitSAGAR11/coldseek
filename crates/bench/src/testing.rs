//! A small in-memory search service, so measurements can be tested without the
//! engine they will measure.

use async_trait::async_trait;
use coldseek_core::{
    AttrValue, Attrs, Document, Filter, Result, ScoredRow,
    keys::Namespace,
    service::{
        Mode, NamespaceStats, QueryTrace, SearchHit, SearchRequest, SearchResponse, SearchService, StorageRead,
        WriteAck,
    },
};
use coldseek_vector::Matrix;
use rand::{Rng, SeedableRng, rngs::StdRng};
use roaring::RoaringBitmap;

use crate::truth::tests::reference;

pub struct FakeEngine {
    pub docs: Vec<Document>,
}

impl FakeEngine {
    pub fn new(count: usize) -> Self {
        let mut rng = StdRng::seed_from_u64(1);
        let doc = |i: usize| Document {
            id: format!("d{i}"),
            vector: (0..8).map(|_| rng.random_range(-1.0..1.0)).collect(),
            title: format!("Paper {i}"),
            text: format!("This paper is about subject number{i} and nothing else. It has two sentences in total."),
            attrs: Attrs::from([("year".into(), AttrValue::Int(2000 + i as i64 % 5))]),
        };
        Self { docs: (0..count).map(doc).map(|d| d.validated(8).unwrap()).collect() }
    }

    pub fn matrix(&self) -> Matrix {
        Matrix { dim: 8, data: self.docs.iter().flat_map(|d| d.vector.clone()).collect() }
    }

    pub fn rows_matching(&self, filter: &Filter) -> RoaringBitmap {
        (0..self.docs.len() as u32).filter(|r| filter.matches(&self.docs[*r as usize].attrs)).collect()
    }

    /// Documents ranked by how many words they share with the query.
    fn by_words(&self, text: &str) -> Vec<ScoredRow> {
        let shared = |d: &Document| text.split(' ').filter(|w| d.text.split(' ').any(|t| t == *w)).count();
        let mut rows: Vec<ScoredRow> = (0u32..)
            .zip(&self.docs)
            .map(|(row, d)| ScoredRow { row, score: shared(d) as f32 })
            .filter(|r| r.score > 0.0)
            .collect();
        rows.sort_by(ScoredRow::best_first);
        rows
    }
}

#[async_trait]
impl SearchService for FakeEngine {
    async fn upsert(&self, _: &Namespace, _: Vec<Document>) -> Result<WriteAck> {
        Ok(WriteAck { seq: 0 })
    }
    async fn delete(&self, _: &Namespace, _: Vec<String>) -> Result<WriteAck> {
        Ok(WriteAck { seq: 0 })
    }
    /// Vector search looks at the first `probes` documents only.
    async fn search(&self, _: &Namespace, req: SearchRequest) -> Result<SearchResponse> {
        let scan = req.probes.unwrap_or(usize::MAX).min(self.docs.len());
        let mut rows = match (&req.mode, &req.vector) {
            (Mode::Vector, Some(v)) => {
                let allow: RoaringBitmap = (0..scan as u32)
                    .filter(|r| req.filter.as_ref().is_none_or(|f| self.rows_matching(f).contains(*r)))
                    .collect();
                reference(&self.matrix(), v, req.k, Some(&allow))
            }
            _ => self.by_words(&req.text),
        };
        rows.truncate(req.k);
        let hit = |r: &ScoredRow| {
            let d = &self.docs[r.row as usize];
            SearchHit {
                id: d.id.clone(),
                score: r.score,
                title: d.title.clone(),
                text: d.text.clone(),
                attrs: d.attrs.clone(),
                vector_rank: None,
                text_rank: None,
            }
        };
        let read = StorageRead {
            trip: 1,
            stage: "codes".into(),
            key: "ns/test/vectors".into(),
            requests: 2,
            bytes: 4096,
            cache_hits: 0,
            start_us: 0,
            took_us: 900,
        };
        let (round_trips, bytes_fetched, reads) = if req.fresh { (1, 4096, vec![read]) } else { (0, 0, vec![]) };
        let trace = QueryTrace {
            total_us: 1000,
            round_trips,
            bytes_fetched,
            reads,
            vectors_scanned: scan as u64,
            wal_docs_scanned: 0,
        };
        Ok(SearchResponse { hits: rows.iter().map(hit).collect(), trace })
    }
    async fn stats(&self, ns: &Namespace) -> Result<NamespaceStats> {
        let documents = self.docs.len() as u64;
        Ok(NamespaceStats { namespace: ns.as_str().into(), documents, segments: 1, wal_entries: 0, epoch: 1, dim: 8 })
    }
    async fn drop_cache(&self) {}
}
