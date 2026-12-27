//! How many bytes this server has sent. The free plan bills all of them: replies,
//! but also the requests to object storage and the acknowledgements of what that
//! sends back.

use std::sync::atomic::{AtomicU64, Ordering};

const INTERFACES: &str = "/proc/net/dev";
/// Position of the bytes sent among the numbers of one interface.
const SENT_COLUMN: usize = 8;

/// What one read from object storage sends: signed requests, and acknowledgements of
/// what comes back. Measured in a container with storage behind TLS, on a million
/// papers: 0.8 to 1.3 KB, or 2.4 to 2.7 KB where every read is redirected to a CDN with a long
/// signed URL, as Hugging Face does. This prices searches per visitor, and stands in
/// where the kernel can't be asked, so it is the larger one.
pub const SENT_PER_READ: u64 = 2_700;
/// Status line, headers and packet overhead of one reply.
pub const SENT_PER_REPLY: u64 = 700;

type Count = Box<dyn Fn() -> Option<u64> + Send + Sync>;

/// Goes by the kernel's own count where there is one, so that nothing is missed:
/// handshakes, health checks and refused requests are in it as well.
pub struct Traffic {
    count: Count,
    /// What was sent before this process started.
    before: u64,
    /// The result never goes back, even if the count fails.
    highest: AtomicU64,
    replied: AtomicU64,
}

impl Traffic {
    pub fn new() -> Self {
        if kernel_count().is_none() {
            tracing::info!("{INTERFACES} can't be read, so bytes sent are estimated");
        }
        Self::counted_by(kernel_count)
    }

    /// Goes by the replies reported to `replied` and by the number of reads.
    pub fn estimated() -> Self {
        Self::counted_by(|| None)
    }

    pub fn counted_by(count: impl Fn() -> Option<u64> + Send + Sync + 'static) -> Self {
        let before = count().unwrap_or_default();
        Self { count: Box::new(count), before, highest: AtomicU64::new(0), replied: AtomicU64::new(0) }
    }

    pub fn replied(&self, bytes: u64) {
        self.replied.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Since the start. `reads` is how many this process has made from storage.
    pub fn sent(&self, reads: u64) -> u64 {
        let counted = (self.count)().map(|total| total.saturating_sub(self.before));
        // Some sandboxes have the file but never change it. Nothing would be left
        // of the cap if that were believed.
        let now = counted
            .filter(|sent| *sent > 0)
            .unwrap_or_else(|| self.replied.load(Ordering::Relaxed) + reads * SENT_PER_READ);
        self.highest.fetch_max(now, Ordering::Relaxed).max(now)
    }
}

impl Default for Traffic {
    fn default() -> Self {
        Self::new()
    }
}

fn kernel_count() -> Option<u64> {
    sent_in(&std::fs::read_to_string(INTERFACES).ok()?)
}

/// Adds up every interface but the loopback. `None` if there is no other.
pub fn sent_in(table: &str) -> Option<u64> {
    let sent = table.lines().filter_map(|line| {
        let (name, numbers) = line.split_once(':')?;
        (name.trim() != "lo").then(|| numbers.split_whitespace().nth(SENT_COLUMN)?.parse::<u64>().ok())?
    });
    sent.fold(None, |sum, bytes| Some(sum.unwrap_or(0) + bytes))
}
