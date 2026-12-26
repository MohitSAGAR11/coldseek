//! Documents and the operations that change them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// Position of a document inside one segment. Rows are ordered by vector
/// cluster, and every file in a segment uses the same numbering.
pub type RowId = u32;

pub const MAX_ID_BYTES: usize = 256;
pub const MAX_TITLE_BYTES: usize = 4 * 1024;
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_ATTRS: usize = 32;

/// A filterable value. Untagged so the JSON API reads naturally:
/// `{"year": 2024, "categories": ["cs.DB", "cs.IR"]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AttrValue {
    Int(i64),
    Str(String),
    List(Vec<String>),
}

pub type Attrs = BTreeMap<String, AttrValue>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub id: String,
    /// Unit length. Similarity is therefore a plain dot product everywhere.
    pub vector: Vec<f32>,
    pub title: String,
    pub text: String,
    #[serde(default)]
    pub attrs: Attrs,
}

impl Document {
    /// Checks size limits and normalizes the vector. Run once, at the boundary.
    pub fn validated(self, dim: usize) -> Result<Self> {
        if self.id.is_empty() || self.id.len() > MAX_ID_BYTES {
            return Err(Error::invalid(format!("id must be 1..={MAX_ID_BYTES} bytes")));
        }
        if self.title.len() > MAX_TITLE_BYTES || self.text.len() > MAX_TEXT_BYTES {
            return Err(Error::invalid(format!("document {} is too large", self.id)));
        }
        if self.attrs.len() > MAX_ATTRS {
            return Err(Error::invalid(format!("more than {MAX_ATTRS} attributes")));
        }
        let vector = normalized(&self.vector, dim)?;
        Ok(Self { vector, ..self })
    }
}

/// Returns a unit-length copy, rejecting wrong dimensions, NaN, infinity and zero.
pub fn normalized(v: &[f32], dim: usize) -> Result<Vec<f32>> {
    if v.len() != dim {
        return Err(Error::invalid(format!("vector has {} dims, expected {dim}", v.len())));
    }
    let norm = v.iter().map(|x| f64::from(*x) * f64::from(*x)).sum::<f64>().sqrt();
    if !norm.is_finite() || norm < 1e-12 {
        return Err(Error::invalid("vector must be finite and non-zero"));
    }
    Ok(v.iter().map(|x| (f64::from(*x) / norm) as f32).collect())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WalOp {
    Upsert(Document),
    Delete(String),
}

impl WalOp {
    pub fn id(&self) -> &str {
        match self {
            Self::Upsert(d) => &d.id,
            Self::Delete(id) => id,
        }
    }
}

/// Higher is always better, for vectors, BM25 and fused scores alike.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoredRow {
    pub row: RowId,
    pub score: f32,
}

impl ScoredRow {
    /// Best first, ties on ascending row, so results never shuffle between runs.
    pub fn best_first(a: &Self, b: &Self) -> std::cmp::Ordering {
        b.score.total_cmp(&a.score).then(a.row.cmp(&b.row))
    }
}
