//! The checker leaves out orders that cannot matter. This compares it with one
//! that leaves out nothing, on small random histories.

use std::collections::BTreeMap;

use coldseek_sim::{
    checker::{Verdict, check},
    history::{Call, History, Key, Op, Reply, Source, Version},
};
use rand::{Rng, SeedableRng, rngs::StdRng};

const KEYS: Key = 2;
type State = BTreeMap<Key, Version>;

fn apply(call: &Call, state: &State) -> State {
    let mut next = state.clone();
    match call {
        Call::Upsert(docs) => next.extend(docs),
        Call::Delete(keys) => next.retain(|k, _| !keys.contains(k)),
        _ => {}
    }
    next
}

fn fits(op: &Op, state: &State) -> bool {
    match (&op.call, &op.reply) {
        (Call::Read { keys, .. }, Some(Reply::Found(docs))) => keys.iter().all(|k| docs.get(k) == state.get(k)),
        (Call::Count, Some(Reply::Counted(n))) => *n == state.len() as u64,
        _ => true,
    }
}

/// Straight from the definition: try every order that respects real time.
fn explained(left: &[&Op], state: &State) -> bool {
    let deadline = left.iter().filter(|op| op.is_certain()).filter_map(|op| op.returned).min();
    let Some(deadline) = deadline else { return true };
    (0..left.len()).filter(|&i| left[i].called < deadline && fits(left[i], state)).any(|i| {
        let rest: Vec<_> = left.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, op)| *op).collect();
        explained(&rest, &apply(&left[i].call, state))
    })
}

/// Overlapping operations by three clients. Replies are guesses, sometimes right.
fn random_history(rng: &mut StdRng) -> History {
    let (mut history, mut open, mut state) = (History::default(), vec![None; 3], State::new());
    let mut version = 0;
    for _ in 0..rng.random_range(8..24) {
        let client = rng.random_range(0..3);
        let Some((op, call)) = open[client].take() else {
            let keys: Vec<Key> = (0..KEYS).filter(|_| rng.random_bool(0.6)).collect();
            let keys = if keys.is_empty() { vec![0] } else { keys };
            let call = match rng.random_range(0..10) {
                0..3 => Call::Upsert(
                    keys.into_iter()
                        .map(|k| {
                            (k, {
                                version += 1;
                                version
                            })
                        })
                        .collect(),
                ),
                3..5 => Call::Delete(keys),
                5 => Call::Count,
                _ => Call::Read { how: Source::Get, keys },
            };
            open[client] = Some((history.call(client, 0, call.clone(), 0), call));
            continue;
        };
        let before = state.clone();
        let happens = rng.random_bool(0.7);
        if happens {
            state = apply(&call, &state);
        }
        let seen = if rng.random_bool(0.6) { &state } else { &before };
        let reply = match &call {
            Call::Read { keys, .. } => {
                let mut docs: BTreeMap<_, _> =
                    seen.iter().filter(|(k, _)| keys.contains(k)).map(|(&k, &v)| (k, v)).collect();
                if rng.random_bool(0.15) {
                    docs.pop_first();
                }
                Reply::Found(docs)
            }
            Call::Count => Reply::Counted(seen.len() as u64),
            _ if happens => Reply::Written(op as u64 + 1),
            _ => Reply::Failed("unknown".into()),
        };
        history.reply(op, reply, 0);
    }
    history
}

#[test]
fn it_agrees_with_trying_every_order() {
    let (mut rng, mut verdicts) = (StdRng::seed_from_u64(1), [0; 2]);
    for round in 0..40_000 {
        let history = random_history(&mut rng);
        let ops: Vec<&Op> = history.ops.iter().filter(|op| op.is_certain() || op.is_write()).collect();
        let expected = explained(&ops, &State::new());
        let got = check(&history);
        // Positions are made up here, so only the rule about them may disagree.
        if matches!(&got, Verdict::Violation(why) if why.starts_with("a write was acknowledged")) {
            continue;
        }
        assert_eq!(got == Verdict::Linearizable, expected, "round {round}: {got:?}\n{}", history.trace(None));
        verdicts[usize::from(expected)] += 1;
    }
    assert!(verdicts.iter().all(|&n| n > 2_000), "too one-sided to mean anything: {verdicts:?}");
}
