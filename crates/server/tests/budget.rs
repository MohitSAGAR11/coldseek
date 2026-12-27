//! The monthly budget of storage reads and bytes sent, and its ledger.

mod common;

use std::{
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use axum::http::{Method, StatusCode};
use chrono::{DateTime, NaiveDate, Utc};
use coldseek_server::{
    Config,
    budget::{Budget, Clock, LEAST_PORTION, Ledger, Meters, Period, Refusal, Usage},
    meter::Meter,
    traffic::{SENT_PER_READ, Traffic, sent_in},
};
use common::{App, Behave, METERED, Reply, VISITOR, app_with, from_visitor, mcp_request, request};
use futures::future::join_all;
use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory};
use prometheus_client::metrics::counter::Counter;
use serde_json::json;

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn at(time: &str) -> SystemTime {
    format!("{time}:00Z").parse::<DateTime<Utc>>().unwrap().into()
}

/// One server process. Several can share a bucket and a clock.
struct Server {
    budget: Arc<Budget>,
    meters: Meters,
}

struct World {
    bucket: Arc<dyn ObjectStore>,
    now: Arc<Mutex<SystemTime>>,
    caps: Usage,
}

impl World {
    fn new(start: &str, caps: Usage) -> Self {
        Self { bucket: Arc::new(InMemory::new()), now: Arc::new(Mutex::new(at(start))), caps }
    }

    fn clock(&self) -> Clock {
        let now = self.now.clone();
        Arc::new(move || *now.lock().unwrap())
    }

    fn pass(&self, time: Duration) {
        *self.now.lock().unwrap() += time;
    }

    fn start(&self) -> Server {
        self.start_with_window(u64::MAX)
    }

    fn start_with_window(&self, reads_per_window: u64) -> Server {
        let storage = Meter::new(Counter::default(), Counter::default(), self.clock());
        let meters = Meters { storage, traffic: Arc::new(Traffic::estimated()) };
        let budget = Arc::new(Budget::new(self.caps, reads_per_window, meters.clone(), self.clock()));
        Server { budget, meters }
    }

    async fn ledger(&self, month: &str) -> Option<Ledger> {
        let day: NaiveDate = format!("{month}-01").parse().unwrap();
        let found = self.bucket.get(&Ledger::path(day)).await.ok()?;
        Some(serde_json::from_slice(&found.bytes().await.unwrap()).unwrap())
    }
}

impl Server {
    /// Each read sends `SENT_PER_READ` bytes as well.
    fn use_up(&self, reads: u64) {
        self.meters.storage.reads.inc_by(reads);
    }

    /// Searches until refused, and returns what that used.
    async fn exhaust(&self, world: &World, reads_each: u64) -> (u64, Refusal) {
        let mut used = 0;
        loop {
            if let Err(refusal) = self.budget.admit(world.bucket.as_ref()).await {
                return (used, refusal);
            }
            self.use_up(reads_each);
            used += reads_each;
            assert!(used < 100_000_000, "nothing ever stops it");
        }
    }
}

const NO_CAP: Usage = Usage { reads: u64::MAX, sent: u64::MAX, fetched: u64::MAX };

fn reads(reads: u64) -> Usage {
    Usage { reads, ..NO_CAP }
}

#[tokio::test]
async fn a_day_ends_at_an_eighth_of_the_month_and_a_month_at_its_cap() {
    let world = World::new("2026-12-01T10:00", reads(80_000));
    let server = world.start();
    let mut total = 0;
    for days_left in (23..=31).rev() {
        let (used, refusal) = server.exhaust(&world, 60).await;
        total += used;
        // It is 10 o'clock. Eight days use up the month.
        let expected = if days_left > 24 {
            Refusal::UsedUp { period: Period::Day, wait: 14 * HOUR }
        } else {
            Refusal::UsedUp { period: Period::Month, wait: (days_left - 1) * DAY + 14 * HOUR }
        };
        assert_eq!(refusal, expected, "{days_left} days left, after {total}");
        world.pass(DAY);
    }
    assert!((80_000..80_000 + 60).contains(&total), "{total}");

    // The new month has a ledger of its own.
    world.pass(30 * DAY);
    assert!(server.exhaust(&world, 60).await.0 >= 10_000);
    assert!(world.ledger("2027-01").await.unwrap().month.reads >= 10_000);
}

