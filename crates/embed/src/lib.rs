//! Text embedding with a static model, shared by the server and the bulk loader.
//! Both must use the same model, or queries and documents won't be comparable.

use std::path::Path;

use coldseek_core::{Error, Result, types::normalized};
use model2vec_rs::model::StaticModel;

const MODEL_FILES: [&str; 3] = ["config.json", "tokenizer.json", "model.safetensors"];

/// The text to embed for a document. The loader and the server's write path must
/// both use this, or the same paper would get two different vectors.
pub fn document_text(title: &str, text: &str) -> String {
    if title.is_empty() { text.to_owned() } else { format!("{title}\n{text}") }
}

pub struct Embedder {
    model: StaticModel,
    dim: usize,
}

impl Embedder {
    /// Loads a model directory from disk. Never downloads. Vectors longer than
    /// `dim` are truncated and normalized again, which Matryoshka models allow.
    pub fn load(dir: &Path, dim: usize) -> Result<Self> {
        for file in MODEL_FILES {
            if !dir.join(file).is_file() {
                return Err(Error::NotFound(format!("{file} in model directory {}", dir.display())));
            }
        }
        // Normalizing before truncation would be wasted work, so it is off here.
        let model = StaticModel::from_pretrained(dir, None, Some(false), None)
            .map_err(|e| Error::corrupt(format!("model in {}: {e:#}", dir.display())))?;
        if dim == 0 || dim > model.dim() {
            return Err(Error::invalid(format!("the model has {} dims, so {dim} is not possible", model.dim())));
        }
        Ok(Self { model, dim })
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Unit-length vectors, one per input. Fails if any text has no token the
    /// model knows, because such a text has no direction to search in.
    pub fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        // One text is the query path, where a thread pool would only add latency.
        let pooled = match texts {
            [text] => vec![self.model.encode_single(text)],
            _ => self.model.encode(texts),
        };
        pooled.iter().enumerate().map(|(i, vector)| self.finish(i, vector)).collect()
    }

    fn finish(&self, index: usize, vector: &[f32]) -> Result<Vec<f32>> {
        let head = vector.get(..self.dim).unwrap_or_default();
        normalized(head, self.dim).map_err(|_| Error::invalid(format!("text {index} has no words the model knows")))
    }
}
