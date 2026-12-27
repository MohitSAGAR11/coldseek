//! Building, uploading and opening one immutable segment.

use std::sync::Arc;

use coldseek_core::{BlobReader, BuiltFile, Document, Error, FileRef, Result, SegmentMeta, keys::Namespace};
use coldseek_text::{FilterIndex, TextIndex};
use coldseek_vector::{BuildParams, Matrix, VectorIndex};
use object_store::ObjectStore;

use crate::{docstore::DocIndex, objects, raw};

pub struct OpenSegment {
    pub vectors: VectorIndex,
    pub text: TextIndex,
    pub filters: FilterIndex,
    pub docs: DocIndex,
}

impl OpenSegment {
    /// One round trip: the hot region of all four files, concurrently.
    pub async fn open(reader: &dyn BlobReader, meta: &SegmentMeta) -> Result<Self> {
        let (vectors, text, filters, docs) = futures::try_join!(
            VectorIndex::open(reader, &meta.vectors),
            TextIndex::open(reader, &meta.text),
            FilterIndex::open(reader, &meta.filters),
            DocIndex::open(reader, &meta.docs),
        )?;
        if docs.rows() != meta.rows {
            return Err(Error::corrupt(format!("segment {}: row count disagrees with manifest", meta.id)));
        }
        Ok(Self { vectors, text, filters, docs })
    }

    pub fn memory_bytes(&self) -> usize {
        self.vectors.memory_bytes() + self.text.memory_bytes() + self.filters.memory_bytes() + self.docs.memory_bytes()
    }
}

pub struct BuiltSegment {
    rows: u32,
    vectors: BuiltFile,
    text: BuiltFile,
    filters: BuiltFile,
    docs: BuiltFile,
    raw: Option<BuiltFile>,
}

/// CPU-bound: call it from a blocking thread. Vectors are moved out of the
/// documents as they are copied, so a large load never holds two copies.
pub fn build(mut docs: Vec<Document>, dim: usize, keep_raw: bool) -> Result<BuiltSegment> {
    let rows = u32::try_from(docs.len()).map_err(|_| Error::invalid("too many documents for one segment"))?;
    let mut matrix = Matrix { dim, data: Vec::with_capacity(docs.len() * dim) };
    for d in &mut docs {
        let v = std::mem::take(&mut d.vector);
        if v.len() != dim {
            return Err(Error::invalid(format!("document {} has {} dims, expected {dim}", d.id, v.len())));
        }
        matrix.data.extend_from_slice(&v);
    }
    let built = coldseek_vector::build(&matrix, &BuildParams::default())?;
    let raw = keep_raw.then(|| raw::build(&matrix, &built.order));
    drop(matrix);

    let ordered: Vec<&Document> = built.order.iter().map(|&i| &docs[i as usize]).collect();
    let pairs: Vec<(&str, &str)> = ordered.iter().map(|d| (d.title.as_str(), d.text.as_str())).collect();
    let text = coldseek_text::build_text(&pairs)?;
    let attrs: Vec<_> = ordered.iter().map(|d| d.attrs.clone()).collect();
    let filters = coldseek_text::build_filters(&attrs)?;
    drop(attrs);
    let docs = crate::docstore::build(ordered.iter().copied())?;
    Ok(BuiltSegment { rows, vectors: built.file, text, filters, docs, raw })
}

/// Uploads every file under `id`, which must be fresh and random. Nothing can see
/// the segment until a manifest names it.
///
/// Records each key in `uploaded` before storing it, and returns only when no
/// upload is running any more, so after a failure the caller can delete them all.
pub async fn upload(
    store: &Arc<dyn ObjectStore>,
    ns: &Namespace,
    id: u128,
    built: BuiltSegment,
    uploaded: &mut Vec<String>,
) -> Result<SegmentMeta> {
    let id = format!("{id:032x}");
    let mut put = |name: &str, file: BuiltFile| {
        let key = ns.segment_file(&id, name);
        uploaded.push(key.clone());
        async move {
            let meta = FileRef { key: key.clone(), len: file.bytes.len() as u64, hot_len: file.hot_len };
            objects::put(store, &key, file.bytes).await.map(|()| meta)
        }
    };
    let raw = futures::future::OptionFuture::from(built.raw.map(|f| put("raw", f)));
    let (vectors, text, filters, docs, raw) = futures::join!(
        put("vectors", built.vectors),
        put("text", built.text),
        put("filters", built.filters),
        put("docs", built.docs),
        raw,
    );
    let (vectors, text, filters, docs, raw) = (vectors?, text?, filters?, docs?, raw.transpose()?);
    Ok(SegmentMeta { id, rows: built.rows, vectors, text, filters, docs, raw, tombstones: None })
}

/// Every object a segment owns.
pub fn keys(meta: &SegmentMeta) -> Vec<String> {
    [
        Some(&meta.vectors),
        Some(&meta.text),
        Some(&meta.filters),
        Some(&meta.docs),
        meta.raw.as_ref(),
        meta.tombstones.as_ref(),
    ]
    .into_iter()
    .flatten()
    .map(|f| f.key.clone())
    .collect()
}
