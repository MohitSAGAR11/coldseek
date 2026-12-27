//! Settings from the environment, checked once at startup. See docs/CONTRACTS.md.

use std::{env, path::PathBuf, time::Duration};

use axum::http::HeaderValue;
use coldseek_core::keys::Namespace;

use crate::{
    auth::{AdminToken, MIN_TOKEN_BYTES},
    budget::MIN_READS_PER_MONTH,
    rate_limit::{Rate, Rates},
};

#[derive(Debug, thiserror::Error)]
#[error("{name}: {problem}")]
pub struct ConfigError {
    pub name: &'static str,
    pub problem: String,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    pub model_dir: PathBuf,
    pub dim: usize,
    pub cache_bytes: u64,
    /// `None` disables every write.
    pub admin_token: Option<AdminToken>,
    pub cors_origin: Option<HeaderValue>,
    /// The namespace of the demo. The MCP tool searches it, since its callers
    /// don't name one, and it is opened as soon as the server is ready.
    pub mcp_namespace: Namespace,
    pub limits: Limits,
}

/// Sized for 512 MB of memory and a tenth of a CPU.
#[derive(Debug, Clone)]
pub struct Limits {
    pub search_body_bytes: usize,
    pub write_body_bytes: usize,
    pub batch_items: usize,
    pub query_chars: usize,
    pub probes: usize,
    pub concurrent_searches: usize,
    pub concurrent_writes: usize,
    pub request_timeout: Duration,
    pub write_timeout: Duration,
    pub rates: Rates,
    /// What anonymous callers may make storage do. See `budget`.
    pub storage_reads_per_month: u64,
    /// How many callers the rate limiter remembers.
    pub tracked_clients: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            search_body_bytes: 16 << 10,
            write_body_bytes: 4 << 20,
            batch_items: 1000,
            query_chars: 512,
            probes: 128,
            concurrent_searches: 8,
            concurrent_writes: 2,
            request_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(60),
            rates: Rates {
                any: Rate { burst: 60, per_minute: 300 },
                search: Rate { burst: 20, per_minute: 30 },
                fresh: Rate { burst: 5, per_minute: 6 },
            },
            // Cloudflare R2 gives 10 million a month for free. The rest is for
            // writes, compaction and restarts that aren't caused by sleeping.
            storage_reads_per_month: 8_000_000,
            tracked_clients: 20_000,
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::parse(|name| env::var_os(name).map(|value| value.to_string_lossy().into_owned()))
    }

    /// Takes a lookup so that tests don't have to change the real environment.
    pub fn parse(get: impl Fn(&'static str) -> Option<String>) -> Result<Self, ConfigError> {
        // Hosting dashboards store an unset secret as an empty string.
        let get = |name| get(name).filter(|value| !value.trim().is_empty());
        let cache_mb: u64 = number(get, "COLDSEEK_CACHE_MB", 128)?;
        let namespace = get("COLDSEEK_NAMESPACE").unwrap_or_else(|| "arxiv".into());
        Ok(Self {
            port: number(get, "PORT", 8080)?,
            model_dir: get("COLDSEEK_MODEL_DIR").unwrap_or_else(|| "model".into()).into(),
            dim: number(get, "COLDSEEK_DIM", 256)?,
            cache_bytes: cache_mb.saturating_mul(1 << 20),
            admin_token: get("COLDSEEK_ADMIN_TOKEN").map(|token| admin_token(&token)).transpose()?,
            cors_origin: get("COLDSEEK_CORS_ORIGIN").map(|origin| cors_origin(&origin)).transpose()?,
            mcp_namespace: Namespace::new(&namespace).map_err(|e| invalid("COLDSEEK_NAMESPACE", e.to_string()))?,
            limits: Limits { storage_reads_per_month: storage_reads(get)?, ..Limits::default() },
        })
    }
}

fn invalid(name: &'static str, problem: impl Into<String>) -> ConfigError {
    ConfigError { name, problem: problem.into() }
}

fn number<T: std::str::FromStr>(
    get: impl Fn(&'static str) -> Option<String>,
    name: &'static str,
    default: T,
) -> Result<T, ConfigError> {
    get(name).map_or(Ok(default), |text| text.trim().parse().map_err(|_| invalid(name, "not a valid number")))
}

fn storage_reads(get: impl Fn(&'static str) -> Option<String>) -> Result<u64, ConfigError> {
    const NAME: &str = "COLDSEEK_STORAGE_READS_PER_MONTH";
    let reads = number(get, NAME, Limits::default().storage_reads_per_month)?;
    if reads < MIN_READS_PER_MONTH {
        return Err(invalid(NAME, format!("must be at least {MIN_READS_PER_MONTH}, or no search could ever run")));
    }
    Ok(reads)
}

/// The value itself stays out of the error, which ends up in the log.
fn admin_token(token: &str) -> Result<AdminToken, ConfigError> {
    AdminToken::new(token.trim())
        .ok_or_else(|| invalid("COLDSEEK_ADMIN_TOKEN", format!("must be at least {MIN_TOKEN_BYTES} bytes")))
}

/// Browsers compare origins byte for byte, so a trailing slash would silently
/// block the page. Better to refuse to start.
fn cors_origin(origin: &str) -> Result<HeaderValue, ConfigError> {
    let host = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://"));
    let looks_right = host.is_some_and(|host| !host.is_empty() && !host.contains(['/', '*', ',', ' ']));
    HeaderValue::from_str(origin)
        .ok()
        .filter(|_| looks_right)
        .ok_or_else(|| invalid("COLDSEEK_CORS_ORIGIN", "must look like https://example.com, with no path or slash"))
}
