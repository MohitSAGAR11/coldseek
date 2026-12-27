//! Decides whether a history is linearizable.
//!
//! The whole collection is treated as one object. That is stricter than one
//! register per document: a batch must appear at once, and a search must show all
//! documents as they were at a single moment.
//!
//! The search follows Wing and Gong, with Lowe's memory of visited states. What
//! keeps it small is that every version is written once. A read that fits the
//! current state can always go first, since it changes nothing, so only writes
//! branch. A write may not replace a version that some read has yet to see, for it
//! will never return. And a write of unknown outcome is worth placing only if a
//! later read can tell.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::history::{Call, History, Key, MAX_KEYS, Op, Reply, Version};

const WORDS: usize = 8;
const MAX_OPS: usize = WORDS * 64;
const MAX_STATES: usize = 500_000;

/// 0 means that the document is not there.
type State = [Version; MAX_KEYS];
type Done = [u64; WORDS];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Linearizable,
    Violation(String),
    /// The search was cut short. Never counted as a pass.
    Undecided,
}

struct Problem<'a> {
    ops: Vec<&'a Op>,
    /// The reads that saw each version.
    readers: HashMap<Version, Vec<usize>>,
    /// The reads that found each document missing.
    absences: [Vec<usize>; MAX_KEYS],
    counts: Vec<usize>,
}

struct Search {
    seen: HashSet<(Done, State)>,
    /// The operations nothing could be placed before, at the deepest point.
    stuck: (usize, Vec<usize>),
}

pub fn check(history: &History) -> Verdict {
    match (explainable(history), out_of_order(history)) {
        (Verdict::Linearizable, Some(problem)) => Verdict::Violation(problem),
        (verdict, _) => verdict,
    }
}

fn explainable(history: &History) -> Verdict {
    let relevant = || history.ops.iter().filter(|op| op.is_certain() || op.is_write());
    let observed = observed(history);
    let seen = |op: &&Op| match &op.call {
        Call::Upsert(docs) | Call::Load(docs) => op.is_certain() || docs.values().any(|v| observed.contains(v)),
        _ => true,
    };
    match solve(relevant().filter(seen).collect()) {
        // A count can depend on a write that no read ever showed.
        Verdict::Violation(_) => match solve(relevant().collect()) {
            Verdict::Violation(why) => Verdict::Violation(explain(history, why)),
            other => other,
        },
        other => other,
    }
}

fn observed(history: &History) -> BTreeSet<Version> {
    let found = |op: &Op| match &op.reply {
        Some(Reply::Found(docs)) => docs.values().copied().collect(),
        _ => vec![],
    };
    history.ops.iter().flat_map(found).collect()
}

/// Log positions must follow real time: a write that began after another was
/// acknowledged gets a later one.
fn out_of_order(history: &History) -> Option<String> {
    let acked = |op: &Op| match (&op.reply, op.returned) {
        (Some(Reply::Written(seq)), Some(at)) => Some((*seq, op.called, at)),
        _ => None,
    };
    let mut acks: Vec<_> = history.ops.iter().filter_map(acked).collect();
    acks.sort_by_key(|&(_, _, returned)| returned);
    let mut by_call = acks.clone();
    by_call.sort_by_key(|&(_, called, _)| called);
    let (mut highest, mut next) = (0, 0);
    for (seq, called, _) in by_call {
        while next < acks.len() && acks[next].2 < called {
            highest = highest.max(acks[next].0);
            next += 1;
        }
        if seq <= highest {
            return Some(format!("a write was acknowledged at {seq}, after one that finished earlier got {highest}"));
        }
    }
    None
}

fn solve(ops: Vec<&Op>) -> Verdict {
    if ops.len() > MAX_OPS {
        return Verdict::Undecided;
    }
    let problem = Problem::new(ops);
    let mut search = Search { seen: HashSet::new(), stuck: (0, vec![]) };
    match problem.place(&mut search, [0; WORDS], [0; MAX_KEYS]) {
        Some(true) => Verdict::Linearizable,
        Some(false) => {
            let stuck = search.stuck.1.iter().map(|&i| problem.describe(i)).collect::<Vec<_>>();
            Verdict::Violation(format!("no order explains these replies:\n  {}", stuck.join("\n  ")))
        }
        None => Verdict::Undecided,
    }
}

