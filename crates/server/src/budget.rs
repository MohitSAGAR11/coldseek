//! What the server may use of the free plans it lives on, however often it restarts.
//!
//! Three things are free only up to a point: reads from object storage, bytes sent,
//! and bytes downloaded. Each can have a monthly cap, and an eighth of it for one
//! day.
//!
//! **A ledger in the bucket.** One small object per month holds what has been used.
//! Before the server uses anything it writes the next portion down there, with a
//! compare-and-swap, and then spends it from memory. So the caps hold through any
//! number of restarts and with several servers, and visitors can come all at once.
//!
//! **Nothing is counted per search.** The store counts every read and the kernel
//! every byte, for the whole process. A portion is a promise about how far those
//! counters may go. Failed, abandoned and concurrent searches, refused requests and
//! the owner's writes are all in them, once each. A search may start as long as the
//! counters are below that mark, and what it uses beyond it is added to the ledger
//! together with the next portion.
//!
//! **Restarts.** A clean stop gives back what is left of the portion. A crash loses
//! it, which wastes some of the cap but never exceeds it.
//!
//! **Five minutes.** Storage may also limit requests over minutes. That cap is kept
//! in memory only. If a restart forgets it, storage itself says no, see `meter`.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Datelike, Days, Months, NaiveDate, NaiveTime, Utc};
use coldseek_core::Error;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, UpdateVersion, path::Path};
use serde::{Deserialize, Serialize};

use crate::{meter::Meter, traffic::Traffic};

/// One bad day can't use up the month.
const DAYS_TO_USE_IT_UP: u64 = 8;
/// The first portion after a start is the least, because it is what a crash loses.
/// Later ones are as large as everything used since the start, so they become rare
/// under load, and waste is never more than use.
pub const LEAST_PORTION: Usage = Usage { reads: 500, sent: 500_000, fetched: 100_000_000 };
const LARGEST_PORTION: Usage = Usage { reads: 20_000, sent: 20_000_000, fetched: 1_000_000_000 };
/// Bytes sent beyond the portion before they are written down unasked. A flood of
/// refused requests never gets as far as asking.
const UNRECORDED: u64 = 1_000_000;
/// Two servers can disagree a few times in a row, but not for long.
const ATTEMPTS: u32 = 5;
const LEDGER_TIMEOUT: Duration = Duration::from_secs(5);
/// Reads are capped over this time, wherever it begins.
const WINDOW: Duration = Duration::from_secs(300);
/// Reads are assigned to steps of this length, so they count up to one step longer.
const WINDOW_STEP: Duration = Duration::from_secs(10);
/// How long an answer of "no" stands before the ledger is asked again.
const RECHECK_USED_UP: Duration = Duration::from_secs(60);
const RECHECK_UNAVAILABLE: Duration = Duration::from_secs(5);

/// Passed in, so that tests can reach the end of a month.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Objects and ranges read from storage.
    pub reads: u64,
    /// Bytes sent, to anyone.
    pub sent: u64,
    /// Bytes downloaded from storage.
    #[serde(default)]
    pub fetched: u64,
}

impl Usage {
    fn each(self, other: Self, f: impl Fn(u64, u64) -> u64) -> Self {
        Self {
            reads: f(self.reads, other.reads),
            sent: f(self.sent, other.sent),
            fetched: f(self.fetched, other.fetched),
        }
    }
    fn plus(self, other: Self) -> Self {
        self.each(other, u64::saturating_add)
    }
    fn minus(self, other: Self) -> Self {
        self.each(other, u64::saturating_sub)
    }
    fn is_below(self, mark: Self) -> bool {
        self.reads < mark.reads && self.sent < mark.sent && self.fetched < mark.fetched
    }
}

/// What this process has used so far, for whatever reason.
#[derive(Clone)]
pub struct Meters {
    pub storage: Meter,
    pub traffic: Arc<Traffic>,
}

