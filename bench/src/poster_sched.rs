//! Single poster scheduler for the whole app (Claude diagnosis,
//! batch B): fixed worker threads created once, priority queue
//! (visible rows first), dedupe by key. Replaces the old pattern of
//! spawning up to 16 fresh threads per catalog row arrival, which
//! reached hundreds of concurrent HTTP/1.1 connections.
//!
//! 6 workers = at most 6 concurrent requests per host, matching
//! mawj/Coil's per-host cap; pooled ureq connections are reused.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

pub const WORKERS: usize = 6;

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Queued {
    /// (row distance from visible, index in row, sequence)
    priority: (usize, usize, u64),
    key: String,
    job: Job,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority
    }
}
impl Eq for Queued {}
impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Queued {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.priority.cmp(&other.priority)
    }
}

struct Inner {
    heap: BinaryHeap<Reverse<Queued>>,
    inflight: HashSet<String>,
    seq: u64,
}

struct Scheduler {
    inner: Mutex<Inner>,
    ready: Condvar,
}

static SCHEDULER: OnceLock<Scheduler> = OnceLock::new();
pub static ACTIVE: AtomicU64 = AtomicU64::new(0);
pub static PEAK_ACTIVE: AtomicU64 = AtomicU64::new(0);
pub static QUEUED_PEAK: AtomicU64 = AtomicU64::new(0);
pub static COMPLETED: AtomicU64 = AtomicU64::new(0);

fn scheduler() -> &'static Scheduler {
    SCHEDULER.get_or_init(|| {
        let sched = Scheduler {
            inner: Mutex::new(Inner {
                heap: BinaryHeap::new(),
                inflight: HashSet::new(),
                seq: 0,
            }),
            ready: Condvar::new(),
        };
        for _ in 0..WORKERS {
            std::thread::spawn(worker_loop);
        }
        sched
    })
}

fn worker_loop() {
    loop {
        let queued = {
            let sched = scheduler();
            let mut inner = sched.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(Reverse(q)) = inner.heap.pop() {
                    break q;
                }
                inner = sched.ready.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
        };
        let now = ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
        PEAK_ACTIVE.fetch_max(now, Ordering::SeqCst);
        (queued.job)();
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
        COMPLETED.fetch_add(1, Ordering::SeqCst);
        let sched = scheduler();
        if let Ok(mut inner) = sched.inner.lock() {
            inner.inflight.remove(&queued.key);
        }
    }
}

/// Enqueue work; returns false when the same key is already queued
/// or running (dedupe across streaming row arrivals).
pub fn submit<F: FnOnce() + Send + 'static>(
    row_distance: usize,
    index_in_row: usize,
    key: String,
    job: F,
) -> bool {
    let sched = scheduler();
    let mut inner = sched.inner.lock().unwrap_or_else(|e| e.into_inner());
    if inner.inflight.contains(&key) {
        return false;
    }
    inner.inflight.insert(key.clone());
    inner.seq += 1;
    let seq = inner.seq;
    inner.heap.push(Reverse(Queued {
        priority: (row_distance, index_in_row, seq),
        key,
        job: Box::new(job),
    }));
    QUEUED_PEAK.fetch_max(inner.heap.len() as u64, Ordering::SeqCst);
    drop(inner);
    sched.ready.notify_one();
    true
}

pub fn stats_line() -> String {
    format!(
        "مجدول البوسترات: خيوط {} • ذروة نشط {} • ذروة طابور {} • اكتمل {}",
        WORKERS,
        PEAK_ACTIVE.load(Ordering::SeqCst),
        QUEUED_PEAK.load(Ordering::SeqCst),
        COMPLETED.load(Ordering::SeqCst),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    #[test]
    fn dedupes_and_runs() {
        let counter = Arc::new(AtomicUsize::new(0));
        for _ in 0..5 {
            let c = counter.clone();
            submit(0, 0, "test-dedupe-key".into(), move || {
                std::thread::sleep(std::time::Duration::from_millis(30));
                c.fetch_add(1, Ordering::SeqCst);
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }
}
