//! Rate limits as a visitor meets them, and the limiter's own bounds.

mod common;

use std::{
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};

use axum::http::{Method, StatusCode};
use coldseek_server::{
    Limits,
    client_ip::ClientKey,
    rate_limit::{Cost, Rate, RateLimiter, Rates, SentRate},
    traffic::SENT_PER_READ,
};
use common::{App, Behave, Reply, TRACED, VISITOR, app, app_with, from_visitor, request};
use serde_json::json;

const SEARCH: &str = "/v1/ns/arxiv/search";

fn body(fresh: bool) -> String {
    json!({"query": "q", "mode": "text", "fresh": fresh}).to_string()
}

async fn search_from(app: &App, forwarded: &str, fresh: bool) -> Reply {
    app.send(from_visitor(forwarded, Method::POST, SEARCH, body(fresh))).await
}

async fn allowed(app: &App, fresh: bool, forwarded: impl Fn(usize) -> String) -> usize {
    let mut count = 0;
    for i in 0..200 {
        let reply = search_from(app, &forwarded(i), fresh).await;
        count += usize::from(reply.status == StatusCode::OK);
    }
    count
}

fn slow(burst: u32) -> Rate {
    Rate { burst, per_minute: 1 }
}

#[tokio::test]
async fn a_visitor_over_the_limit_is_told_when_to_come_back() {
    let app = app_with(Behave::Answer, |config| config.limits.rates.search = slow(2));
    for _ in 0..2 {
        assert_eq!(search_from(&app, VISITOR, false).await.status, StatusCode::OK);
    }
    let refused = search_from(&app, VISITOR, false).await;
    assert_eq!((refused.status, refused.code().as_str()), (StatusCode::TOO_MANY_REQUESTS, "rate_limited"));
    let wait: u64 = refused.header("retry-after").unwrap().parse().unwrap();
    assert!((1..=60).contains(&wait), "{wait}");
    assert_eq!(search_from(&app, "198.51.100.7", false).await.status, StatusCode::OK);
    assert_eq!(app.engine.searches.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn forged_forwarding_entries_do_not_buy_more_searches() {
    let app = app_with(Behave::Answer, |config| config.limits.rates.search = slow(3));
    let forged = |i: usize| format!("192.0.2.{i}, 10.9.9.{i}, 172.68.0.{i}, {VISITOR}");
    assert_eq!(allowed(&app, false, forged).await, 3);
    assert_eq!(app.state.limiter().tracked(), 1);
}

#[tokio::test]
async fn cache_skipping_searches_have_a_stricter_limit() {
    let app = app_with(Behave::Answer, |config| {
        config.limits.rates.any = slow(1_000);
        config.limits.rates.search = slow(10);
        config.limits.rates.fresh = slow(2);
    });
    assert_eq!(allowed(&app, true, |_| VISITOR.into()).await, 2);
    // The 2 fresh ones counted here too, and the refused ones cost nothing.
    assert_eq!(allowed(&app, false, |_| VISITOR.into()).await, 8);
}

/// Statistics ask storage for the same things a search does.
#[tokio::test]
async fn statistics_count_as_searches() {
    let app = app_with(Behave::Answer, |config| config.limits.rates.search = slow(2));
    let mut statuses = Vec::new();
    for _ in 0..3 {
        statuses.push(app.send(request(Method::GET, "/v1/ns/arxiv/stats", "")).await.status);
    }
    assert_eq!(statuses, [StatusCode::OK, StatusCode::OK, StatusCode::TOO_MANY_REQUESTS]);
    assert_eq!(search_from(&app, VISITOR, false).await.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn the_shipped_defaults_are_stricter_for_fresh() {
    let rates = Limits::default().rates;
    assert!(rates.fresh.burst < rates.search.burst && rates.fresh.per_minute < rates.search.per_minute);
    let app = app();
    assert_eq!(allowed(&app, true, |_| VISITOR.into()).await, rates.fresh.burst as usize);
}

#[tokio::test]
async fn guessing_tokens_is_rate_limited() {
    let app = app_with(Behave::Answer, |config| config.limits.rates.any = slow(5));
    let mut statuses = Vec::new();
    for _ in 0..6 {
        statuses.push(app.send(request(Method::POST, "/v1/admin/cache/drop", "")).await.status);
    }
    assert_eq!(statuses[..5], [StatusCode::UNAUTHORIZED; 5]);
    assert_eq!(statuses[5], StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn health_checks_are_never_limited() {
    let app = app_with(Behave::Answer, |config| config.limits.rates.any = slow(1));
    for _ in 0..50 {
        assert_eq!(app.send(request(Method::GET, "/healthz", "")).await.status, StatusCode::OK);
    }
}

fn address(i: u32) -> ClientKey {
    ClientKey::new(IpAddr::V4(Ipv4Addr::from_bits(0x5000_0000 + i)))
}

fn limiter(capacity: usize) -> RateLimiter {
    let sent = SentRate { burst: 1_000, per_minute: 60 };
    let rates = Rates { any: slow(1), search: slow(2), fresh: slow(1), sent };
    RateLimiter::new(rates, capacity)
}

#[test]
fn a_bucket_refills_with_time() {
    let limiter = limiter(10);
    let start = Instant::now();
    let at = |seconds| limiter.check_at(address(1), Cost::Search, start + Duration::from_secs(seconds));
    assert_eq!([at(0), at(0)], [Ok(()); 2]);
    assert_eq!(at(0), Err(Duration::from_secs(60)));
    assert_eq!(at(45), Err(Duration::from_secs(15)));
    assert_eq!(at(60), Ok(()));
    assert!(at(60).is_err());
    assert_eq!([at(1000), at(1000)], [Ok(()); 2]);
    assert!(at(1000).is_err());
}

/// What a search costs is known only afterwards. So the last one may go over, and
/// the caller waits until that is paid off.
#[test]
fn a_caller_who_used_much_waits_until_it_is_paid_off() {
    let limiter = limiter(10);
    let start = Instant::now();
    let ask = |client, seconds| limiter.check_at(address(client), Cost::Search, start + Duration::from_secs(seconds));
    limiter.charge_at(address(1), 999, start);
    assert_eq!(ask(1, 0), Ok(()));
    limiter.charge_at(address(1), 301, start);
    assert_eq!(ask(1, 0), Err(Duration::from_secs(300)));
    assert_eq!(ask(2, 0), Ok(()), "others don't pay for it");
    assert_eq!(ask(1, 299), Err(Duration::from_secs(1)));
    assert_eq!(ask(1, 300), Ok(()));
    limiter.charge_at(address(3), u64::MAX, start);
    assert!(ask(3, 1_000_000).is_err());
}

/// Whoever has a /48 could otherwise use a new /64 for each request.
#[test]
fn an_ipv6_network_has_twice_the_allowance_of_one_visitor() {
    let limiter = limiter(100);
    let start = Instant::now();
    let v6 = |ip: &str| ClientKey::new(ip.parse().unwrap());
    let ask = |ip: &str, cost| limiter.check_at(v6(ip), cost, start);
    limiter.charge_at(v6("2001:db8:1::1"), 1_500, start);
    assert!(ask("2001:db8:1::1", Cost::Any).is_err());
    assert_eq!(ask("2001:db8:1:7::1", Cost::Any), Ok(()), "a neighbour has an allowance of its own");
    limiter.charge_at(v6("2001:db8:1:7::1"), 700, start);
    for cost in [Cost::Any, Cost::Search] {
        assert_eq!(ask("2001:db8:1:8::1", cost), Err(Duration::from_secs(100)));
        assert_eq!(ask("2001:db8:2:8::1", cost), Ok(()), "another network");
    }
    assert_eq!(ask("2001:db8:1:8::1", Cost::Owner), Ok(()));
}

/// A real visitor tries about 20 different searches in a few minutes. Someone who
/// never stops must leave most of the day's share to others.
#[test]
fn a_visitor_can_try_the_demo_but_not_use_it_up() {
    let limits = Limits::default();
    let sent = limits.rates.sent;
    let new_search = 50 * SENT_PER_READ + 16_000;
    assert!(sent.burst / new_search >= 30, "{}", sent.burst / new_search);
    let all_day = sent.burst + sent.per_minute * 24 * 60;
    let shared = limits.per_month.sent / 8;
    assert!(all_day <= shared / 4, "{all_day} of {shared}");
}

#[tokio::test]
async fn searches_and_replies_count_against_the_visitor() {
    // Room for one search, whichever way it goes.
    let ready = |behave| {
        app_with(behave, |config| config.limits.rates.sent = SentRate { burst: u64::from(TRACED), per_minute: 1 })
    };
    let hung_up = ready(Behave::Take(Duration::from_millis(100)));
    let one = search_from(&hung_up, VISITOR, false);
    assert!(tokio::time::timeout(Duration::from_millis(20), one).await.is_err());
    tokio::time::sleep(Duration::from_millis(150)).await;
    let failed = ready(Behave::Fail(|| coldseek_core::Error::Storage("x".into())));
    assert_eq!(search_from(&failed, VISITOR, false).await.status, StatusCode::INTERNAL_SERVER_ERROR);
    let answered = ready(Behave::Answer);
    assert_eq!(search_from(&answered, VISITOR, false).await.status, StatusCode::OK);
    for app in [hung_up, failed, answered] {
        assert_eq!(search_from(&app, VISITOR, false).await.code(), "rate_limited");
        assert_eq!(app.send(request(Method::GET, "/v1/ns/arxiv/stats", "")).await.code(), "rate_limited");
        assert_ne!(search_from(&app, "198.51.100.7", false).await.status, StatusCode::TOO_MANY_REQUESTS);
    }
}

#[test]
fn a_flood_of_addresses_cannot_grow_the_table() {
    let limiter = limiter(1_000);
    let now = Instant::now();
    let granted = (0..200_000).filter(|i| limiter.check_at(address(*i), Cost::Search, now).is_ok()).count();
    assert_eq!(limiter.tracked(), 1_000);
    // Everyone past the thousandth shares one bucket, which allows two.
    assert_eq!(granted, 1_002);
}

#[test]
fn a_full_table_keeps_active_callers_and_forgets_idle_ones() {
    let limiter = limiter(2);
    let start = Instant::now();
    let later = |seconds| start + Duration::from_secs(seconds);
    limiter.check_at(address(1), Cost::Search, start).unwrap();
    limiter.check_at(address(2), Cost::Search, later(50)).unwrap();
    limiter.check_at(address(2), Cost::Search, later(50)).unwrap();
    // At 70 s the first caller's bucket is full again, the second's is not.
    limiter.check_at(address(3), Cost::Search, later(70)).unwrap();
    assert_eq!(limiter.tracked(), 2);
    assert!(limiter.check_at(address(2), Cost::Search, later(70)).is_err());
}
