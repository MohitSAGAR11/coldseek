//! Text embedding with a static model, shared by the server and the bulk loader.
//! Both must use the same model, or queries and documents won't be comparable.

use std::path::Path;

use coldseek_core::Result;

pub struct Embedder {}

impl Embedder {
    /// Loads a model directory from disk. Never downloads. Vectors longer than
    /// `dim` are truncated and normalized again, which Matryoshka models allow.
    pub fn load(_dir: &Path, _dim: usize) -> Result<Self> {
        todo!("worker 4")
    }
    pub fn dim(&self) -> usize {
        todo!("worker 4")
    }
    /// Unit-length vectors, one per input.
    pub fn encode(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>> {
        todo!("worker 4")
    }
}
