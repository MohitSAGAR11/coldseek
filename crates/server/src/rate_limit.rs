//! Per-caller request limits with a hard bound on memory. What all callers together
//! may cost is in `budget`.
//!
//! Each bucket is one timestamp: the moment it will be full again. A request
//! pushes that moment back, and is refused if it would land too far ahead (this
//! is GCRA, a token bucket without the counter).

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use crate::client_ip::ClientKey;

const SWEEP_EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
pub struct Rate {
    pub burst: u32,
    pub per_minute: u32,
}

#[derive(Debug, Clone)]
pub struct Rates {
    /// Every request, including ones that fail authentication.
    pub any: Rate,
    pub search: Rate,
    /// Searches that skip the cache. They count under `search` as well.
    pub fresh: Rate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cost {
    Any,
    Search,
    FreshSearch,
}

impl Cost {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Search => "search",
            Self::FreshSearch => "fresh_search",
        }
    }
}

impl Rate {
    fn interval(self) -> Duration {
        Duration::from_secs(60) / self.per_minute.max(1)
    }

    /// When the bucket would be full after one more request, or how long to wait.
    fn spend(self, full_at: Instant, now: Instant) -> Result<Instant, Duration> {
        let base = full_at.max(now);
        let ahead = base - now;
        let allowed = self.interval() * self.burst.saturating_sub(1);
        if ahead > allowed { Err(ahead - allowed) } else { Ok(base + self.interval()) }
    }
}

#[derive(Debug, Clone, Copy)]
struct Buckets {
    any: Instant,
    search: Instant,
    fresh: Instant,
}

impl Buckets {
    fn full(now: Instant) -> Self {
        Self { any: now, search: now, fresh: now }
    }
    /// A caller whose buckets are full is the same as one never seen.
    fn is_full(&self, now: Instant) -> bool {
        self.any <= now && self.search <= now && self.fresh <= now
    }
}

struct Table {
    clients: HashMap<ClientKey, Buckets>,
    /// Shared by callers that arrive while the table is full, so filling it up
    /// never earns anyone a fresh allowance.
    overflow: Buckets,
    last_sweep: Instant,
}

pub struct RateLimiter {
    rates: Rates,
    capacity: usize,
    table: Mutex<Table>,
}

impl RateLimiter {
    pub fn new(rates: Rates, capacity: usize) -> Self {
        let now = Instant::now();
        let table = Table { clients: HashMap::new(), overflow: Buckets::full(now), last_sweep: now };
        Self { rates, capacity, table: Mutex::new(table) }
    }

    /// Spends one request, or says how long to wait. A refused request costs
    /// nothing, so retrying doesn't extend the wait.
    pub fn check(&self, client: ClientKey, cost: Cost) -> Result<(), Duration> {
        self.check_at(client, cost, Instant::now())
    }

    pub fn check_at(&self, client: ClientKey, cost: Cost, now: Instant) -> Result<(), Duration> {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        table.make_room(self.capacity, &client, now);
        let known = table.clients.contains_key(&client);
        let tracked = known || table.clients.len() < self.capacity;
        let old = if tracked { table.clients.get(&client).copied() } else { Some(table.overflow) };
        let buckets = self.spend(old.unwrap_or_else(|| Buckets::full(now)), cost, now)?;
        if tracked {
            table.clients.insert(client, buckets);
        } else {
            table.overflow = buckets;
        }
        Ok(())
    }

    /// Every bucket has to allow the request before any of them is charged.
    fn spend(&self, old: Buckets, cost: Cost, now: Instant) -> Result<Buckets, Duration> {
        let rates = &self.rates;
        if cost == Cost::Any {
            return Ok(Buckets { any: rates.any.spend(old.any, now)?, ..old });
        }
        let search = rates.search.spend(old.search, now)?;
        let fresh = if cost == Cost::FreshSearch { rates.fresh.spend(old.fresh, now)? } else { old.fresh };
        Ok(Buckets { search, fresh, ..old })
    }

    pub fn tracked(&self) -> usize {
        self.table.lock().unwrap_or_else(PoisonError::into_inner).clients.len()
    }
}

impl Table {
    /// Forgets idle callers once the table is full. The scan is linear, so it
    /// runs at most once a second no matter how fast new addresses arrive.
    fn make_room(&mut self, capacity: usize, client: &ClientKey, now: Instant) {
        let crowded = self.clients.len() >= capacity && !self.clients.contains_key(client);
        if crowded && now.saturating_duration_since(self.last_sweep) >= SWEEP_EVERY {
            self.clients.retain(|_, buckets| !buckets.is_full(now));
            self.last_sweep = now;
        }
    }
}