impl Meters {
    fn now(&self) -> Usage {
        let reads = self.storage.reads.get();
        Usage { reads, sent: self.traffic.sent(reads), fetched: self.storage.fetched.get() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Day,
    Month,
}

/// Why an anonymous caller can't be served now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    UsedUp {
        period: Period,
        wait: Duration,
    },
    /// Storage has had enough requests for now.
    StorageBusy {
        wait: Duration,
    },
    /// The ledger can't be read or written, so nobody knows what is left.
    Unavailable {
        wait: Duration,
    },
}

/// One month, as stored. Holds numbers only, nothing about any visitor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    pub month: Usage,
    pub day: String,
    pub today: Usage,
}

impl Ledger {
    pub fn path(day: NaiveDate) -> Path {
        Path::from(format!("usage/{}.json", day.format("%Y-%m")))
    }

    fn opened_on(self, day: NaiveDate) -> Self {
        let day = day.to_string();
        if self.day == day { self } else { Self { month: self.month, day, today: Usage::default() } }
    }

    /// Moves the counters' mark from `from` to `to`. That can be back, to return
    /// what was written down but not used.
    fn moved(self, from: Usage, to: Usage) -> Self {
        let shift = |total: Usage| total.plus(to).minus(from);
        Self { month: shift(self.month), today: shift(self.today), ..self }
    }
}

#[derive(Default)]
struct Portion {
    day: Option<NaiveDate>,
    /// How far the counters may go. Everything up to here is in the ledger.
    mark: Usage,
    ledger: Ledger,
    refused: Option<(Reason, SystemTime)>,
    /// Ledgers sent since the last known outcome, with the mark each stands for.
    unsure: Vec<(Ledger, Usage)>,
}

impl Portion {
    fn may_land(&mut self, ledger: Ledger, mark: Usage) {
        if self.unsure.len() == ATTEMPTS as usize {
            self.unsure.remove(0);
        }
        self.unsure.push((ledger, mark));
    }

    /// The mark, if this ledger is one of ours whose outcome wasn't known.
    fn landed(&self, ledger: &Ledger) -> Option<Usage> {
        self.unsure.iter().find(|(sent, _)| sent == ledger).map(|(_, mark)| *mark)
    }
}

/// How many reads had been made at some moments of the last five minutes. The
/// oldest one is from just before that.
#[derive(Default)]
struct Recent(VecDeque<(SystemTime, u64)>);

impl Recent {
    fn note(&mut self, now: SystemTime, reads: u64) {
        // If the clock was set back, nothing may be from the future.
        self.0.iter_mut().for_each(|(at, _)| *at = (*at).min(now));
        if self.0.back().is_none_or(|(at, _)| age(*at, now) >= WINDOW_STEP) {
            self.0.push_back((now, reads));
        }
        while self.0.get(1).is_some_and(|(at, _)| age(*at, now) >= WINDOW) {
            self.0.pop_front();
        }
    }

    fn count(&self, reads: u64) -> u64 {
        self.0.front().map_or(0, |(_, before)| reads - before)
    }

    /// How long until fewer than `cap` are left in the window.
    fn wait(&self, now: SystemTime, reads: u64, cap: u64) -> Option<Duration> {
        if self.count(reads) < cap {
            return None;
        }
        let enough = self.0.iter().find(|(_, before)| reads - before < cap).or(self.0.back());
        enough.map(|(at, _)| WINDOW.saturating_sub(age(*at, now)).max(Duration::from_secs(1)))
    }
}

fn age(at: SystemTime, now: SystemTime) -> Duration {
    now.duration_since(at).unwrap_or_default()
}

#[derive(Debug, Clone, Copy)]
enum Reason {
    UsedUp(Period),
    Unavailable,
}

pub struct Budget {
    month: Usage,
    reads_per_window: u64,
    meters: Meters,
    clock: Clock,
    portion: Mutex<Portion>,
    recent: Mutex<Recent>,
    /// Held while the ledger is written, so that callers don't all do it at once.
    writing: tokio::sync::Mutex<()>,
}

impl Budget {
    pub fn new(month: Usage, reads_per_window: u64, meters: Meters, clock: Clock) -> Self {
        Self {
            month,
            reads_per_window,
            meters,
            clock,
            portion: Mutex::default(),
            recent: Mutex::default(),
            writing: tokio::sync::Mutex::default(),
        }
    }

