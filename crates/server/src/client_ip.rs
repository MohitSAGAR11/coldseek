//! Works out who is calling, for rate limiting.
//!
//! On Render a request passes Cloudflare, then Render's own balancer. Each hop
//! appends the address it received the connection from, so the header arrives as
//!
//! `<anything the client sent>, <client>, <Cloudflare edge>, <Render 10.x hop>`
//!
//! Render doesn't document this and doesn't strip what the client sent. The
//! order above comes from tests other people published against live services
//! (github.com/johnbeynon/header-test is one). So the leftmost entry is
//! attacker-controlled, and only entries written by the proxies can be trusted.
//!
//! Reports differ on how many hops appear, so counting from the right would be
//! fragile: one hop too few puts every visitor in one bucket, one too many
//! trusts a forged address. This walks from the socket address leftwards by
//! range instead: it skips private addresses, then at most one Cloudflare
//! address. The entry after that was written by Cloudflare and is the client.
//!
//! Only one Cloudflare hop is skipped because visitors can have Cloudflare
//! addresses themselves (WARP). Skipping theirs too would land on whatever they
//! forged. If the header ever arrives without the edge entry, WARP visitors
//! alone could evade the per-address limits; the global limits still apply.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::http::HeaderMap;

const FORWARDED_FOR: &str = "x-forwarded-for";

/// From https://www.cloudflare.com/ips-v4, read 2026-12-27.
const CLOUDFLARE_V4: [(Ipv4Addr, u32); 15] = [
    (Ipv4Addr::new(173, 245, 48, 0), 20),
    (Ipv4Addr::new(103, 21, 244, 0), 22),
    (Ipv4Addr::new(103, 22, 200, 0), 22),
    (Ipv4Addr::new(103, 31, 4, 0), 22),
    (Ipv4Addr::new(141, 101, 64, 0), 18),
    (Ipv4Addr::new(108, 162, 192, 0), 18),
    (Ipv4Addr::new(190, 93, 240, 0), 20),
    (Ipv4Addr::new(188, 114, 96, 0), 20),
    (Ipv4Addr::new(197, 234, 240, 0), 22),
    (Ipv4Addr::new(198, 41, 128, 0), 17),
    (Ipv4Addr::new(162, 158, 0, 0), 15),
    (Ipv4Addr::new(104, 16, 0, 0), 13),
    (Ipv4Addr::new(104, 24, 0, 0), 14),
    (Ipv4Addr::new(172, 64, 0, 0), 13),
    (Ipv4Addr::new(131, 0, 72, 0), 22),
];

/// From https://www.cloudflare.com/ips-v6, read 2026-12-27.
const CLOUDFLARE_V6: [(Ipv6Addr, u32); 7] = [
    (Ipv6Addr::new(0x2400, 0xcb00, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2803, 0xf800, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2405, 0xb500, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2405, 0x8100, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2a06, 0x98c0, 0, 0, 0, 0, 0, 0), 29),
    (Ipv6Addr::new(0x2c0f, 0xf248, 0, 0, 0, 0, 0, 0), 32),
];

/// What the rate limiter counts by. An IPv6 customer controls a whole /64, so
/// counting single addresses would let one machine look like billions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientKey {
    first: IpAddr,
    bits: u32,
}

impl ClientKey {
    pub fn new(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V6(v6) => Self::block(v6, 64),
            v4 => Self { first: v4, bits: 32 },
        }
    }

    fn block(ip: Ipv6Addr, bits: u32) -> Self {
        Self { first: IpAddr::V6(Ipv6Addr::from_bits(ip.to_bits() & (u128::MAX << (128 - bits)))), bits }
    }

    /// The /48 an IPv6 caller is in. One customer can have all of it, which is
    /// 65,536 callers. But it can also be thousands of phones, so it is counted
    /// besides the /64 and not instead.
    pub fn network(self) -> Option<Self> {
        match self.first {
            IpAddr::V6(first) => Some(Self::block(first, 48)),
            IpAddr::V4(_) => None,
        }
    }

    /// `peer` is the address of the socket itself.
    pub fn identify(peer: IpAddr, headers: &HeaderMap) -> Self {
        Self::new(client_address(peer.to_canonical(), headers))
    }
}

fn client_address(peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let mut nearest = peer;
    let mut passed_cloudflare = false;
    let mut entries = forwarded_from_right(headers);
    loop {
        if is_cloudflare(nearest) && !passed_cloudflare {
            passed_cloudflare = true;
        } else if passed_cloudflare || !is_private(nearest) {
            return nearest;
        }
        // Running out, or hitting text that is not an address, leaves only
        // proxies. Falling back to one of them shares a bucket, which is safe.
        match entries.next() {
            Some(Some(ip)) => nearest = ip,
            _ if passed_cloudflare => return nearest,
            _ => return peer,
        }
    }
}

/// Header entries from last to first. `None` marks one that isn't an address.
fn forwarded_from_right(headers: &HeaderMap) -> impl Iterator<Item = Option<IpAddr>> {
    let values: Vec<_> = headers.get_all(FORWARDED_FOR).iter().collect();
    values.into_iter().rev().flat_map(|value| value.as_bytes().rsplit(|b| *b == b',')).map(parse)
}

fn parse(entry: &[u8]) -> Option<IpAddr> {
    let text = std::str::from_utf8(entry).ok()?.trim();
    let ip = text.parse::<IpAddr>().or_else(|_| text.parse::<SocketAddr>().map(|addr| addr.ip()));
    ip.ok().map(|ip| ip.to_canonical())
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let carrier_nat = in_v4(v4, Ipv4Addr::new(100, 64, 0, 0), 10);
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || carrier_nat
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

fn is_cloudflare(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => CLOUDFLARE_V4.iter().any(|(net, bits)| in_v4(v4, *net, *bits)),
        IpAddr::V6(v6) => {
            CLOUDFLARE_V6.iter().any(|(net, bits)| (v6.to_bits() ^ net.to_bits()).leading_zeros() >= *bits)
        }
    }
}

fn in_v4(ip: Ipv4Addr, net: Ipv4Addr, bits: u32) -> bool {
    (ip.to_bits() ^ net.to_bits()).leading_zeros() >= bits
}