impl<'a> Problem<'a> {
    fn new(ops: Vec<&'a Op>) -> Self {
        let mut new = Self { ops, readers: HashMap::new(), absences: Default::default(), counts: vec![] };
        for (i, op) in new.ops.iter().enumerate() {
            match (&op.call, &op.reply) {
                (Call::Read { keys, .. }, Some(Reply::Found(docs))) => {
                    docs.values().for_each(|&v| new.readers.entry(v).or_default().push(i));
                    keys.iter().filter(|k| !docs.contains_key(k)).for_each(|&k| new.absences[k as usize].push(i));
                }
                (Call::Count, Some(Reply::Counted(_))) => new.counts.push(i),
                _ => {}
            }
        }
        new
    }

    fn still_read(&self, version: Version, done: &Done) -> bool {
        self.readers.get(&version).is_some_and(|all| all.iter().any(|&i| !has(done, i)))
    }

    /// The state after this write, unless placing it here cannot lead anywhere.
    fn after(&self, i: usize, done: &Done, state: &State) -> Option<State> {
        let next = apply(&self.ops[i].call, *state);
        let changed = || (0..MAX_KEYS).filter(|&k| next[k] != state[k]);
        if changed().any(|k| state[k] != 0 && self.still_read(state[k], done)) {
            return None;
        }
        let open = |all: &[usize]| all.iter().any(|&r| !has(done, r));
        let noticed = |k: usize| if next[k] == 0 { open(&self.absences[k]) } else { self.still_read(next[k], done) };
        let useful = changed().any(noticed) || changed().next().is_some() && open(&self.counts);
        (self.ops[i].is_certain() || useful).then_some(next)
    }

    /// Depth-first over all orders that respect real time. `None` if it gave up.
    fn place(&self, search: &mut Search, done: Done, state: State) -> Option<bool> {
        let mut pending = vec![(done, state)];
        while let Some((mut done, state)) = pending.pop() {
            let ready = self.take_reads(&mut done, &state);
            let Some(ready) = ready else { return Some(true) };
            if !search.seen.insert((done, state)) {
                continue;
            }
            if search.seen.len() > MAX_STATES {
                return None;
            }
            let placed = done.iter().map(|w| w.count_ones() as usize).sum();
            if placed >= search.stuck.0 {
                search.stuck = (placed, ready.iter().copied().filter(|&i| self.ops[i].is_certain()).collect());
            }
            // Pushed so that certain writes are explored first, in call order.
            let (certain, mut unknown): (Vec<_>, Vec<_>) =
                ready.into_iter().filter(|&i| self.ops[i].is_write()).partition(|&i| self.ops[i].is_certain());
            // Of two that do the same, either will do, since neither has a deadline.
            let mut same = HashSet::new();
            unknown.retain(|&i| same.insert(&self.ops[i].call));
            for i in unknown.into_iter().chain(certain).rev() {
                pending.extend(self.after(i, &done, &state).map(|next| (with(done, i), next)));
            }
        }
        Some(false)
    }

    /// Places every read that fits right now. Returns what could come next, or
    /// `None` once everything that certainly happened has been placed.
    fn take_reads(&self, done: &mut Done, state: &State) -> Option<Vec<usize>> {
        loop {
            let open = || (0..self.ops.len()).filter(|&i| !has(done, i));
            let deadline = open().filter(|&i| self.ops[i].is_certain()).filter_map(|i| self.ops[i].returned).min()?;
            let ready: Vec<_> = open().take_while(|&i| self.ops[i].called < deadline).collect();
            let fits = |&i: &usize| !self.ops[i].is_write() && agrees(self.ops[i], state);
            let reads: Vec<_> = ready.iter().copied().filter(fits).collect();
            if reads.is_empty() {
                return Some(ready);
            }
            *done = reads.into_iter().fold(*done, with);
        }
    }

    fn describe(&self, i: usize) -> String {
        let op = self.ops[i];
        let reply = op.reply.as_ref().map(ToString::to_string).unwrap_or_default();
        format!("{} ms, client {} on server {}: {} -> {reply}", op.called_ms, op.client, op.server, op.call)
    }
}