    /// Whether an anonymous caller may be served. Usually answers from memory.
    pub async fn admit(&self, store: &dyn ObjectStore) -> Result<(), Refusal> {
        if let Some(answer) = self.known_answer() {
            return answer;
        }
        let _writing = self.writing.lock().await;
        // Whoever had the lock before may have written it for us.
        if let Some(answer) = self.known_answer() {
            return answer;
        }
        let used = self.meters.now();
        let portion = used.each(LEAST_PORTION, u64::max).each(LARGEST_PORTION, u64::min);
        self.write(store, portion).await;
        self.known_answer().unwrap_or(Err(Refusal::Unavailable { wait: RECHECK_UNAVAILABLE }))
    }

    /// Notes the time, and writes down what was used beyond the last portion if
    /// that has become much. To be called every few seconds.
    pub async fn catch_up(&self, store: &dyn ObjectStore) {
        let _ = self.window_wait();
        let mark = self.portion().mark;
        if self.meters.now().sent.saturating_sub(mark.sent) >= UNRECORDED {
            let _ = self.admit(store).await;
        }
    }

    /// Returns what is left of the portion. For a clean stop.
    pub async fn give_back(&self, store: &dyn ObjectStore) {
        let _writing = self.writing.lock().await;
        self.write(store, Usage::default()).await;
    }

    /// What is left of each cap, once the ledger has been read.
    pub fn left(&self) -> Option<[(Period, Usage); 2]> {
        let used = self.meters.now();
        let portion = self.portion();
        portion.day?;
        // Used, and not only written down.
        let left = |cap: Usage, written: Usage| cap.minus(written.plus(used).minus(portion.mark));
        let Ledger { month, today, .. } = &portion.ledger;
        Some([(Period::Day, left(self.day(), *today)), (Period::Month, left(self.month, *month))])
    }

    /// Reads left in the current five minutes.
    pub fn left_in_window(&self) -> u64 {
        let recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        self.reads_per_window.saturating_sub(recent.count(self.meters.storage.reads.get()))
    }

    fn window_wait(&self) -> Option<Duration> {
        let (now, reads) = ((self.clock)(), self.meters.storage.reads.get());
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        recent.note(now, reads);
        recent.wait(now, reads, self.reads_per_window)
    }

    fn day(&self) -> Usage {
        self.month.each(Usage::default(), |month, _| month / DAYS_TO_USE_IT_UP)
    }

