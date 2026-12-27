//! Opens the object store named by the environment. See docs/CONTRACTS.md.

use std::sync::Arc;
use std::time::Duration;

use coldseek_core::{Error, Result};
use object_store::{
    ClientOptions, ObjectStore, RetryConfig, aws::AmazonS3Builder, local::LocalFileSystem, memory::InMemory,
};
use tokio::sync::Mutex;

use crate::conditional::{Conditional, ConditionalStore};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Covers a whole request, so it has to allow for uploading a large part over a
/// home connection. The log and the manifest apply shorter limits of their own.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RETRIES: usize = 4;

/// `COLDSEEK_STORE` is `s3`, `memory` or `local:<path>`.
///
/// Conditional writes to S3 are never retried inside the client, because that
/// would hide unknown outcomes. Callers must handle their failures, as
/// `WalWriter` and `ManifestStore` do. Everything else is retried.
///
/// `local:` supports a single process at a time.
pub fn store_from_env() -> Result<Arc<dyn ObjectStore>> {
    store_from(|name| std::env::var(name).ok())
}

fn store_from(var: impl Fn(&str) -> Option<String>) -> Result<Arc<dyn ObjectStore>> {
    let var = |name: &str| var(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let kind = require(&var, "COLDSEEK_STORE")?;
    match (kind.as_str(), kind.strip_prefix("local:")) {
        ("memory", _) => Ok(Arc::new(InMemory::new())),
        ("s3", _) => s3(&var),
        (_, Some(path)) if !path.is_empty() => local(path),
        _ => Err(Error::invalid("COLDSEEK_STORE must be s3, memory or local:<path>")),
    }
}

/// Names the variable but never repeats a value, which might be a secret that
/// was put into the wrong one.
fn require(var: &impl Fn(&str) -> Option<String>, name: &str) -> Result<String> {
    var(name).ok_or_else(|| Error::invalid(format!("{name} is not set")))
}

/// Whether the service lets only one of several simultaneous conditional writes
/// succeed. `tests/s3.rs` finds out.
fn atomic_writes(var: &impl Fn(&str) -> Option<String>) -> Result<bool> {
    match var("S3_ATOMIC_WRITES").map(|v| v.to_ascii_lowercase()).as_deref() {
        None | Some("true" | "1") => Ok(true),
        Some("false" | "0") => Ok(false),
        Some(_) => Err(Error::invalid("S3_ATOMIC_WRITES must be true or false")),
    }
}

fn local(path: &str) -> Result<Arc<dyn ObjectStore>> {
    std::fs::create_dir_all(path).map_err(Error::storage)?;
    let files = LocalFileSystem::new_with_prefix(path).map_err(Error::storage)?.with_fsync(true);
    Ok(Arc::new(ConditionalStore { inner: Arc::new(files), conditional: Conditional::Locked(Mutex::new(())) }))
}

fn s3(var: &impl Fn(&str) -> Option<String>) -> Result<Arc<dyn ObjectStore>> {
    let endpoint = require(var, "S3_ENDPOINT")?;
    let allow_http = var("S3_ALLOW_HTTP").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if !endpoint.starts_with("https://") && !(allow_http && endpoint.starts_with("http://")) {
        return Err(Error::invalid("S3_ENDPOINT must start with https:// (http:// needs S3_ALLOW_HTTP=true)"));
    }
    let client = ClientOptions::new()
        .with_connect_timeout(CONNECT_TIMEOUT)
        .with_timeout(REQUEST_TIMEOUT)
        .with_allow_http(allow_http);
    let builder = AmazonS3Builder::new()
        .with_endpoint(endpoint)
        .with_bucket_name(require(var, "S3_BUCKET")?)
        .with_region(var("S3_REGION").unwrap_or_else(|| "auto".into()))
        .with_access_key_id(require(var, "S3_ACCESS_KEY_ID")?)
        .with_secret_access_key(require(var, "S3_SECRET_ACCESS_KEY")?)
        .with_client_options(client);
    let build = |max_retries| {
        let retry = RetryConfig { max_retries, retry_timeout: REQUEST_TIMEOUT, ..RetryConfig::default() };
        let store = builder.clone().with_retry(retry).build();
        store.map_err(|_| Error::invalid("the S3_* variables don't describe a usable store, check S3_ENDPOINT"))
    };
    let once = Arc::new(build(0)?);
    let conditional = if atomic_writes(var)? {
        Conditional::Unrepeated(once)
    } else {
        tracing::warn!("S3_ATOMIC_WRITES is false: only one server may write to this bucket");
        Conditional::InTurn(once, Arc::default())
    };
    Ok(Arc::new(ConditionalStore { inner: Arc::new(build(MAX_RETRIES)?), conditional }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ManifestStore;
    use coldseek_core::{Manifest, keys::Namespace};
    use object_store::{ObjectStoreExt, PutMode, path::Path};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const SECRET: &str = "very-secret-value";

    fn s3_vars(endpoint: String) -> impl Fn(&str) -> Option<String> {
        move |name| match name {
            "COLDSEEK_STORE" => Some("s3".into()),
            "S3_ENDPOINT" => Some(endpoint.clone()),
            "S3_BUCKET" => Some("bucket".into()),
            "S3_ACCESS_KEY_ID" | "S3_SECRET_ACCESS_KEY" => Some(SECRET.into()),
            "S3_ALLOW_HTTP" => Some("true".into()),
            _ => None,
        }
    }
    fn ns() -> Namespace {
        Namespace::new("t").unwrap()
    }
    fn next(m: &Manifest, dim: u32) -> Manifest {
        Manifest { epoch: m.epoch + 1, dim, ..m.clone() }
    }

    async fn request(socket: &mut TcpStream) -> Option<(String, String)> {
        let mut bytes = vec![];
        loop {
            if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                let length = head.lines().find_map(|l| l.strip_prefix("content-length: ")?.parse().ok()).unwrap_or(0);
                while bytes.len() < end + 4 + length {
                    socket.read_buf(&mut bytes).await.ok()?;
                }
                return Some((head, String::from_utf8_lossy(&bytes[end + 4..]).into_owned()));
            }
            if socket.read_buf(&mut bytes).await.ok()? == 0 {
                return None;
            }
        }
    }

    /// A scripted S3 endpoint. `answer` gets the lower-cased head and the body, and
    /// returns a status line, an ETag and a body.
    async fn serve(mut answer: impl FnMut(&str, String) -> (&'static str, String, String) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let Some((head, body)) = request(&mut socket).await else { continue };
                let (status, tag, body) = answer(&head, body);
                let reply = format!(
                    "HTTP/1.1 {status}\r\nETag: \"{tag}\"\r\nLast-Modified: Tue, 01 Dec 2026 00:00:00 GMT\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        format!("http://{address}")
    }

    #[test]
    fn problems_name_the_variable_and_never_a_value() {
        let vars = |missing: &'static str| {
            let all = s3_vars("https://example.invalid".into());
            move |name: &str| if name == missing { Some("  ".into()) } else { all(name) }
        };
        for missing in ["COLDSEEK_STORE", "S3_ENDPOINT", "S3_BUCKET", "S3_ACCESS_KEY_ID", "S3_SECRET_ACCESS_KEY"] {
            let message = store_from(vars(missing)).unwrap_err().to_string();
            assert!(message.contains(missing) && !message.contains(SECRET), "{message}");
        }
        let store = store_from(vars("")).unwrap();
        assert!(!format!("{store} {store:?}").contains(SECRET));

        let swapped = |name: &str| if name == "S3_ENDPOINT" { Some(SECRET.into()) } else { vars("")(name) };
        assert!(!store_from(swapped).unwrap_err().to_string().contains(SECRET));
        assert!(store_from(|_| Some("ftp".into())).is_err());
    }

    #[test]
    fn plain_http_has_to_be_allowed() {
        let all = s3_vars("http://localhost:1".into());
        assert!(store_from(&all).is_ok());
        assert!(store_from(|name| if name == "S3_ALLOW_HTTP" { None } else { all(name) }).is_err());
    }

    #[test]
    fn writes_take_turns_only_if_asked_to() {
        let open = |value: Option<&'static str>| {
            let all = s3_vars("https://example.invalid".into());
            store_from(move |name| if name == "S3_ATOMIC_WRITES" { value.map(Into::into) } else { all(name) })
        };
        assert!(open(None).is_ok() && open(Some("true")).is_ok() && open(Some("False")).is_ok());
        assert!(open(Some("no idea")).is_err(), "a typo must not pick the unsafe choice");
    }

    #[tokio::test]
    async fn a_local_store_supports_every_conditional_write() {
        let dir = std::env::temp_dir().join(format!("coldseek-{:x}", rand::random::<u64>()));
        let kind = format!("local:{}", dir.display());
        let open = || store_from(|name| (name == "COLDSEEK_STORE").then(|| kind.clone())).unwrap();
        let manifests = ManifestStore::new(open(), ns());
        let mut current = Manifest::empty(1);
        let first = manifests.create(&current).await.unwrap();
        assert!(matches!(manifests.create(&current).await, Err(Error::Conflict(_))));

        let mut version = first.clone();
        for _ in 0..20 {
            current = next(&current, 1);
            version = manifests.swap(&current, &version).await.unwrap();
        }
        assert!(matches!(manifests.swap(&next(&current, 2), &first).await, Err(Error::Conflict(_))));
        assert_eq!(ManifestStore::new(open(), ns()).load().await.unwrap().unwrap().0, current);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn conditional_writes_are_sent_once_and_others_are_retried() {
        let sent = Arc::new(AtomicUsize::new(0));
        let counter = sent.clone();
        let endpoint = serve(move |_, _| {
            counter.fetch_add(1, SeqCst);
            ("500 Internal Server Error", String::new(), String::new())
        });
        let store = store_from(s3_vars(endpoint.await)).unwrap();

        store.put_opts(&Path::from("k"), "x".into(), PutMode::Create.into()).await.unwrap_err();
        assert_eq!(sent.swap(0, SeqCst), 1);
        store.put(&Path::from("k"), "x".into()).await.unwrap_err();
        assert_eq!(sent.load(SeqCst), 1 + MAX_RETRIES);
    }

    /// Our swap takes effect, the reply is an error, and another server swaps on
    /// top before we look. A client that quietly sent the request again would be
    /// told "precondition failed", and the caller would delete files that the live
    /// manifest names.
    #[tokio::test]
    async fn a_hidden_success_is_never_reported_as_a_conflict() {
        let mut state: (u32, String) = (0, String::new());
        let endpoint = serve(move |head, body| {
            let tag = |n: u32| format!("v{n}");
            if head.starts_with("get") {
                return ("200 OK", tag(state.0), state.1.clone());
            }
            if head.contains("if-match") && !head.contains(&format!("if-match: \"{}\"", tag(state.0))) {
                return ("412 Precondition Failed", String::new(), String::new());
            }
            let swapping = head.contains("if-match");
            state = (state.0 + 1, body);
            if swapping {
                // Re-encoding through a scratch store gives a valid successor.
                state = (state.0 + 1, successor(&state.1));
                return ("500 Internal Server Error", String::new(), String::new());
            }
            ("200 OK", tag(state.0), String::new())
        });
        let manifests = ManifestStore::new(store_from(s3_vars(endpoint.await)).unwrap(), ns());
        let first = Manifest::empty(1);
        let version = manifests.create(&first).await.unwrap();

        let result = manifests.swap(&next(&first, 2), &version).await;
        assert!(matches!(result, Err(Error::Uncertain(_))), "{result:?}");
        assert_eq!(manifests.load().await.unwrap().unwrap().0.epoch, 3, "both swaps took effect");
    }

    fn successor(stored: &str) -> String {
        let manifest = crate::manifest_store::decode(stored.as_bytes()).unwrap();
        String::from_utf8(crate::manifest_store::encode(&next(&manifest, 3)).unwrap()).unwrap()
    }
}
