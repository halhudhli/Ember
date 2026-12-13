//! Perf lab (Claude diagnosis): startup timeline + counters,
//! readable/shareable on the tablet (no adb). Labels carry addon
//! display names and timings only — never URLs or secrets.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

fn start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Milliseconds since the perf clock started (first call).
pub fn elapsed_ms() -> u64 {
    start().elapsed().as_millis() as u64
}

static EVENTS: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

/// Record a timeline event at the current elapsed time.
pub fn mark(label: &str) {
    let ms = elapsed_ms();
    if let Ok(mut events) = EVENTS.lock() {
        if events.len() < 200 {
            events.push((label.to_string(), ms));
        }
    }
}

/// Record only the first occurrence of `label`.
pub fn mark_once(label: &str) {
    if let Ok(mut events) = EVENTS.lock() {
        if events.iter().any(|(l, _)| l == label) {
            return;
        }
        if events.len() < 200 {
            events.push((label.to_string(), elapsed_ms()));
        }
    }
}

pub fn timeline_lines() -> Vec<String> {
    EVENTS
        .lock()
        .map(|events| {
            events
                .iter()
                .map(|(label, ms)| format!("{ms:>7}ms  {label}"))
                .collect()
        })
        .unwrap_or_default()
}

/// Longest wait for the app-state lock, measured by poster workers
/// (render thread must never wait on it; see player.rs).
pub static LOCK_WAIT_MAX_MS: AtomicU64 = AtomicU64::new(0);

pub fn note_lock_wait(ms: u64) {
    LOCK_WAIT_MAX_MS.fetch_max(ms, Ordering::SeqCst);
}

/// Peak concurrent HTTP requests (core::http_raw).
pub static HTTP_ACTIVE: AtomicU64 = AtomicU64::new(0);
pub static HTTP_PEAK: AtomicU64 = AtomicU64::new(0);

pub fn http_enter() {
    let now = HTTP_ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
    HTTP_PEAK.fetch_max(now, Ordering::SeqCst);
}

pub fn http_exit() {
    HTTP_ACTIVE.fetch_sub(1, Ordering::SeqCst);
}
