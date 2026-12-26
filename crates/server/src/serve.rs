//! Runs the router on a socket until told to stop.

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use axum::Router;
use tokio::{net::TcpListener, sync::Notify};

/// Requests get this long to finish once shutdown starts. Render kills the
/// process 30 seconds after asking.
pub const DRAIN_TIME: Duration = Duration::from_secs(20);

pub async fn serve(
    listener: TcpListener,
    router: Router,
    stop: impl Future<Output = ()> + Send + 'static,
    drain_time: Duration,
) -> io::Result<()> {
    let stopping = Arc::new(Notify::new());
    let announce = Arc::clone(&stopping);
    let server = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async move {
            stop.await;
            tracing::info!("shutting down");
            announce.notify_one();
        });
    tokio::select! {
        result = async { server.await } => result,
        () = async { stopping.notified().await; tokio::time::sleep(drain_time).await } => {
            tracing::warn!("some requests did not finish in time");
            Ok(())
        }
    }
}
