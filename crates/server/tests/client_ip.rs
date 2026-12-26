//! Which address counts as the caller. The chains are the ones observed on
//! Render: `<forged>, <client>, <Cloudflare edge>, <Render 10.x>`.

use axum::http::HeaderMap;
use coldseek_server::client_ip::ClientKey;

const RENDER: &str = "10.0.0.1";
const LOCAL: &str = "127.0.0.1";

fn identify(peer: &str, forwarded: &[&str]) -> ClientKey {
    let mut headers = HeaderMap::new();
    for value in forwarded {
        headers.append("x-forwarded-for", value.parse().unwrap());
    }
    ClientKey::identify(peer.parse().unwrap(), &headers)
}

fn key(ip: &str) -> ClientKey {
    ClientKey::new(ip.parse().unwrap())
}

#[test]
fn the_visitor_is_found_however_many_hops_are_listed() {
    for chain in [
        "203.0.113.5, 172.71.3.4, 10.21.3.4",
        "203.0.113.5, 172.71.3.4",
        "203.0.113.5",
        "203.0.113.5,172.71.3.4,10.21.3.4,10.1.1.1",
        "203.0.113.5:4711, 172.71.3.4:80",
    ] {
        for peer in [RENDER, LOCAL, "::1", "::ffff:10.0.0.1"] {
            assert_eq!(identify(peer, &[chain]), key("203.0.113.5"), "{peer} {chain}");
        }
    }
}

#[test]
fn entries_the_client_sent_are_ignored() {
    for forged in ["1.2.3.4", "1.2.3.4, 10.9.9.9", "172.71.3.4", "1.2.3.4, 172.71.3.4, 10.0.0.9", "junk", ",,,", "::1"]
    {
        let chain = format!("{forged}, 203.0.113.5, 172.71.3.4, 10.21.3.4");
        assert_eq!(identify(RENDER, &[&chain]), key("203.0.113.5"), "{forged}");
        let split = identify(RENDER, &[forged, "203.0.113.5, 172.71.3.4", "10.21.3.4"]);
        assert_eq!(split, key("203.0.113.5"), "{forged} in its own header");
    }
}

#[test]
fn a_visitor_with_a_cloudflare_address_cannot_forge_another() {
    let warp = "104.28.5.6";
    let chain = format!("1.2.3.4, {warp}, 172.71.3.4, 10.21.3.4");
    assert_eq!(identify(RENDER, &[&chain]), key(warp));
}

#[test]
fn a_direct_connection_is_identified_by_its_socket() {
    assert_eq!(identify("198.51.100.7", &["1.2.3.4, 172.71.3.4"]), key("198.51.100.7"));
    assert_eq!(identify("198.51.100.7", &[]), key("198.51.100.7"));
}

#[test]
fn without_a_usable_entry_everyone_shares_a_proxy_address() {
    assert_eq!(identify(RENDER, &[]), key(RENDER));
    assert_eq!(identify(RENDER, &["junk"]), key(RENDER));
    assert_eq!(identify(RENDER, &["10.5.5.5"]), key(RENDER));
    assert_eq!(identify(RENDER, &["junk, 172.71.3.4"]), key("172.71.3.4"));
}

#[test]
fn ipv6_visitors_are_grouped_by_network() {
    let chain = |ip: &str| identify(RENDER, &[&format!("{ip}, 2606:4700::1, 10.21.3.4")]);
    assert_eq!(chain("2001:db8:1:2::1"), chain("2001:db8:1:2:ffff:ffff:ffff:ffff"));
    assert_ne!(chain("2001:db8:1:2::1"), chain("2001:db8:1:3::1"));
    assert_eq!(chain("::ffff:203.0.113.5"), key("203.0.113.5"));
}
