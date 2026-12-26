//! What reaches the log. Alone in its file because `tracing` caches, per process,
//! which log lines are wanted, so tests running beside this one would interfere.

mod common;

use std::{
    io,
    sync::{Arc, Mutex},
};

use axum::http::Method;
use common::{TOKEN, VISITOR, app, request, with_header};
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

#[tokio::test]
async fn info_logs_leave_out_queries_tokens_and_addresses() {
    let logs = Captured::default();
    let subscriber = tracing_subscriber::fmt().with_max_level(tracing::Level::INFO).with_writer(logs.clone()).finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let app = app();
    app.search(r#"{"query":"my embarrassing question"}"#).await;
    app.search(r#"{"query":"my embarrassing question","k":0}"#).await;
    app.admin(Method::POST, "/v1/admin/cache/drop", "").await;
    app.send(with_header(request(Method::POST, "/v1/admin/cache/drop", ""), "authorization", "Bearer guess")).await;

    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("searched") && text.contains("handled"), "{text}");
    for private in ["embarrassing", TOKEN, "guess", VISITOR] {
        assert!(!text.contains(private), "{private} is in\n{text}");
    }
}