/// The host stops the server after 15 idle minutes, and any visitor starts it again.
#[tokio::test]
async fn no_number_of_restarts_gets_past_the_caps() {
    for clean in [true, false] {
        let world = World::new("2026-12-01T00:00", reads(8_000_000));
        let mut used = 0;
        for _ in 0..31 * 24 * 4 {
            let server = world.start();
            let mut now = 0;
            while now < 5_000 && server.budget.admit(world.bucket.as_ref()).await.is_ok() {
                server.use_up(60);
                now += 60;
            }
            used += now;
            if clean {
                server.budget.give_back(world.bucket.as_ref()).await;
            }
            world.pass(15 * MINUTE);
        }
        let written = world.ledger("2026-12").await.unwrap().month.reads;
        assert!(used <= 8_000_000 + 60 && written >= used, "clean {clean}: used {used}, wrote down {written}");
        // A crash wastes the rest of a portion, but never most of the month.
        let least = if clean { 7_990_000 } else { 5_000_000 };
        assert!(used >= least, "clean {clean}: only {used} could be used");
    }
}

/// What a bare restart costs, if nothing is searched at all.
#[test]
fn restarts_all_month_waste_less_than_a_fifth_of_reads_and_half_of_bytes() {
    let restarts = 31 * 24 * 4;
    assert!(restarts * LEAST_PORTION.reads <= 8_000_000 / 5, "{}", restarts * LEAST_PORTION.reads);
    assert!(restarts * LEAST_PORTION.sent <= 3_000_000_000 / 2, "{}", restarts * LEAST_PORTION.sent);
}

#[tokio::test]
async fn a_clean_stop_returns_what_was_not_used() {
    let world = World::new("2026-12-05T10:00", reads(8_000_000));
    let server = world.start();
    server.budget.admit(world.bucket.as_ref()).await.unwrap();
    assert!(world.ledger("2026-12").await.unwrap().month.reads >= LEAST_PORTION.reads, "written down before use");
    server.use_up(7);
    server.budget.give_back(world.bucket.as_ref()).await;
    let ledger = world.ledger("2026-12").await.unwrap();
    assert_eq!((ledger.month.reads, ledger.today.reads, ledger.day.as_str()), (7, 7, "2026-12-05"));
}

#[tokio::test]
async fn two_servers_share_one_budget() {
    let world = World::new("2026-12-01T10:00", reads(80_000));
    let servers = [world.start(), world.start(), world.start()];
    let used = join_all(servers.iter().map(|server| server.exhaust(&world, 60))).await;
    let total: u64 = used.iter().map(|(used, _)| used).sum();
    assert!((9_000..=10_000 + 3 * 60).contains(&total), "{total}");
}

/// Bytes run out first if replies are large, and reads if they aren't.
#[tokio::test]
async fn either_cap_is_enough_to_stop() {
    let world = World::new("2026-12-01T10:00", Usage { sent: 800_000_000, ..NO_CAP });
    let server = world.start();
    let (used, refusal) = server.exhaust(&world, 60).await;
    assert!(used * SENT_PER_READ >= 100_000_000 && (used - 60) * SENT_PER_READ < 100_000_000, "{used}");
    assert!(matches!(refusal, Refusal::UsedUp { period: Period::Day, .. }));
}

