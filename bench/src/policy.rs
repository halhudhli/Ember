//! Pure live-TV policies (Tuvora transfer, EMBER's own design):
//! bounded load stages, freeze/reconnect decisions, catch-up time
//! correction, EPG region retention, playlist refresh due-ness and
//! stage-timing labels. No I/O, no threads — every rule here is
//! unit-tested on the host and mirrored (constants only) by the
//! thin Kotlin player layer where mpv actually lives.

use std::net::{IpAddr, Ipv4Addr};

// ------------------------------------------------ bounded load stages

/// One stage of a live fetch. Every stage must end in exactly one
/// of loaded / empty / failed within its deadline — the
/// "spinner forever" failure mode is designed out here, not by
/// hoping each call site remembers a timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoadStage {
    Account,
    Categories,
    Channels,
    Guide,
    Logos,
    Vod,
    Series,
    Detail,
}

impl LoadStage {
    pub fn arabic(self) -> &'static str {
        match self {
            LoadStage::Account => "الحساب",
            LoadStage::Categories => "المجموعات",
            LoadStage::Channels => "القنوات",
            LoadStage::Guide => "الدليل",
            LoadStage::Logos => "الشعارات",
            LoadStage::Vod => "الأفلام",
            LoadStage::Series => "المسلسلات",
            LoadStage::Detail => "التفاصيل",
        }
    }
    /// Hard deadline for the stage, seconds. Sized for a slow
    /// panel on a tablet connection, finite always.
    pub fn deadline_secs(self) -> u64 {
        match self {
            LoadStage::Account => 20,
            LoadStage::Categories => 25,
            LoadStage::Channels => 60,
            LoadStage::Guide => 75,
            LoadStage::Logos => 45,
            LoadStage::Vod => 90,
            LoadStage::Series => 90,
            LoadStage::Detail => 30,
        }
    }
    pub fn all() -> [LoadStage; 8] {
        [
            LoadStage::Account,
            LoadStage::Categories,
            LoadStage::Channels,
            LoadStage::Guide,
            LoadStage::Logos,
            LoadStage::Vod,
            LoadStage::Series,
            LoadStage::Detail,
        ]
    }
}

/// Terminal outcome of one stage. `Failed` carries the Arabic
/// reason shown to the owner; it never contains a URL or secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageOutcome {
    Loaded(usize),
    Empty,
    Failed(String),
}

impl StageOutcome {
    pub fn from_count(count: usize) -> Self {
        if count == 0 {
            StageOutcome::Empty
        } else {
            StageOutcome::Loaded(count)
        }
    }
    pub fn arabic(&self, stage: LoadStage) -> String {
        match self {
            StageOutcome::Loaded(n) => format!("{}: {n}", stage.arabic()),
            StageOutcome::Empty => format!("{}: فارغ لدى المزود", stage.arabic()),
            StageOutcome::Failed(reason) => format!("{}: {reason}", stage.arabic()),
        }
    }
}

/// Tracks one running stage against its deadline. The caller
/// polls with its own clock (ms); `poll` returns the timeout
/// outcome exactly once the deadline passes, so a stage that
/// never answers still terminates with an Arabic reason.
#[derive(Debug, Clone)]
pub struct StageTracker {
    pub stage: LoadStage,
    started_ms: u64,
    done: Option<StageOutcome>,
}

impl StageTracker {
    pub fn new(stage: LoadStage, started_ms: u64) -> Self {
        StageTracker {
            stage,
            started_ms,
            done: None,
        }
    }
    pub fn finish(&mut self, outcome: StageOutcome) -> StageOutcome {
        self.done = Some(outcome.clone());
        outcome
    }
    pub fn is_done(&self) -> bool {
        self.done.is_some()
    }
    /// `Some(outcome)` when finished or past deadline, else None
    /// (still legitimately loading, inside its budget).
    pub fn poll(&mut self, now_ms: u64) -> Option<StageOutcome> {
        if let Some(outcome) = &self.done {
            return Some(outcome.clone());
        }
        let elapsed = now_ms.saturating_sub(self.started_ms);
        if elapsed >= self.stage.deadline_secs() * 1000 {
            let outcome = StageOutcome::Failed(format!(
                "انتهت مهلة التحميل ({} ثانية) — تُعاد المحاولة من زر التحديث",
                self.stage.deadline_secs()
            ));
            self.done = Some(outcome.clone());
            return Some(outcome);
        }
        None
    }
    pub fn remaining_ms(&self, now_ms: u64) -> u64 {
        (self.stage.deadline_secs() * 1000)
            .saturating_sub(now_ms.saturating_sub(self.started_ms))
    }
}

