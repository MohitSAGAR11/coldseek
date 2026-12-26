//! One error type for the whole engine, split by what the caller can do about it.

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The caller sent something unusable. Maps to HTTP 400.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// The namespace or object does not exist. Maps to HTTP 404.
    #[error("not found: {0}")]
    NotFound(String),

    /// Another writer changed the object first. Reload and retry.
    #[error("conflict: {0}")]
    Conflict(String),

    /// Stored bytes failed a checksum or structural check. Never retry blindly.
    #[error("corrupt data: {0}")]
    Corrupt(String),

    /// A write's outcome could not be determined. It may or may not be durable,
    /// so it must never be reported to the client as a success.
    #[error("write outcome unknown: {0}")]
    Uncertain(String),

    /// The object store failed.
    #[error("storage error: {0}")]
    Storage(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    pub fn storage(e: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Storage(Box::new(e))
    }
    pub fn corrupt(msg: impl Into<String>) -> Self {
        Self::Corrupt(msg.into())
    }
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidInput(msg.into())
    }
}