/// Not every provider says how much may be downloaded, so it is always written down.
#[tokio::test]
async fn bytes_downloaded_are_written_down_and_can_have_a_cap() {
    for (cap, day) in [(u64::MAX, None), (8_000_000_000, Some(Period::Day))] {
        let world = World::new("2026-12-01T10:00", Usage { fetched: cap, ..NO_CAP });
        let server = world.start();
        server.budget.admit(world.bucket.as_ref()).await.unwrap();
        server.meters.storage.fetched.inc_by(1_100_000_000);
        let refused = match server.budget.admit(world.bucket.as_ref()).await {
            Err(Refusal::UsedUp { period, .. }) => Some(period),
            _ => None,
        };
        assert_eq!(refused, day, "{cap}");
        server.budget.give_back(world.bucket.as_ref()).await;
        assert_eq!(world.ledger("2026-12").await.unwrap().month.fetched, 1_100_000_000);
    }
}

/// Some providers count requests in windows of five minutes. Nobody knows when
/// theirs begin, so every five minutes have to stay below the cap.
#[tokio::test]
async fn no_five_minutes_have_more_reads_than_allowed() {
    const CAP: u64 = 4_000;
    let world = World::new("2026-12-01T10:00", NO_CAP);
    let server = world.start_with_window(CAP);
    let mut made: Vec<(u64, u64)> = Vec::new();
    let mut second = 0;
    while second < 3_600 {
        match server.budget.admit(world.bucket.as_ref()).await {
            Ok(()) => {
                server.use_up(60);
                made.push((second, 60));
                world.pass(Duration::from_secs(1));
                second += 1;
            }
            Err(Refusal::StorageBusy { wait }) => {
                assert!(!wait.is_zero() && wait <= 5 * MINUTE, "{wait:?}");
                // Whoever comes back when told gets in.
                world.pass(wait);
                second += wait.as_secs();
                assert!(server.budget.admit(world.bucket.as_ref()).await.is_ok(), "after {wait:?}");
            }
            Err(other) => panic!("{other:?}"),
        }
    }
    let in_window = |from: u64| made.iter().filter(|(at, _)| (from..from + 300).contains(at)).map(|(_, n)| n).sum();
    let most: u64 = (0..3_600).map(in_window).max().unwrap();
    assert!((CAP..CAP + 60).contains(&most), "{most}");
    let total: u64 = made.iter().map(|(_, n)| n).sum();
    assert!(total >= 11 * CAP, "{total} in an hour");
}

#[tokio::test]
async fn after_five_quiet_minutes_everything_is_allowed_again() {
    let world = World::new("2026-12-01T10:00", NO_CAP);
    let server = world.start_with_window(4_000);
    let admit = async || server.budget.admit(world.bucket.as_ref()).await;
    admit().await.unwrap();
    server.use_up(4_000);
    assert!(matches!(admit().await, Err(Refusal::StorageBusy { .. })));
    // The books are kept regularly, also while nobody asks.
    for _ in 0..31 {
        world.pass(Duration::from_secs(10));
        server.budget.catch_up(world.bucket.as_ref()).await;
    }
    for _ in 0..66 {
        admit().await.unwrap();
        server.use_up(60);
    }
}

/// A flood of refused requests sends bytes without ever asking for a portion.
#[tokio::test]
async fn bytes_nobody_asked_for_are_written_down_too() {
    let world = World::new("2026-12-01T10:00", Usage { reads: 8_000_000, sent: 3_000_000_000, ..NO_CAP });
    let server = world.start();
    server.budget.admit(world.bucket.as_ref()).await.unwrap();
    server.budget.catch_up(world.bucket.as_ref()).await;
    let before = world.ledger("2026-12").await.unwrap();
    server.meters.traffic.replied(500_000_000);
    server.budget.catch_up(world.bucket.as_ref()).await;
    let after = world.ledger("2026-12").await.unwrap();
    assert!(after.today.sent >= 500_000_000, "{before:?} {after:?}");
    // That is more than a day's worth, and tomorrow starts afresh.
    assert!(server.budget.admit(world.bucket.as_ref()).await.is_err());
    world.pass(DAY);
    assert!(server.budget.admit(world.bucket.as_ref()).await.is_ok());
}