/// One-line Arabic summary of finished stages for the live
/// screen, e.g. `القنوات: 20464 • المجموعات: 263 • الدليل: …`.
pub fn stage_summary(stages: &[(LoadStage, StageOutcome)]) -> String {
    stages
        .iter()
        .map(|(stage, outcome)| outcome.arabic(*stage))
        .collect::<Vec<_>>()
        .join(" • ")
}

// ------------------------------------------------ freeze / reconnect

/// Freeze + reconnect decision policy for live playback. The
/// Kotlin player mirrors these constants (it owns mpv); this
/// pure version is the tested source of truth for the numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreezePolicy {
    /// Playing but position not advancing this long = frozen.
    pub stall_secs: u64,
    /// `paused-for-cache` longer than this = reconnect, not wait.
    pub buffering_grace_secs: u64,
    /// Reconnect attempts before switching to a fallback URL /
    /// giving up with an error + retry affordance.
    pub max_reconnects: u32,
}

impl Default for FreezePolicy {
    fn default() -> Self {
        FreezePolicy {
            stall_secs: 12,
            buffering_grace_secs: 20,
            max_reconnects: 3,
        }
    }
}

impl FreezePolicy {
    /// Backoff before reconnect attempt `attempt` (1-based).
    pub fn backoff_secs(&self, attempt: u32) -> u64 {
        match attempt {
            0 | 1 => 1,
            2 => 3,
            _ => 7,
        }
    }
}

/// What the player should do now, given the observed state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreezeAction {
    /// Healthy or legitimately paused: do nothing.
    Wait,
    /// Reload the same URL after `delay_secs` (attempt is 1-based).
    Reconnect { attempt: u32, delay_secs: u64 },
    /// Same URL exhausted: try the next fallback URL if one
    /// exists, else surface the give-up error with retry.
    NextFallbackOrGiveUp,
}

/// Observed playback state fed to [`FreezePolicy::decide`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PlaybackObservation {
    pub playing: bool,
    pub paused_by_user: bool,
    /// Seconds the position has not advanced while playing.
    pub stalled_secs: u64,
    /// Seconds spent `paused-for-cache` continuously.
    pub buffering_secs: u64,
    /// Reconnects already spent on the current URL.
    pub reconnects_done: u32,
    /// A hard playback error (end-file error) just arrived.
    pub hard_error: bool,
}

impl FreezePolicy {
    pub fn decide(&self, obs: &PlaybackObservation) -> FreezeAction {
        if obs.paused_by_user && !obs.hard_error {
            return FreezeAction::Wait;
        }
        let troubled = obs.hard_error
            || (obs.playing && obs.stalled_secs >= self.stall_secs)
            || obs.buffering_secs >= self.buffering_grace_secs;
        if !troubled {
            return FreezeAction::Wait;
        }
        if obs.reconnects_done < self.max_reconnects {
            let attempt = obs.reconnects_done + 1;
            FreezeAction::Reconnect {
                attempt,
                delay_secs: self.backoff_secs(attempt),
            }
        } else {
            FreezeAction::NextFallbackOrGiveUp
        }
    }
    /// Arabic give-up line (impersonal): what happened + the
    /// retry that remains available on screen.
    pub fn give_up_arabic(&self) -> String {
        format!(
            "تعذّر استمرار البث بعد {} محاولات إعادة اتصال — تُعاد المحاولة من زر التشغيل",
            self.max_reconnects
        )
    }
}

// ------------------------------------------------ catch-up correction

/// Catch-up time correction is stepped by 30 minutes (provider
/// timezones are off by whole/half hours in practice) and
/// clamped to ±4 hours so a stray tap cannot shift the archive
/// by a day.
pub const CATCHUP_CORRECTION_STEP_MIN: i32 = 30;
pub const CATCHUP_CORRECTION_MAX_MIN: i32 = 240;

pub fn clamp_catchup_correction(minutes: i32) -> i32 {
    let stepped = (minutes / CATCHUP_CORRECTION_STEP_MIN) * CATCHUP_CORRECTION_STEP_MIN;
    stepped.clamp(
        -CATCHUP_CORRECTION_MAX_MIN,
        CATCHUP_CORRECTION_MAX_MIN,
    )
}