fn has(done: &Done, i: usize) -> bool {
    done[i / 64] >> (i % 64) & 1 == 1
}
fn with(mut done: Done, i: usize) -> Done {
    done[i / 64] |= 1 << (i % 64);
    done
}

fn apply(call: &Call, mut state: State) -> State {
    match call {
        Call::Upsert(docs) | Call::Load(docs) => docs.iter().for_each(|(&k, &v)| state[k as usize] = v),
        Call::Delete(keys) => keys.iter().for_each(|&k| state[k as usize] = 0),
        Call::Read { .. } | Call::Count | Call::Compact => {}
    }
    state
}

fn agrees(op: &Op, state: &State) -> bool {
    match (&op.call, &op.reply) {
        (Call::Read { keys, .. }, Some(Reply::Found(docs))) => {
            keys.iter().all(|k| docs.get(k).copied().unwrap_or(0) == state[*k as usize])
        }
        (Call::Count, Some(Reply::Counted(n))) => *n == state.iter().filter(|v| **v != 0).count() as u64,
        _ => true,
    }
}

/// Narrows a violation down to one document if it shows there already.
fn explain(history: &History, why: String) -> String {
    for key in 0..MAX_KEYS as Key {
        let ops: Vec<Op> = history.ops.iter().filter_map(|op| project(op, key)).collect();
        if let Verdict::Violation(narrow) = solve(ops.iter().collect()) {
            return format!("document d{key}: {narrow}");
        }
    }
    format!("each document is fine by itself, but not all of them together: {why}")
}

/// The part of an operation that concerns one document.
fn project(op: &Op, key: Key) -> Option<Op> {
    let call = match &op.call {
        Call::Upsert(docs) | Call::Load(docs) => Call::Upsert([(key, *docs.get(&key)?)].into()),
        Call::Delete(keys) if keys.contains(&key) => Call::Delete(vec![key]),
        Call::Read { how, keys } if keys.contains(&key) && op.is_certain() => Call::Read { how: *how, keys: vec![key] },
        _ => return None,
    };
    let reply = match &op.reply {
        Some(Reply::Found(docs)) => {
            Some(Reply::Found(docs.iter().filter(|(k, _)| **k == key).map(|(&k, &v)| (k, v)).collect()))
        }
        other => other.clone(),
    };
    Some(Op { call, reply, ..op.clone() })
}