/// Portions grow with use, or a busy hour would write the same object many times.
#[tokio::test]
async fn a_busy_day_needs_few_writes() {
    let bucket = Arc::new(Flaky::default());
    let caps = Usage { reads: 8_000_000, sent: 3_000_000_000, ..NO_CAP };
    let world = World { bucket: bucket.clone(), ..World::new("2026-12-01T10:00", caps) };
    let (used, _) = world.start().exhaust(&world, 60).await;
    assert!(used * SENT_PER_READ >= caps.sent / 8);
    let writes = bucket.writes.load(Ordering::SeqCst);
    assert!((5..=30).contains(&writes), "{writes}");
}

#[tokio::test]
async fn a_burst_writes_the_ledger_once() {
    let bucket = Arc::new(Flaky::default());
    let world = World { bucket: bucket.clone(), ..World::new("2026-12-01T10:00", reads(8_000_000)) };
    let server = world.start();
    let burst = (0..30).map(|_| server.budget.admit(world.bucket.as_ref()));
    assert!(join_all(burst).await.iter().all(Result::is_ok));
    assert_eq!(bucket.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn without_the_ledger_guests_are_refused_and_soon_let_in_again() {
    let bucket = Arc::new(Flaky::default());
    let world = World { bucket: bucket.clone(), ..World::new("2026-12-01T10:00", reads(8_000_000)) };
    let server = world.start();
    bucket.broken.store(true, Ordering::SeqCst);
    for _ in 0..10 {
        let refused = server.budget.admit(world.bucket.as_ref()).await;
        assert!(matches!(refused, Err(Refusal::Unavailable { .. })), "{refused:?}");
    }
    assert_eq!(bucket.writes.load(Ordering::SeqCst), 0);
    assert_eq!(bucket.tries.load(Ordering::SeqCst), 1, "an outage must not be answered with a flood");

    bucket.broken.store(false, Ordering::SeqCst);
    world.pass(Duration::from_secs(5));
    assert!(server.budget.admit(world.bucket.as_ref()).await.is_ok());
}

#[tokio::test]
async fn a_damaged_ledger_counts_as_none_left() {
    let world = World::new("2026-12-01T10:00", reads(8_000_000));
    let path = Ledger::path("2026-12-01".parse().unwrap());
    world.bucket.put(&path, "{\"month\":".into()).await.unwrap();
    let refused = world.start().budget.admit(world.bucket.as_ref()).await;
    assert!(matches!(refused, Err(Refusal::Unavailable { .. })), "{refused:?}");
}

#[tokio::test]
async fn a_new_month_does_not_inherit_the_old_portion() {
    let world = World::new("2026-12-31T23:59", reads(8_000_000));
    let server = world.start();
    server.budget.admit(world.bucket.as_ref()).await.unwrap();
    server.use_up(10);
    world.pass(MINUTE);
    server.budget.admit(world.bucket.as_ref()).await.unwrap();
    server.use_up(5);
    server.budget.give_back(world.bucket.as_ref()).await;
    assert_eq!(world.ledger("2027-01").await.unwrap().month.reads, 5);
    assert_eq!(world.ledger("2026-12").await.unwrap().month.reads, LEAST_PORTION.reads);
}

/// Otherwise an hour of slow storage could write down more than a whole day may use.
#[tokio::test(start_paused = true)]
async fn a_write_that_took_too_long_but_worked_is_counted_once() {
    let bucket = Arc::new(Flaky::default());
    let world = World { bucket: bucket.clone(), ..World::new("2026-12-01T10:00", reads(8_000_000)) };
    let server = world.start();
    for used in [0, LEAST_PORTION.reads] {
        server.use_up(used);
        bucket.slow.store(true, Ordering::SeqCst);
        let refused = server.budget.admit(world.bucket.as_ref()).await;
        assert!(matches!(refused, Err(Refusal::Unavailable { .. })), "{refused:?}");
        bucket.slow.store(false, Ordering::SeqCst);
        world.pass(Duration::from_secs(5));
        assert_eq!(server.budget.admit(world.bucket.as_ref()).await, Ok(()));
        assert_eq!(world.ledger("2026-12").await.unwrap().month.reads, used + LEAST_PORTION.reads);
    }
    server.budget.give_back(world.bucket.as_ref()).await;
    assert_eq!(world.ledger("2026-12").await.unwrap().month.reads, LEAST_PORTION.reads);
}

/// Counts writes, and fails or keeps its caller waiting on demand.
#[derive(Debug, Default)]
struct Flaky {
    inner: InMemory,
    broken: AtomicBool,
    slow: AtomicBool,
    tries: AtomicUsize,
    writes: AtomicUsize,
}

impl std::fmt::Display for Flaky {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Flaky")
    }
}

impl Flaky {
    async fn act(&self) -> object_store::Result<()> {
        tokio::task::yield_now().await;
        self.tries.fetch_add(1, Ordering::SeqCst);
        if self.broken.load(Ordering::SeqCst) {
            return Err(object_store::Error::Generic { store: "flaky", source: "down".into() });
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ObjectStore for Flaky {
    async fn put_opts(
        &self,
        at: &object_store::path::Path,
        payload: object_store::PutPayload,
        options: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        self.act().await?;
        self.writes.fetch_add(1, Ordering::SeqCst);
        let done = self.inner.put_opts(at, payload, options).await;
        if self.slow.load(Ordering::SeqCst) {
            tokio::time::sleep(MINUTE).await;
        }
        done
    }
    async fn put_multipart_opts(
        &self,
        at: &object_store::path::Path,
        options: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(at, options).await
    }
    async fn get_opts(
        &self,
        at: &object_store::path::Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        self.act().await?;
        self.inner.get_opts(at, options).await
    }
    fn delete_stream(
        &self,
        keys: futures::stream::BoxStream<'static, object_store::Result<object_store::path::Path>>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::path::Path>> {
        self.inner.delete_stream(keys)
    }
    fn list(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &object_store::path::Path,
        to: &object_store::path::Path,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// From a container on the default Docker network.
#[test]
fn bytes_sent_come_from_every_interface_but_the_loopback() {
    let table = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:  111111     100    0    0    0     0          0         0   111111     100    0    0    0     0       0          0
  eth0:51234567   40000    0    0    0     0          0         0  7654321   20000    0    0    0     0       0          0
  eth1:     500       5    0    0    0     0          0         0      679       7    0    0    0     0       0          0
";
    assert_eq!(sent_in(table), Some(7_655_000));
    let only_loopback = table.lines().take(3).collect::<Vec<_>>().join("\n");
    assert_eq!(sent_in(&only_loopback), None);
    assert_eq!(sent_in(""), None);
}

#[test]
fn bytes_are_estimated_where_the_count_is_missing_or_stands_still() {
    let count = Arc::new(Mutex::new(None));
    let traffic = |first| {
        *count.lock().unwrap() = first;
        let count = count.clone();
        Traffic::counted_by(move || *count.lock().unwrap())
    };
    for first in [None, Some(0), Some(5_000)] {
        let traffic = traffic(first);
        traffic.replied(10_000);
        assert_eq!(traffic.sent(3), 10_000 + 3 * SENT_PER_READ, "{first:?}");
    }
    let counted = traffic(Some(5_000));
    counted.replied(10_000);
    *count.lock().unwrap() = Some(45_000);
    assert_eq!(counted.sent(3), 40_000, "only what was sent since the start");
    // An unreadable count doesn't take back what is known.
    *count.lock().unwrap() = None;
    assert_eq!(counted.sent(3), 40_000);
}

// Through the router.

/// Enough for a day of one search, which is let in as long as anything is left.
fn tight(behave: Behave) -> App {
    app_with(behave, |config| config.limits.per_month.reads = 8 * METERED)
}

async fn search(app: &App, visitor: usize) -> Reply {
    let body = json!({"query": "q", "mode": "text"}).to_string();
    app.send(from_visitor(&format!("203.0.113.{visitor}"), Method::POST, "/v1/ns/arxiv/search", body)).await
}

fn assert_used_up(reply: &Reply) {
    assert_eq!((reply.status, reply.code().as_str()), (StatusCode::TOO_MANY_REQUESTS, "budget_used_up"));
    let wait: u64 = reply.header("retry-after").unwrap().parse().unwrap();
    assert!((1..=24 * 60 * 60).contains(&wait), "{wait}");
    let message = reply.json()["error"]["message"].as_str().unwrap().to_owned();
    assert!(message.contains("free") && message.contains("today"), "{message}");
}

#[tokio::test]
async fn searches_statistics_and_the_mcp_tool_draw_on_one_budget() {
    let stats = || request(Method::GET, "/v1/ns/arxiv/stats", "");
    let call = || {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "search_papers", "arguments": {"query": "cold storage"}}});
        mcp_request(VISITOR, body.to_string())
    };
    for first in 0..3 {
        let app = tight(Behave::Answer);
        let served = match first {
            0 => search(&app, 1).await.status,
            1 => app.send(stats()).await.status,
            _ => app.send(call()).await.status,
        };
        assert_eq!(served, StatusCode::OK);
        assert_used_up(&search(&app, 2).await);
        assert_used_up(&app.send(stats()).await);
        assert_used_up(&app.send(call()).await);
        assert_eq!(app.engine.searches.lock().unwrap().len() + app.engine.opened.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn failed_and_abandoned_searches_count_like_any_other() {
    for behave in [Behave::Fail(|| coldseek_core::Error::Storage("x".into())), Behave::Panic] {
        let app = tight(behave);
        assert_eq!(search(&app, 1).await.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_used_up(&search(&app, 2).await);
    }
    let app = tight(Behave::Take(Duration::from_millis(100)));
    assert!(tokio::time::timeout(Duration::from_millis(20), search(&app, 1)).await.is_err());
    assert_used_up(&search(&app, 2).await);
}

#[tokio::test]
async fn requests_that_never_reach_storage_are_free() {
    let app = tight(Behave::Answer);
    for body in [json!({"query": "zzz"}), json!({"query": "q", "k": 0}), json!({"query": " "})] {
        assert_eq!(app.search(body.to_string()).await.status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(search(&app, 1).await.status, StatusCode::OK);
}

/// The owner and the health check must get through when the demo is used up.
#[tokio::test]
async fn an_empty_budget_stops_only_guests() {
    let app = tight(Behave::Answer);
    search(&app, 1).await;
    assert_used_up(&search(&app, 2).await);
    let owner = json!({"query": "q"}).to_string();
    assert_eq!(app.admin(Method::POST, "/v1/ns/arxiv/search", owner).await.status, StatusCode::OK);
    let delete = json!({"ids": ["a"]}).to_string();
    assert_eq!(app.admin(Method::DELETE, "/v1/ns/arxiv/documents", delete).await.status, StatusCode::OK);
    assert_eq!(app.send(request(Method::GET, "/healthz", "")).await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_unreachable_ledger_is_the_servers_fault() {
    let app = common::app_storing_usage_in(Arc::new(Flaky { broken: true.into(), ..Flaky::default() }));
    let reply = search(&app, 1).await;
    assert_eq!((reply.status, reply.code().as_str()), (StatusCode::SERVICE_UNAVAILABLE, "budget_unknown"));
    assert!(reply.header("retry-after").is_some());
    assert!(app.engine.searches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn too_many_reads_in_five_minutes_make_guests_wait() {
    let app = app_with(Behave::Answer, |config| config.limits.reads_per_window = METERED);
    assert_eq!(search(&app, 1).await.status, StatusCode::OK);
    let reply = search(&app, 2).await;
    assert_eq!((reply.status, reply.code().as_str()), (StatusCode::TOO_MANY_REQUESTS, "storage_busy"));
    let wait: u64 = reply.header("retry-after").unwrap().parse().unwrap();
    assert!((290..=300).contains(&wait), "{wait}");
    let text = app.admin(Method::GET, "/metrics", "").await.text;
    assert!(text.contains("coldseek_budget_left{period=\"5_minutes\",unit=\"reads\"} 0"), "{text}");
}

/// Asking again at once would only make it last longer.
#[tokio::test]
async fn when_storage_asks_for_a_pause_everyone_is_told_how_long() {
    let app = app_with(Behave::Throttled, |_| {});
    let owner = json!({"query": "q", "mode": "text"}).to_string();
    let replies = [
        search(&app, 1).await,
        search(&app, 2).await,
        app.send(request(Method::GET, "/v1/ns/arxiv/stats", "")).await,
        app.admin(Method::POST, "/v1/ns/arxiv/search", owner).await,
    ];
    for reply in replies {
        assert_eq!((reply.status, reply.code().as_str()), (StatusCode::TOO_MANY_REQUESTS, "storage_busy"));
        let wait: u64 = reply.header("retry-after").unwrap().parse().unwrap();
        assert!((55..=60).contains(&wait), "{wait}");
        assert!(reply.json()["error"]["message"].as_str().unwrap().contains(&format!("in {wait} s")), "{}", reply.text);
    }
    // The owner isn't held back here, but by the store itself. See tests/storage.rs.
    assert_eq!(app.engine.searches.lock().unwrap().len(), 2, "the first guest and the owner");
}

#[tokio::test]
async fn metrics_show_what_is_left() {
    let app = app_with(Behave::Answer, |config| {
        config.limits.per_month = Usage { reads: 8_000, sent: 800_000_000, ..NO_CAP }
    });
    let shown = async |labels: &str| {
        let text = app.admin(Method::GET, "/metrics", "").await.text;
        let name = format!("coldseek_budget_left{{{labels}}} ");
        text.lines().find_map(|line| line.strip_prefix(&name).map(|n| n.parse::<i64>().unwrap()))
    };
    assert_eq!(shown(r#"period="day",unit="reads""#).await, None, "unknown until the ledger has been read");
    search(&app, 1).await;
    assert_eq!(shown(r#"period="day",unit="reads""#).await, Some(1_000 - METERED as i64));
    assert_eq!(shown(r#"period="month",unit="reads""#).await, Some(8_000 - METERED as i64));
    let bytes: Range<i64> = 99_900_000..100_000_000;
    assert!(bytes.contains(&shown(r#"period="day",unit="bytes_sent""#).await.unwrap()));
}

#[test]
fn the_caps_are_settings() {
    let parse = |name: &'static str, value: &'static str| {
        Config::parse(move |asked| (asked == name).then(|| value.to_owned())).map(|config| config.limits.per_month)
    };
    let default = Usage { reads: 8_000_000, sent: 3_000_000_000, ..NO_CAP };
    assert_eq!(parse("PORT", "80").unwrap(), default);
    assert_eq!(parse("COLDSEEK_STORAGE_READS_PER_MONTH", "5000000").unwrap(), Usage { reads: 5_000_000, ..default });
    assert_eq!(parse("COLDSEEK_BYTES_SENT_PER_MONTH", "1000000").unwrap(), Usage { sent: 1_000_000, ..default });
    let fetched = parse("COLDSEEK_BYTES_FETCHED_PER_MONTH", "9000000").unwrap();
    assert_eq!(fetched, Usage { fetched: 9_000_000, ..default });
    assert!(parse("COLDSEEK_BYTES_SENT_PER_MONTH", "3 GB").is_err());
    let window = |value: Option<&'static str>| {
        let config =
            Config::parse(move |name| value.filter(|_| name == "COLDSEEK_STORAGE_READS_PER_5_MINUTES").map(Into::into));
        config.unwrap().limits.reads_per_window
    };
    assert_eq!((window(None), window(Some("900"))), (4_000, 900));
}