pub fn step_catchup_correction(current_min: i32, direction: i32) -> i32 {
    clamp_catchup_correction(
        current_min + direction.signum() * CATCHUP_CORRECTION_STEP_MIN,
    )
}

/// Shift a programme window by the correction (minutes).
pub fn corrected_window(start_unix: i64, end_unix: i64, correction_min: i32) -> (i64, i64) {
    let shift = clamp_catchup_correction(correction_min) as i64 * 60;
    (start_unix + shift, end_unix + shift)
}

pub fn correction_label(minutes: i32) -> String {
    let minutes = clamp_catchup_correction(minutes);
    if minutes == 0 {
        "تصحيح وقت الأرشيف: بدون".to_string()
    } else {
        format!("تصحيح وقت الأرشيف: {minutes:+} دقيقة")
    }
}

// ------------------------------------------------ EPG regions / offset

/// Parse a region setting (`"SA,EG,AE"`) into uppercase codes.
/// Empty = keep every region.
pub fn parse_regions(raw: &str) -> Vec<String> {
    raw.split([',', ' ', ';'])
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| s.len() == 2 && s.chars().all(|c| c.is_ascii_alphabetic()))
        .collect()
}

/// Does a guide channel belong to one of `regions`? XMLTV ids
/// carry the country as a token (`Channel.sa`, `sa.channel`,
/// `Channel (SA)`); the display name is checked the same way.
/// No regions configured = keep all (the default).
pub fn region_matches(guide_key: &str, display_name: &str, regions: &[String]) -> bool {
    if regions.is_empty() {
        return true;
    }
    let token_hit = |text: &str| {
        text.split(|c: char| !c.is_ascii_alphabetic())
            .any(|token| {
                token.len() == 2
                    && regions
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(token))
            })
    };
    token_hit(guide_key) || token_hit(display_name)
}

/// Preset region choices cycled in the playlist options, with
/// Arabic labels. Custom codes stay possible via the stored
/// string; the cycle only walks these known presets.
pub const REGION_PRESETS: &[(&str, &str)] = &[
    ("", "مناطق الدليل: الكل"),
    ("SA", "مناطق الدليل: السعودية"),
    ("SA,AE,KW,QA,BH,OM", "مناطق الدليل: الخليج"),
    ("SA,EG,AE,KW,QA,JO,LB,MA,DZ,TN,IQ", "مناطق الدليل: العربية"),
];

pub fn next_region_preset(current: &str) -> (&'static str, &'static str) {
    let normalized = parse_regions(current).join(",");
    let index = REGION_PRESETS
        .iter()
        .position(|(codes, _)| parse_regions(codes).join(",") == normalized)
        .unwrap_or(usize::MAX);
    REGION_PRESETS[(index.wrapping_add(1)) % REGION_PRESETS.len()]
}

pub fn region_label(current: &str) -> String {
    let normalized = parse_regions(current).join(",");
    for (codes, label) in REGION_PRESETS {
        if parse_regions(codes).join(",") == normalized {
            return label.to_string();
        }
    }
    format!("مناطق الدليل: {normalized}")
}

/// Manual EPG offset: 30-minute steps, ±12h clamp (a guide a
/// full day out is a different bug, not an offset).
pub fn clamp_epg_offset(minutes: i32) -> i32 {
    let stepped = (minutes / 30) * 30;
    stepped.clamp(-720, 720)
}

pub fn epg_offset_label(minutes: i32) -> String {
    let minutes = clamp_epg_offset(minutes);
    if minutes == 0 {
        "إزاحة الدليل: بدون".to_string()
    } else {
        format!("إزاحة الدليل: {minutes:+} دقيقة")
    }
}

// ------------------------------------------------ DNS choice

/// Per-playlist DNS choice. `System` is the platform resolver;
/// the others are plain DNS servers queried directly by the
/// Rust fetcher (ureq custom resolver). Playback (mpv) keeps
/// the system resolver — the UI says so honestly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DnsChoice {
    #[default]
    System,
    Cloudflare,
    Google,
    Quad9,
}