/// The one-line key for replaying: `Some(key)` if a single document shows it.
pub fn culprit(message: &str) -> Option<Key> {
    message.strip_prefix("document d")?.split(':').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Source;

    fn upsert(docs: &[(Key, Version)]) -> Call {
        Call::Upsert(docs.iter().copied().collect())
    }
    fn read(keys: &[Key]) -> Call {
        Call::Read { how: Source::Get, keys: keys.to_vec() }
    }
    fn found(docs: &[(Key, Version)]) -> Reply {
        Reply::Found(docs.iter().copied().collect())
    }
    /// Calls and replies in the given order. `(op, None)` calls, `(op, Some)` replies.
    fn history(ops: &[(Call, Reply)], order: &[usize]) -> History {
        let mut h = History::default();
        let mut called = vec![None; ops.len()];
        for &i in order {
            match called[i] {
                None => called[i] = Some(h.call(i, 0, ops[i].0.clone(), 0)),
                Some(op) => h.reply(op, ops[i].1.clone(), 0),
            }
        }
        h
    }
    fn sequential(ops: &[(Call, Reply)]) -> History {
        history(ops, &(0..ops.len()).flat_map(|i| [i, i]).collect::<Vec<_>>())
    }
    fn failed() -> Reply {
        Reply::Failed(String::new())
    }
    fn bad(h: &History) -> bool {
        matches!(check(h), Verdict::Violation(_))
    }

    #[test]
    fn sequential_histories() {
        let ok = [
            (read(&[0]), found(&[])),
            (upsert(&[(0, 1)]), Reply::Written(1)),
            (read(&[0]), found(&[(0, 1)])),
            (Call::Count, Reply::Counted(1)),
            (Call::Delete(vec![0]), Reply::Written(2)),
            (read(&[0]), found(&[])),
        ];
        assert_eq!(check(&sequential(&ok)), Verdict::Linearizable);

        let lost = [(upsert(&[(0, 1)]), Reply::Written(1)), (read(&[0]), found(&[]))];
        assert!(bad(&sequential(&lost)));
        let stale = [
            (upsert(&[(0, 1)]), Reply::Written(1)),
            (upsert(&[(0, 2)]), Reply::Written(2)),
            (read(&[0]), found(&[(0, 1)])),
        ];
        assert!(bad(&sequential(&stale)));
        let phantom = [(read(&[0]), found(&[(0, 9)]))];
        assert!(bad(&sequential(&phantom)));
    }

    #[test]
    fn a_concurrent_read_may_see_either_side_but_not_go_back() {
        let w = (upsert(&[(0, 1)]), Reply::Written(1));
        let (new, old) = ((read(&[0]), found(&[(0, 1)])), (read(&[0]), found(&[])));
        assert_eq!(check(&history(&[w.clone(), new.clone()], &[0, 1, 1, 0])), Verdict::Linearizable);
        assert_eq!(check(&history(&[w.clone(), old.clone()], &[0, 1, 1, 0])), Verdict::Linearizable);
        assert!(bad(&history(&[w, new, old], &[0, 1, 1, 2, 2, 0])), "seen, then unseen");
    }

    #[test]
    fn an_uncertain_write_happens_late_once_or_never() {
        let (w, w2) = ((upsert(&[(0, 1)]), failed()), (upsert(&[(0, 2)]), Reply::Written(1)));
        let (sees, sees2, none) =
            ((read(&[0]), found(&[(0, 1)])), (read(&[0]), found(&[(0, 2)])), (read(&[0]), found(&[])));
        let ok = |ops: &[_]| assert_eq!(check(&sequential(ops)), Verdict::Linearizable);
        ok(&[w.clone(), none.clone()]);
        ok(&[w.clone(), none.clone(), sees.clone()]);
        ok(&[w.clone(), w2.clone(), sees2.clone(), sees.clone()]);
        assert!(bad(&sequential(&[w.clone(), sees.clone(), w2, sees2, sees.clone()])), "it took effect twice");
        assert!(bad(&sequential(&[sees, w])), "seen before it was asked for");
    }

    /// The resurrection from a batch that is applied twice.
    #[test]
    fn a_deleted_document_that_returns_is_a_violation() {
        let h = [
            (upsert(&[(0, 1)]), Reply::Written(3)),
            (read(&[0]), found(&[(0, 1)])),
            (Call::Delete(vec![0]), Reply::Written(2)),
            (read(&[0]), found(&[(0, 1)])),
        ];
        assert!(bad(&history(&h, &[0, 1, 1, 2, 2, 0, 3, 3])));
    }

    #[test]
    fn batches_and_searches_are_all_or_nothing() {
        let w = (upsert(&[(0, 1), (1, 2)]), Reply::Written(1));
        let half = (read(&[0, 1]), found(&[(0, 1)]));
        let h = history(&[w.clone(), half], &[0, 1, 1, 0]);
        assert!(matches!(check(&h), Verdict::Violation(why) if why.starts_with("each document is fine")));
        let miscounted = (Call::Count, Reply::Counted(1));
        assert!(bad(&history(&[w, miscounted], &[0, 1, 1, 0])));
    }

    #[test]
    fn a_count_can_reveal_a_write_nobody_read() {
        let ops = [(upsert(&[(0, 1)]), failed()), (Call::Count, Reply::Counted(1)), (read(&[1]), found(&[]))];
        assert_eq!(check(&sequential(&ops)), Verdict::Linearizable);
    }

    #[test]
    fn positions_must_follow_real_time() {
        let ops = [(upsert(&[(0, 1)]), Reply::Written(5)), (upsert(&[(1, 2)]), Reply::Written(5))];
        assert!(bad(&sequential(&ops)));
        assert_eq!(check(&history(&ops, &[0, 1, 0, 1])), Verdict::Linearizable, "one batch may hold both");
    }
}
