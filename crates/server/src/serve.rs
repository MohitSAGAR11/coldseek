//! Runs the router on a socket until told to stop, and keeps connections from
//! costing more than they should.

use std::{
    convert::Infallible,
    io,
    net::SocketAddr,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::{Router, body::Body, extract::ConnectInfo, http::Request, response::Response};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::{
    rt::TokioIo,
    server::graceful::{GracefulShutdown, Watcher},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    time::sleep,
};
use tower::ServiceExt;

/// Requests get this long to finish once shutdown starts. Render kills the
/// process 30 seconds after asking, and the budget's ledger comes after this.
pub const DRAIN_TIME: Duration = Duration::from_secs(20);
/// When the system has no socket to give, trying at once would only burn CPU.
const ACCEPT_AGAIN: Duration = Duration::from_secs(1);

/// Bounds what open connections can cost, whoever is at the other end.
#[derive(Debug, Clone, Copy)]
pub struct Connections {
    pub most: usize,
    /// The read buffer of one connection, which has to hold all headers.
    pub header_bytes: usize,
    /// From the first byte of a request to the end of its headers. For the first
    /// request it starts when the connection opens.
    pub headers_within: Duration,
    /// Without a new request, or without reading the reply. Longer than proxies
    /// keep idle connections, or they would send requests into closed ones. Render
    /// recommends 120 seconds.
    pub idle_for: Duration,
}

impl Default for Connections {
    fn default() -> Self {
        Self {
            most: 256,
            header_bytes: 32 << 10,
            headers_within: Duration::from_secs(10),
            idle_for: Duration::from_secs(125),
        }
    }
}

pub async fn serve(
    listener: TcpListener,
    router: Router,
    stop: impl Future<Output = ()> + Send + 'static,
    drain_time: Duration,
    limits: Connections,
) -> io::Result<()> {
    let slots = Arc::new(Semaphore::new(limits.most));
    let open = GracefulShutdown::new();
    let mut stop = pin!(stop);
    loop {
        // While all slots are taken, new connections wait in the system's queue.
        let next = async {
            let slot = slots.clone().acquire_owned().await;
            (slot, listener.accept().await)
        };
        tokio::select! {
            () = &mut stop => break,
            (slot, accepted) = next => match (slot, accepted) {
                (Ok(slot), Ok((socket, peer))) => {
                    tokio::spawn(connection(socket, peer, router.clone(), limits, open.watcher(), slot));
                }
                (_, Err(error)) if gave_up(&error) => {}
                (_, Err(error)) => {
                    tracing::error!(%error, "can't accept connections");
                    sleep(ACCEPT_AGAIN).await;
                }
                (Err(_), _) => return Err(io::Error::other("the connection slots are gone")),
            },
        }
    }
    drop(listener);
    tracing::info!("shutting down");
    tokio::select! {
        () = open.shutdown() => {}
        () = sleep(drain_time) => tracing::warn!("some requests did not finish in time"),
    }
    Ok(())
}

/// The other side left before the connection was taken up.
fn gave_up(error: &io::Error) -> bool {
    use io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset};
    matches!(error.kind(), ConnectionAborted | ConnectionRefused | ConnectionReset)
}

async fn connection(
    socket: TcpStream,
    peer: SocketAddr,
    router: Router,
    limits: Connections,
    open: Watcher,
    _slot: OwnedSemaphorePermit,
) {
    // A new connection has no reply to rest on. If it could wait as long as a kept
    // one, a few silent ones would shut everybody else out for minutes.
    let (phase, watched) = watch::channel(Phase::Headers);
    let phase = Arc::new(phase);
    let socket = TokioIo::new(Noticed { socket, phase: phase.clone() });
    let service = service_fn(move |mut request: Request<Incoming>| {
        phase.send_replace(Phase::Answering);
        request.extensions_mut().insert(ConnectInfo(peer));
        let (router, phase) = (router.clone(), phase.clone());
        async move {
            let response: Result<Response, Infallible> = router.oneshot(request.map(Body::new)).await;
            phase.send_replace(Phase::Idle);
            response
        }
    });
    let http = http1::Builder::new()
        .max_buf_size(limits.header_bytes)
        .header_read_timeout(None)
        .serve_connection(socket, service);
    tokio::select! {
        result = open.watch(http) => {
            if let Err(error) = result {
                tracing::debug!(%error, "a connection ended early");
            }
        }
        () = overdue(watched, limits) => tracing::debug!("closed a connection that was idle or too slow"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for another request, or for the client to read the last reply.
    Idle,
    Headers,
    /// The router has its own time limits.
    Answering,
}

/// Hyper has one limit for both waiting and reading headers. The first has to be
/// minutes and the second seconds.
async fn overdue(mut phase: watch::Receiver<Phase>, limits: Connections) {
    loop {
        let limit = match *phase.borrow_and_update() {
            Phase::Idle => limits.idle_for,
            Phase::Headers => limits.headers_within,
            Phase::Answering => Duration::MAX,
        };
        tokio::select! {
            changed = phase.changed() => if changed.is_err() { return },
            () = sleep(limit) => return,
        }
    }
}

/// Notices when the first bytes of a request arrive.
struct Noticed {
    socket: TcpStream,
    phase: Arc<watch::Sender<Phase>>,
}

impl AsyncRead for Noticed {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buffer: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        ready!(Pin::new(&mut self.socket).poll_read(cx, buffer))?;
        if buffer.filled().len() > before {
            self.phase.send_if_modified(|phase| {
                let starts = *phase == Phase::Idle;
                if starts {
                    *phase = Phase::Headers;
                }
                starts
            });
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Noticed {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write(cx, bytes)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        parts: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write_vectored(cx, parts)
    }
    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