impl DnsChoice {
    pub fn from_key(key: &str) -> Self {
        match key {
            "1.1.1.1" => DnsChoice::Cloudflare,
            "8.8.8.8" => DnsChoice::Google,
            "9.9.9.9" => DnsChoice::Quad9,
            _ => DnsChoice::System,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            DnsChoice::System => "",
            DnsChoice::Cloudflare => "1.1.1.1",
            DnsChoice::Google => "8.8.8.8",
            DnsChoice::Quad9 => "9.9.9.9",
        }
    }
    pub fn server(self) -> Option<IpAddr> {
        match self {
            DnsChoice::System => None,
            DnsChoice::Cloudflare => Some(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))),
            DnsChoice::Google => Some(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
            DnsChoice::Quad9 => Some(IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9))),
        }
    }
    pub fn next(self) -> Self {
        match self {
            DnsChoice::System => DnsChoice::Cloudflare,
            DnsChoice::Cloudflare => DnsChoice::Google,
            DnsChoice::Google => DnsChoice::Quad9,
            DnsChoice::Quad9 => DnsChoice::System,
        }
    }
    pub fn arabic_label(self) -> String {
        match self {
            DnsChoice::System => "DNS: النظامي".to_string(),
            other => format!("DNS: {} (للجلب، التشغيل نظامي)", other.key()),
        }
    }
}

/// Build a plain DNS A/AAAA query packet (RFC 1035) for `host`.
/// Pure so the wire format is testable without a network.
pub fn dns_query_packet(id: u16, host: &str, qtype: u16) -> Option<Vec<u8>> {
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    let mut packet = Vec::with_capacity(host.len() + 18);
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&0x0100u16.to_be_bytes()); // RD
    packet.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    packet.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // AN/NS/AR
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    packet.extend_from_slice(&qtype.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes()); // IN
    Some(packet)
}

/// Extract A (qtype 1) / AAAA (qtype 28) addresses from a DNS
/// response packet, following name-compression pointers.
/// Defensive: any malformed offset ends the parse, never panics.
pub fn dns_response_addrs(packet: &[u8]) -> Vec<IpAddr> {
    let mut addrs = Vec::new();
    if packet.len() < 12 {
        return addrs;
    }
    let qd = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let an = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let skip_name = |mut at: usize| -> Option<usize> {
        loop {
            let len = *packet.get(at)? as usize;
            if len == 0 {
                return Some(at + 1);
            }
            if len & 0xC0 == 0xC0 {
                // Compression pointer: two bytes, name ends here.
                packet.get(at + 1)?;
                return Some(at + 2);
            }
            at += 1 + len;
            if at > packet.len() {
                return None;
            }
        }
    };
    let mut at = 12usize;
    for _ in 0..qd {
        let Some(next) = skip_name(at) else { return addrs };
        at = next + 4; // QTYPE + QCLASS
        if at > packet.len() {
            return addrs;
        }
    }
    for _ in 0..an {
        let Some(next) = skip_name(at) else { return addrs };
        at = next;
        if at + 10 > packet.len() {
            return addrs;
        }
        let rtype = u16::from_be_bytes([packet[at], packet[at + 1]]);
        let rdlen = u16::from_be_bytes([packet[at + 8], packet[at + 9]]) as usize;
        let rdata = at + 10;
        if rdata + rdlen > packet.len() {
            return addrs;
        }
        match (rtype, rdlen) {
            (1, 4) => addrs.push(IpAddr::V4(Ipv4Addr::new(
                packet[rdata],
                packet[rdata + 1],
                packet[rdata + 2],
                packet[rdata + 3],
            ))),
            (28, 16) => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&packet[rdata..rdata + 16]);
                addrs.push(IpAddr::V6(octets.into()));
            }
            _ => {}
        }
        at = rdata + rdlen;
    }
    addrs
}

// ------------------------------------------------ auto-refresh

/// Auto-refresh choices (hours; 0 = manual only).
pub const AUTO_REFRESH_PRESETS: &[u32] = &[0, 6, 12, 24];

pub fn next_auto_refresh(current_hours: u32) -> u32 {
    let index = AUTO_REFRESH_PRESETS
        .iter()
        .position(|&h| h == current_hours)
        .unwrap_or(usize::MAX);
    AUTO_REFRESH_PRESETS[(index.wrapping_add(1)) % AUTO_REFRESH_PRESETS.len()]
}

pub fn auto_refresh_label(hours: u32) -> String {
    if hours == 0 {
        "التحديث التلقائي: يدوي فقط".to_string()
    } else {
        format!("التحديث التلقائي: كل {hours} ساعة")
    }
}

/// Is a background refresh due? Saved data paints first either
/// way (stale-while-revalidate); this only decides whether the
/// network leg runs at all. Manual refresh always runs.
pub fn refresh_due(
    interval_hours: u32,
    fetched_at_unix: i64,
    now_unix: i64,
    manual: bool,
) -> bool {
    if manual || interval_hours == 0 {
        return true;
    }
    if fetched_at_unix <= 0 {
        return true;
    }
    now_unix - fetched_at_unix >= interval_hours as i64 * 3600
}

