//! What a connection may cost, over a real socket.

mod common;

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use coldseek_server::serve::{Connections, serve};
use common::{Behave, app_with};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

const HEALTH: &[u8] = b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n";
const HEADERS_WITHIN: Duration = Duration::from_millis(300);
const IDLE_FOR: Duration = Duration::from_millis(1200);
/// More than any of these tests should have to wait.
const PATIENCE: Duration = Duration::from_secs(5);

async fn start(behave: Behave, most: usize) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let limits = Connections { most, headers_within: HEADERS_WITHIN, idle_for: IDLE_FOR, ..Connections::default() };
    let router = app_with(behave, |_| {}).router;
    tokio::spawn(serve(listener, router, std::future::pending(), Duration::ZERO, limits));
    address
}

async fn connect(address: SocketAddr, first: &[u8]) -> TcpStream {
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket.write_all(first).await.unwrap();
    socket
}

/// One reply, whose body is the health check's.
async fn reply(socket: &mut TcpStream) -> String {
    let mut text = Vec::new();
    while !text.ends_with(b"}") {
        assert!(timeout(PATIENCE, socket.read_buf(&mut text)).await.unwrap().unwrap() > 0, "{text:?}");
    }
    String::from_utf8(text).unwrap()
}

/// How long the server leaves it open.
async fn closed_after(mut socket: TcpStream) -> Duration {
    let started = Instant::now();
    let mut rest = Vec::new();
    let _ = timeout(PATIENCE, socket.read_to_end(&mut rest)).await.expect("it was never closed");
    started.elapsed()
}

#[tokio::test]
async fn headers_have_to_arrive_in_time() {
    let address = start(Behave::Answer, 10).await;
    let mut slow = connect(address, b"GET /healthz HTTP/1.1\r\nHost: x\r\n").await;
    let started = Instant::now();
    // One byte now and then doesn't buy more time.
    while started.elapsed() < PATIENCE && slow.write_all(b"X").await.is_ok() {
        sleep(Duration::from_millis(50)).await;
    }
    assert!((HEADERS_WITHIN..IDLE_FOR).contains(&started.elapsed()), "{:?}", started.elapsed());
}

#[tokio::test]
async fn idle_connections_stay_for_a_while_and_then_close() {
    let address = start(Behave::Answer, 10).await;
    let mut kept = connect(address, HEALTH).await;
    assert!(reply(&mut kept).await.starts_with("HTTP/1.1 200"));
    // Proxies reuse connections, so being idle has to be fine for longer than
    // sending headers may take.
    sleep(2 * HEADERS_WITHIN).await;
    kept.write_all(HEALTH).await.unwrap();
    assert!(reply(&mut kept).await.starts_with("HTTP/1.1 200"));
    let lasted = closed_after(kept).await;
    assert!(lasted > IDLE_FOR / 2 && lasted < 2 * IDLE_FOR, "{lasted:?}");
}

/// Or a few hundred of them would keep everyone else out for minutes.
#[tokio::test]
async fn a_connection_that_never_asks_for_anything_is_closed_soon() {
    let address = start(Behave::Answer, 1).await;
    let _silent = connect(address, b"").await;
    let mut next = connect(address, HEALTH).await;
    let started = Instant::now();
    assert!(reply(&mut next).await.starts_with("HTTP/1.1 200"));
    assert!(started.elapsed() < IDLE_FOR / 2, "{:?}", started.elapsed());
}

#[tokio::test]
async fn a_slow_answer_is_not_an_idle_connection() {
    let address = start(Behave::Take(IDLE_FOR + HEADERS_WITHIN), 10).await;
    let body = r#"{"query":"q","mode":"text"}"#;
    let head = "POST /v1/ns/arxiv/search HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nConnection: close";
    let mut socket =
        connect(address, format!("{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
    let mut text = String::new();
    timeout(PATIENCE, socket.read_to_string(&mut text)).await.unwrap().unwrap();
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
}

#[tokio::test]
async fn huge_headers_are_refused_before_they_are_kept() {
    let address = start(Behave::Answer, 10).await;
    let mut socket = connect(address, b"GET /healthz HTTP/1.1\r\nX-A: ").await;
    let sent = async {
        let mut sent = 0;
        while sent < 390_000 && socket.write_all(&[b'a'; 1_000]).await.is_ok() {
            sent += 1_000;
            sleep(Duration::from_micros(100)).await;
        }
        sent
    };
    let sent = timeout(PATIENCE, sent).await.unwrap();
    assert!(sent < 390_000, "all of it was taken");
}

#[tokio::test]
async fn only_so_many_connections_are_open_at_once() {
    let address = start(Behave::Answer, 2).await;
    let mut first = connect(address, HEALTH).await;
    let mut second = connect(address, HEALTH).await;
    reply(&mut first).await;
    reply(&mut second).await;
    let mut third = connect(address, HEALTH).await;
    let mut byte = [0];
    assert!(timeout(Duration::from_millis(200), third.read(&mut byte)).await.is_err(), "it was answered");
    // As soon as one leaves, the next is served.
    drop(first);
    assert!(reply(&mut third).await.starts_with("HTTP/1.1 200"));
}
