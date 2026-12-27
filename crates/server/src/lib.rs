//! The HTTP and MCP front of Coldseek. Everything a stranger can send passes
//! through here, so this crate owns the limits: sizes, rates, concurrency, time.

pub mod auth;
pub mod budget;
pub mod client_ip;
pub mod config;
pub mod error;
pub mod extract;
pub mod mcp;
pub mod meter;
pub mod metrics;
pub mod rate_limit;
pub mod router;
pub mod search;
pub mod serve;
pub mod startup;
pub mod state;
pub mod telemetry;
pub mod traffic;
pub mod writes;

pub use config::{Config, Limits};
pub use router::router;
pub use state::{AppState, Backend, TextEmbedder};
