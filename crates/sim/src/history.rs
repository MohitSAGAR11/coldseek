//! What the clients did and what they were told, in the order it happened.

use std::collections::BTreeMap;
use std::fmt;

/// Document ids come from a tiny set, so that writes collide.
pub const MAX_KEYS: usize = 8;
pub type Key = u8;
/// Unique per written document, so a read tells exactly which write it saw.
pub type Version = u32;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Call {
    Upsert(BTreeMap<Key, Version>),
    /// Works only on an empty collection, and bypasses the log.
    Load(BTreeMap<Key, Version>),
    Delete(Vec<Key>),
    /// Reports on every key in `keys`: found with a version, or not there.
    Read {
        how: Source,
        keys: Vec<Key>,
    },
    Count,
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Get,
    Text,
    /// A word that only one document contains.
    Word,
    Vector,
    Hybrid,
    Filtered,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Reply {
    /// Acknowledged at this log position.
    Written(u64),
    Loaded,
    Found(BTreeMap<Key, Version>),
    Counted(u64),
    Compacted(String),
    /// Nothing can be concluded, except that a write may take effect later.
    Failed(String),
    Crashed,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Op {
    pub client: usize,
    pub server: usize,
    pub call: Call,
    /// Positions in one global sequence of events. Two events never share one,
    /// unlike clock readings, so "finished before the other began" is exact.
    pub called: u64,
    pub returned: Option<u64>,
    pub reply: Option<Reply>,
    pub called_ms: u64,
    pub returned_ms: u64,
}

impl Op {
    /// The operation certainly took effect, before `returned`.
    pub fn is_certain(&self) -> bool {
        matches!(self.reply, Some(Reply::Written(_) | Reply::Loaded | Reply::Found(_) | Reply::Counted(_)))
    }
    pub fn is_write(&self) -> bool {
        matches!(self.call, Call::Upsert(_) | Call::Load(_) | Call::Delete(_))
    }
    pub fn touches(&self, key: Key) -> bool {
        match &self.call {
            Call::Upsert(docs) | Call::Load(docs) => docs.contains_key(&key),
            Call::Delete(keys) | Call::Read { keys, .. } => keys.contains(&key),
            Call::Count | Call::Compact => false,
        }
    }
}

/// Everything else worth seeing in a trace: crashes, restarts, stored objects.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Note {
    pub at: u64,
    pub ms: u64,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct History {
    pub ops: Vec<Op>,
    pub notes: Vec<Note>,
    clock: u64,
}

impl History {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    pub fn call(&mut self, client: usize, server: usize, call: Call, ms: u64) -> usize {
        let called = self.tick();
        let op = Op { client, server, call, called, returned: None, reply: None, called_ms: ms, returned_ms: ms };
        self.ops.push(op);
        self.ops.len() - 1
    }
    pub fn reply(&mut self, op: usize, reply: Reply, ms: u64) {
        let returned = self.tick();
        let op = &mut self.ops[op];
        (op.returned, op.reply, op.returned_ms) = (Some(returned), Some(reply), ms);
    }
    pub fn note(&mut self, ms: u64, text: String) {
        let at = self.tick();
        self.notes.push(Note { at, ms, text });
    }

    /// Whether something happened after which files may stay behind for good: a
    /// compaction or load that was cut short or doesn't know its outcome, or a
    /// delete that failed.
    pub fn excuses_orphans(&self) -> bool {
        let signs = [" crashed", "delete failed", "write outcome unknown: manifest", "the client gave up"];
        let excuse = |text: &str| signs.iter().any(|sign| text.contains(sign));
        let unfinished = |op: &Op| {
            let builds = matches!(op.call, Call::Compact | Call::Load(_));
            builds && matches!(&op.reply, Some(Reply::Failed(why)) if excuse(why))
        };
        self.ops.iter().any(unfinished) || self.notes.iter().any(|n| excuse(&n.text))
    }

    /// One line per event. With `key`, only operations that involve it.
    pub fn trace(&self, key: Option<Key>) -> String {
        let mut lines: Vec<(u64, String)> = vec![];
        for (i, op) in self.ops.iter().enumerate() {
            let relevant = key.is_none_or(|k| op.touches(k)) || matches!(op.call, Call::Count | Call::Compact);
            if !relevant {
                continue;
            }
            let who = format!("client {} server {}", op.client, op.server);
            lines.push((op.called, format!("{:>9} ms  #{i:<3} {who}  {}", op.called_ms, op.call)));
            if let (Some(at), Some(reply)) = (op.returned, &op.reply) {
                lines.push((at, format!("{:>9} ms  #{i:<3} {who}    -> {reply}", op.returned_ms)));
            }
        }
        lines.extend(self.notes.iter().map(|n| (n.at, format!("{:>9} ms       {}", n.ms, n.text))));
        lines.sort();
        lines.into_iter().map(|(_, line)| line + "\n").collect()
    }
}

struct Docs<'a>(&'a BTreeMap<Key, Version>);

impl fmt::Display for Docs<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<_> = self.0.iter().map(|(k, v)| format!("d{k}=v{v}")).collect();
        write!(f, "[{}]", parts.join(" "))
    }
}

fn names(keys: &[Key]) -> String {
    keys.iter().map(|k| format!("d{k}")).collect::<Vec<_>>().join(" ")
}

impl fmt::Display for Call {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Upsert(docs) => write!(f, "upsert {}", Docs(docs)),
            Self::Load(docs) => write!(f, "bulk load {}", Docs(docs)),
            Self::Delete(keys) => write!(f, "delete [{}]", names(keys)),
            Self::Read { how, keys } => write!(f, "read by {how:?} [{}]", names(keys)),
            Self::Count => f.write_str("count"),
            Self::Compact => f.write_str("compact"),
        }
    }
}

impl fmt::Display for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Written(seq) => write!(f, "acknowledged at {seq}"),
            Self::Loaded => f.write_str("loaded"),
            Self::Found(docs) => write!(f, "found {}", Docs(docs)),
            Self::Counted(n) => write!(f, "{n} documents"),
            Self::Compacted(report) => write!(f, "{report}"),
            Self::Failed(why) => write!(f, "failed: {why}"),
            Self::Crashed => f.write_str("server crashed"),
        }
    }
}