    fn portion(&self) -> MutexGuard<'_, Portion> {
        self.portion.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` if the ledger has to be asked.
    fn known_answer(&self) -> Option<Result<(), Refusal>> {
        if let Some(wait) = self.meters.storage.pause().max(self.window_wait()) {
            return Some(Err(Refusal::StorageBusy { wait }));
        }
        let now = (self.clock)();
        let portion = self.portion();
        if let Some((reason, until)) = portion.refused
            && now < until
        {
            return Some(Err(reason.refusal(now, until)));
        }
        let has_some = portion.day == Some(date(now)) && self.meters.now().is_below(portion.mark);
        has_some.then_some(Ok(()))
    }

    /// Writes down everything used so far and `portion` more, as far as the caps
    /// allow. What it finds out is left for `known_answer`.
    async fn write(&self, store: &dyn ObjectStore, portion: Usage) {
        let moving = self.move_mark(store, portion);
        let moved = tokio::time::timeout(LEDGER_TIMEOUT, moving).await;
        let reason = match moved.unwrap_or_else(|_| Err(Error::Storage("the ledger took too long".into()))) {
            Ok(None) => return,
            Ok(Some(period)) => Reason::UsedUp(period),
            Err(error) => {
                tracing::error!(%error, "the ledger of the budget is out of reach");
                Reason::Unavailable
            }
        };
        self.portion().refused = Some((reason, (self.clock)() + reason.recheck_after()));
    }

    /// Returns the period whose cap is reached, if one is.
    ///
    /// If a write fails, or its outcome is unknown, the portion is not used. The next
    /// call sees whether it is there after all. At worst the ledger then holds more
    /// than was used, never less.
    async fn move_mark(&self, store: &dyn ObjectStore, portion: Usage) -> Result<Option<Period>, Error> {
        let day = date((self.clock)());
        let used = self.meters.now();
        let (last_day, mark) = {
            let portion = self.portion();
            (portion.day, portion.mark)
        };
        // Yesterday's portion ends with yesterday. What was used beyond it is today's.
        let mut from = if last_day == Some(day) { mark } else { mark.each(used, u64::min) };
        for _ in 0..ATTEMPTS {
            let (ledger, version) = read(store, day).await?;
            from = self.portion().landed(&ledger).unwrap_or(from);
            let left = |cap: Usage, written: Usage| from.plus(cap.minus(written));
            let (today, month) = (left(self.day(), ledger.today), left(self.month, ledger.month));
            // At least what is used already. That can't be undone.
            let to = used.plus(portion).each(today, u64::min).each(month, u64::min).each(used, u64::max);
            let next = ledger.clone().moved(from, to);
            if next != ledger {
                self.portion().may_land(next.clone(), to);
                if !replace(store, day, &next, version).await? {
                    self.portion().unsure.pop();
                    continue;
                }
            }
            *self.portion() = Portion { day: Some(day), mark: to, ledger: next, refused: None, unsure: Vec::new() };
            let reached = if used.is_below(month) { Period::Day } else { Period::Month };
            return Ok((!used.is_below(to)).then_some(reached));
        }
        Err(Error::Conflict("the ledger kept changing".into()))
    }
}

impl Reason {
    fn recheck_after(self) -> Duration {
        match self {
            Self::UsedUp(_) => RECHECK_USED_UP,
            Self::Unavailable => RECHECK_UNAVAILABLE,
        }
    }

    fn refusal(self, now: SystemTime, until: SystemTime) -> Refusal {
        match self {
            Self::UsedUp(period) => Refusal::UsedUp { period, wait: rest_of(period, now) },
            Self::Unavailable => Refusal::Unavailable { wait: until.duration_since(now).unwrap_or_default() },
        }
    }
}

fn date(time: SystemTime) -> NaiveDate {
    DateTime::<Utc>::from(time).date_naive()
}

fn rest_of(period: Period, now: SystemTime) -> Duration {
    let today = date(now);
    let next = match period {
        Period::Day => today.checked_add_days(Days::new(1)),
        Period::Month => today.with_day(1).and_then(|first| first.checked_add_months(Months::new(1))),
    };
    let next = next.unwrap_or(today).and_time(NaiveTime::MIN).and_utc();
    SystemTime::from(next).duration_since(now).unwrap_or_default()
}

type Version = Option<UpdateVersion>;

/// The ledger of the month, or an empty one if there is none yet.
async fn read(store: &dyn ObjectStore, day: NaiveDate) -> Result<(Ledger, Version), Error> {
    let found = match store.get(&Ledger::path(day)).await {
        Ok(found) => found,
        Err(object_store::Error::NotFound { .. }) => return Ok((Ledger::default().opened_on(day), None)),
        Err(error) => return Err(Error::storage(error)),
    };
    let version = UpdateVersion { e_tag: found.meta.e_tag.clone(), version: found.meta.version.clone() };
    let bytes = found.bytes().await.map_err(Error::storage)?;
    let ledger: Ledger = serde_json::from_slice(&bytes).map_err(|e| Error::corrupt(format!("the ledger: {e}")))?;
    Ok((ledger.opened_on(day), Some(version)))
}

/// `false` if another server was faster.
async fn replace(store: &dyn ObjectStore, day: NaiveDate, ledger: &Ledger, old: Version) -> Result<bool, Error> {
    let text = serde_json::to_vec(ledger).map_err(Error::storage)?;
    let mode = old.map_or(PutMode::Create, PutMode::Update);
    match store.put_opts(&Ledger::path(day), text.into(), mode.into()).await {
        Ok(_) => Ok(true),
        Err(object_store::Error::Precondition { .. } | object_store::Error::AlreadyExists { .. }) => Ok(false),
        Err(error) => Err(Error::storage(error)),
    }
}
