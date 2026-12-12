//! Passive fence watchdog (plan requirement, from Phase 0):
//! every 10 s, off the UI thread, log sync_file / dmabuf / total open fds,
//! RSS and CPU into a CSV in the app files dir. No behaviour change.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, Default)]
pub struct Sample {
    pub sync_file: u64,
    pub dmabuf: u64,
    pub total_fd: u64,
    pub rss_kb: u64,
    pub cpu_percent: f64,
}

static LATEST: Mutex<Sample> = Mutex::new(Sample {
    sync_file: 0,
    dmabuf: 0,
    total_fd: 0,
    rss_kb: 0,
    cpu_percent: 0.0,
});

pub fn latest() -> Sample {
    *LATEST.lock().unwrap()
}

pub fn start(files_dir: PathBuf) {
    std::thread::Builder::new()
        .name("ember-watchdog".into())
        .spawn(move || run(files_dir))
        .expect("failed to spawn watchdog thread");
}

fn run(files_dir: PathBuf) {
    let csv_path = files_dir.join("watchdog.csv");
    let json_path = files_dir.join("watchdog.json");
    let mut csv = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&csv_path)
        .ok();
    if let Some(f) = csv.as_mut() {
        if f.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            let _ = writeln!(
                f,
                "epoch_ms,elapsed_s,sync_file,dmabuf,total_fd,rss_kb,cpu_percent"
            );
        }
    }
    let started = Instant::now();
    let mut prev_cpu_ticks: Option<(u64, Instant)> = None;
    let mut json_rows: Vec<String> = Vec::new();
    loop {
        let mut sample = sample_fds();
        sample.rss_kb = rss_kb();
        let now = Instant::now();
        if let Some(ticks) = cpu_ticks() {
            if let Some((prev_ticks, prev_at)) = prev_cpu_ticks {
                let elapsed = now.duration_since(prev_at).as_secs_f64();
                if elapsed > 0.0 {
                    // USER_HZ is 100 on Android/Linux arm64.
                    sample.cpu_percent =
                        (ticks.saturating_sub(prev_ticks) as f64 / 100.0) / elapsed * 100.0;
                }
            }
            prev_cpu_ticks = Some((ticks, now));
        }
        *LATEST.lock().unwrap() = sample;
        let epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let elapsed_s = started.elapsed().as_secs();
        if let Some(f) = csv.as_mut() {
            let _ = writeln!(
                f,
                "{},{},{},{},{},{},{:.1}",
                epoch_ms,
                elapsed_s,
                sample.sync_file,
                sample.dmabuf,
                sample.total_fd,
                sample.rss_kb,
                sample.cpu_percent
            );
            let _ = f.flush();
        }
        json_rows.push(format!(
            "{{\"epoch_ms\":{},\"elapsed_s\":{},\"sync_file\":{},\"dmabuf\":{},\"total_fd\":{},\"rss_kb\":{},\"cpu_percent\":{:.1}}}",
            epoch_ms,
            elapsed_s,
            sample.sync_file,
            sample.dmabuf,
            sample.total_fd,
            sample.rss_kb,
            sample.cpu_percent
        ));
        let _ = fs::write(&json_path, format!("[{}]\n", json_rows.join(",")));
        std::thread::sleep(Duration::from_secs(10));
    }
}

fn sample_fds() -> Sample {
    let mut sample = Sample::default();
    if let Ok(entries) = fs::read_dir("/proc/self/fd") {
        for entry in entries.flatten() {
            sample.total_fd += 1;
            if let Ok(target) = fs::read_link(entry.path()) {
                let target = target.to_string_lossy();
                if target.contains("sync_file") {
                    sample.sync_file += 1;
                } else if target.contains("dmabuf") {
                    sample.dmabuf += 1;
                }
            }
        }
    }
    sample
}

fn rss_kb() -> u64 {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest.split_whitespace().next() {
                    return kb.parse().unwrap_or(0);
                }
            }
        }
    }
    0
}

fn cpu_ticks() -> Option<u64> {
    // /proc/self/stat fields 14 (utime) and 15 (stime), after the comm field.
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // fields[0] is state (field 3 overall), so utime is fields[11], stime fields[12].
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}
