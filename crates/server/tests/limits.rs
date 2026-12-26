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
    rate_limit::{Cost, Rate, RateLimiter, Rates},
};
use common::{App, Behave, Reply, VISITOR, app, app_with, from_visitor, request};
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

#[tokio::test]
async fn cache_skipping_searches_are_also_limited_in_total() {
    let app = app_with(Behave::Answer, |config| config.limits.rates.fresh_total = slow(4));
    assert_eq!(allowed(&app, true, |i| format!("203.0.113.{i}")).await, 4);
    assert_eq!(search_from(&app, "198.51.100.7", false).await.status, StatusCode::OK);
}

#[tokio::test]
async fn all_searches_together_are_limited_too() {
    let app = app_with(Behave::Answer, |config| config.limits.rates.search_total = slow(6));
    assert_eq!(allowed(&app, true, |i| format!("203.0.113.{i}")).await, 6);
    assert_eq!(search_from(&app, "198.51.100.7", false).await.status, StatusCode::TOO_MANY_REQUESTS);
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
    let rates = Rates {
        any: slow(1),
        search: slow(2),
        search_total: slow(1_000_000),
        fresh: slow(1),
        fresh_total: slow(1_000_000),
    };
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
