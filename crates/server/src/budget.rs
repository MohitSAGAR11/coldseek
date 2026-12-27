//! A limit on what anonymous callers can make object storage cost.
//!
//! It counts storage reads and not searches, because one search costs anything
//! from 4 reads, when it repeats another, to about 200. The allowance refills at
//! a steady rate, the monthly number spread over the month.
//!
//! **Restarts.** The allowance lives in memory, so a restart fills it up again.
//! The free host stops the server after 15 minutes without a request and starts
//! it for the next one, which a caller can use to get a full allowance at will.
//! So a full allowance is less than what those 15 minutes would have earned, and
//! waiting for a restart never pays. Restarts that nobody has to wait for, such
//! as deploys and crashes, do add up to one allowance each.
//!
//! **Unknown costs.** What a search costs is known only when it is done. Until
//! then it holds `RESERVE` reads, which bounds what can be running at once. If it
//! turns out to cost more, the allowance goes into debt and the next caller waits
//! for longer.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use prometheus_client::metrics::counter::Counter;

/// The most expensive searches the limits allow cost up to 196 reads on 100,000
/// papers in one segment, over 450 queries at various settings.
pub const RESERVE: u64 = 200;
const LONGEST_MONTH: Duration = Duration::from_secs(31 * 24 * 60 * 60);
/// What a full allowance takes to earn. The 5 minutes left of the 15 that a
/// restart takes are for searches that cost more than `RESERVE` just before it.
const TIME_TO_FILL: Duration = Duration::from_secs(10 * 60);
/// With less, a full allowance wouldn't cover a single search.
pub const MIN_READS_PER_MONTH: u64 = RESERVE * (LONGEST_MONTH.as_secs() / TIME_TO_FILL.as_secs());

/// The arithmetic, without a clock of its own.
#[derive(Debug, Clone, Copy)]
pub struct Allowance {
    /// The time one read takes to earn.
    interval: Duration,
    capacity: u64,
    /// When it will be full again if nothing more is spent. This is the balance.
    full_at: Instant,
    /// Held by calls that are still running.
    reserved: u64,
}

impl Allowance {
    pub fn new(reads_per_month: u64, now: Instant) -> Self {
        let nanos = LONGEST_MONTH.as_nanos() / u128::from(reads_per_month.max(1));
        let interval = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX).max(1));
        let capacity = reads_per_month / (LONGEST_MONTH.as_secs() / TIME_TO_FILL.as_secs());
        Self { interval, capacity, full_at: now, reserved: 0 }
    }

    /// Below 0 while in debt.
    pub fn available(&self, now: Instant) -> i64 {
        let owed = self.full_at.saturating_duration_since(now).as_nanos().div_ceil(self.interval.as_nanos());
        signed(self.capacity).saturating_sub(signed(owed)).saturating_sub(signed(self.reserved))
    }

    /// Holds `RESERVE` reads for a call, or says how long they take to earn.
    pub fn reserve(self, now: Instant) -> Result<Self, Duration> {
        let missing = signed(RESERVE).saturating_sub(self.available(now));
        match u64::try_from(missing) {
            Ok(missing) if missing > 0 => Err(self.time_to_earn(missing)),
            _ => Ok(Self { reserved: self.reserved + RESERVE, ..self }),
        }
    }

    /// Ends a call: gives back what it held and charges what it used.
    pub fn settle(self, reads: u64, now: Instant) -> Self {
        let full_at = self.full_at.max(now) + self.time_to_earn(reads);
        Self { full_at, reserved: self.reserved.saturating_sub(RESERVE), ..self }
    }

    fn time_to_earn(&self, reads: u64) -> Duration {
        self.interval.saturating_mul(u32::try_from(reads).unwrap_or(u32::MAX))
    }
}

fn signed(reads: impl TryInto<i64>) -> i64 {
    reads.try_into().unwrap_or(i64::MAX)
}

/// The allowance that all callers share.
pub struct StorageBudget {
    allowance: Mutex<Allowance>,
    /// Every read this process makes, for whatever reason.
    meter: Counter,
}

impl StorageBudget {
    pub fn new(reads_per_month: u64, meter: Counter) -> Self {
        Self { allowance: Mutex::new(Allowance::new(reads_per_month, Instant::now())), meter }
    }

    /// Must come before the call it is for, and be settled after it.
    pub fn reserve(self: &Arc<Self>) -> Result<Reservation, Duration> {
        let mut allowance = self.lock();
        *allowance = allowance.reserve(Instant::now())?;
        Ok(Reservation { budget: Arc::clone(self), metered_before: self.meter.get(), cost: None })
    }

    pub fn available(&self) -> i64 {
        self.lock().available(Instant::now())
    }

    fn settle(&self, reads: u64) {
        let mut allowance = self.lock();
        *allowance = allowance.settle(reads, Instant::now());
    }

    fn lock(&self) -> MutexGuard<'_, Allowance> {
        self.allowance.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reads held for one call.
///
/// If it is dropped without being settled, the call failed, timed out, panicked
/// or lost its caller. Nobody knows then what it cost, and reads it started may
/// still be running, so it is charged everything it held, or more if the meter
/// saw more.
#[must_use]
pub struct Reservation {
    budget: Arc<StorageBudget>,
    metered_before: u64,
    cost: Option<u64>,
}

impl Reservation {
    /// For a call that reports what it read.
    pub fn settle(mut self, reads: u64) {
        self.cost = Some(reads);
    }

    /// For a call that is over but doesn't report what it read. The meter can't
    /// tell calls apart, so this includes what others read meanwhile: sometimes
    /// too much, never too little.
    pub fn settle_by_meter(mut self) {
        self.cost = Some(self.metered());
    }

    fn metered(&self) -> u64 {
        self.budget.meter.get().saturating_sub(self.metered_before)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.settle(self.cost.unwrap_or_else(|| self.metered().max(RESERVE)));
    }
}