// ------------------------------------------------ stage timings

/// Measured live-fetch stage timings for the perf lab. Honest
/// labels: ureq does not expose connect/TLS/TTFB separately, so
/// `headers_ms` is connect+TLS+first-response combined, and
/// `dns_ms` is a separate resolver lookup measured on purpose.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StageTimings {
    pub dns_ms: Option<u64>,
    pub headers_ms: Option<u64>,
    pub body_ms: Option<u64>,
    pub parse_ms: Option<u64>,
    pub index_ms: Option<u64>,
    pub first_channel_ms: Option<u64>,
}

impl StageTimings {
    pub fn lines(&self, kind_label: &str) -> Vec<String> {
        let mut lines = Vec::new();
        let mut push = |label: &str, value: Option<u64>| {
            if let Some(ms) = value {
                lines.push(format!("live-{kind_label}-{label} {ms}ms"));
            }
        };
        push("dns-lookup", self.dns_ms);
        push("connect-tls-ttfb-combined", self.headers_ms);
        push("body", self.body_ms);
        push("parse", self.parse_ms);
        push("index", self.index_ms);
        push("first-channel", self.first_channel_ms);
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_stage_has_a_finite_deadline_and_arabic_name() {
        for stage in LoadStage::all() {
            assert!(stage.deadline_secs() > 0 && stage.deadline_secs() <= 120);
            assert!(!stage.arabic().is_empty());
        }
    }

    #[test]
    fn stage_tracker_times_out_with_arabic_reason() {
        let mut tracker = StageTracker::new(LoadStage::Guide, 1_000);
        assert!(tracker.poll(2_000).is_none());
        let outcome = tracker
            .poll(1_000 + LoadStage::Guide.deadline_secs() * 1000)
            .expect("deadline outcome");
        match outcome {
            StageOutcome::Failed(reason) => assert!(reason.contains("مهلة")),
            other => panic!("expected failed, got {other:?}"),
        }
        // Terminal: later polls keep the same outcome.
        assert!(tracker.poll(u64::MAX / 2).is_some());
    }

    #[test]
    fn stage_outcome_from_count_and_summary() {
        assert_eq!(StageOutcome::from_count(0), StageOutcome::Empty);
        assert_eq!(StageOutcome::from_count(7), StageOutcome::Loaded(7));
        let summary = stage_summary(&[
            (LoadStage::Channels, StageOutcome::Loaded(20_464)),
            (LoadStage::Categories, StageOutcome::Loaded(263)),
            (LoadStage::Guide, StageOutcome::Empty),
        ]);
        assert!(summary.contains("20464"));
        assert!(summary.contains("263"));
        assert!(summary.contains("فارغ"));
    }

    #[test]
    fn freeze_policy_waits_when_healthy_or_paused() {
        let policy = FreezePolicy::default();
        assert_eq!(
            policy.decide(&PlaybackObservation {
                playing: true,
                stalled_secs: 3,
                ..Default::default()
            }),
            FreezeAction::Wait
        );
        assert_eq!(
            policy.decide(&PlaybackObservation {
                paused_by_user: true,
                stalled_secs: 999,
                ..Default::default()
            }),
            FreezeAction::Wait
        );
    }

    #[test]
    fn freeze_policy_reconnects_with_backoff_then_gives_up() {
        let policy = FreezePolicy::default();
        let stalled = |done| PlaybackObservation {
            playing: true,
            stalled_secs: policy.stall_secs,
            reconnects_done: done,
            ..Default::default()
        };
        assert_eq!(
            policy.decide(&stalled(0)),
            FreezeAction::Reconnect {
                attempt: 1,
                delay_secs: 1
            }
        );
        assert_eq!(
            policy.decide(&stalled(1)),
            FreezeAction::Reconnect {
                attempt: 2,
                delay_secs: 3
            }
        );
        assert_eq!(
            policy.decide(&stalled(2)),
            FreezeAction::Reconnect {
                attempt: 3,
                delay_secs: 7
            }
        );
        assert_eq!(
            policy.decide(&stalled(3)),
            FreezeAction::NextFallbackOrGiveUp
        );
        // Buffering past grace and hard errors take the same path.
        assert!(matches!(
            policy.decide(&PlaybackObservation {
                buffering_secs: policy.buffering_grace_secs,
                ..Default::default()
            }),
            FreezeAction::Reconnect { .. }
        ));
        assert!(matches!(
            policy.decide(&PlaybackObservation {
                hard_error: true,
                ..Default::default()
            }),
            FreezeAction::Reconnect { .. }
        ));
        assert!(policy.give_up_arabic().contains("إعادة اتصال"));
    }

    #[test]
    fn catchup_correction_steps_and_clamps() {
        assert_eq!(step_catchup_correction(0, 1), 30);
        assert_eq!(step_catchup_correction(30, -1), 0);
        assert_eq!(step_catchup_correction(240, 1), 240);
        assert_eq!(clamp_catchup_correction(47), 30);
        assert_eq!(corrected_window(1_000, 2_000, 30), (2_800, 3_800));
        assert!(correction_label(-60).contains("-60"));
    }

    #[test]
    fn region_filter_matches_tokens_only() {
        let sa = parse_regions("sa, EG");
        assert_eq!(sa, vec!["SA".to_string(), "EG".to_string()]);
        assert!(region_matches("Channel.sa", "Channel", &sa));
        assert!(region_matches("eg.channel", "", &sa));
        assert!(region_matches("x", "News (EG)", &sa));
        assert!(!region_matches("Channel.us", "News USA", &sa));
        assert!(region_matches("anything", "", &[]));
        assert_eq!(next_region_preset("").0, "SA");
        assert!(region_label("SA,AE,KW,QA,BH,OM").contains("الخليج"));
    }

    #[test]
    fn dns_choice_cycle_and_packet_roundtrip() {
        assert_eq!(DnsChoice::from_key("1.1.1.1"), DnsChoice::Cloudflare);
        assert_eq!(DnsChoice::from_key("bogus"), DnsChoice::System);
        assert_eq!(DnsChoice::Quad9.next(), DnsChoice::System);
        let query = dns_query_packet(0x1234, "example.com", 1).expect("query");
        assert_eq!(&query[0..2], &[0x12, 0x34]);
        assert!(dns_query_packet(1, "", 1).is_none());
        assert!(dns_query_packet(1, "a..b", 1).is_none());
        // Hand-built response: one A answer via compression pointer.
        let mut resp = Vec::new();
        resp.extend_from_slice(&0x1234u16.to_be_bytes());
        resp.extend_from_slice(&0x8180u16.to_be_bytes());
        resp.extend_from_slice(&1u16.to_be_bytes());
        resp.extend_from_slice(&1u16.to_be_bytes());
        resp.extend_from_slice(&[0, 0, 0, 0]);
        resp.extend_from_slice(&query[12..]); // question
        resp.extend_from_slice(&[0xC0, 0x0C]); // name pointer
        resp.extend_from_slice(&1u16.to_be_bytes()); // A
        resp.extend_from_slice(&1u16.to_be_bytes()); // IN
        resp.extend_from_slice(&60u32.to_be_bytes()); // TTL
        resp.extend_from_slice(&4u16.to_be_bytes()); // RDLEN
        resp.extend_from_slice(&[93, 184, 216, 34]);
        assert_eq!(
            dns_response_addrs(&resp),
            vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]
        );
        assert!(dns_response_addrs(&[0u8; 4]).is_empty());
        assert!(dns_response_addrs(&resp[..resp.len() - 2]).is_empty());
    }

    #[test]
    fn refresh_due_rules() {
        assert!(refresh_due(0, 100, 200, false));
        assert!(refresh_due(12, 0, 200, false));
        assert!(!refresh_due(12, 1_000, 1_000 + 3600, false));
        assert!(refresh_due(12, 1_000, 1_000 + 12 * 3600, false));
        assert!(refresh_due(12, 1_000, 1_001, true));
        assert_eq!(next_auto_refresh(0), 6);
        assert_eq!(next_auto_refresh(24), 0);
    }

    #[test]
    fn stage_timings_labels_are_honest() {
        let timings = StageTimings {
            dns_ms: Some(12),
            headers_ms: Some(90),
            parse_ms: Some(300),
            ..Default::default()
        };
        let lines = timings.lines("xtream");
        assert!(lines.iter().any(|l| l.contains("dns-lookup 12ms")));
        assert!(lines
            .iter()
            .any(|l| l.contains("connect-tls-ttfb-combined 90ms")));
        assert_eq!(lines.len(), 3);
    }
}
