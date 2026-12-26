//! Shared vocabulary for every Coldseek crate: documents, filters, errors, the
//! on-disk container format, object keys, the manifest and the service trait.
//!
//! Nothing here performs I/O against a real store. That keeps the contracts
//! cheap to test and lets the index crates be built without the storage crate.

pub mod blob;
pub mod container;
pub mod error;
pub mod filter;
pub mod keys;
pub mod manifest;
pub mod service;
pub mod types;
pub mod wal;

pub use blob::{BlobReader, MemBlobs};
pub use container::{BuiltFile, ContainerWriter, HotRegion};
pub use error::{Error, Result};
pub use filter::Filter;
pub use manifest::{FileRef, Manifest, SegmentMeta};
pub use types::{AttrValue, Attrs, Document, RowId, ScoredRow, WalOp};
