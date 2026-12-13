//! EMBER Phase 4 IPTV core: pure logic only, no network, no UI.
//!
//! Covers M3U playlists, Xtream Codes (`player_api.php`), Stalker
//! portal (MAG-style handshake), XMLTV / short-EPG guides, favorites
//! + search/filter helpers, and the channel health-check policy
//! state machine from PLAN.md Phase 4:
//!
//! * health checks are opt-in per playlist (default off);
//! * Xtream (and Stalker): exactly 1 concurrent check, never while
//!   anything is playing (each check spends one account connection),
//!   with a delay between checks and an immediate stop of the whole
//!   run when the provider refuses (403 / 429 / 451);
//! * public M3U lists: at most 8 concurrent, same refusal stop.
//!
//! This module is deliberately self-contained (std + serde_json
//! only) so it can be unit-tested on the host. Integration notes:
//! fetch with `crate::core::get_json(url, cap, headers)` /
//! `get_json_timeout(..)` for Xtream/Stalker JSON. M3U and XMLTV are
//! text: `core::get_bytes` works in a pinch but has an 8s timeout
//! and an image `Accept` header, so integration should add a
//! `core::get_text(url, cap, headers, timeout)` (or expose the
//! private `http_raw`) that also returns the HTTP status — the
//! health checker needs the raw status, and `get_json` collapses
//! 403/451 into `CoreError::Server { status }` and 429 into
//! `RateLimited`. Suggested caps: M3U 32 MiB, live-streams JSON
//! 32 MiB, XMLTV 64 MiB.
//!
//! Secrets: Xtream passwords, Stalker MAC/token, stream URLs (they
//! embed credentials/tokens) and EPG URLs are never logged, have
//! redacted `Debug`, and are `#[serde(skip)]` so a cached playlist
//! on disk holds names/groups/logos only — stream URLs must be
//! re-fetched after a restart, by design (see store.rs: secrets
//! never land on disk). Credential configs do not derive
//! `Serialize`; persist them via the secure store only. Use
//! [`redact_url_host`] for any diagnostic that needs a URL.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------- errors

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IptvError {
    /// Base/portal URL missing a scheme or host, or malformed.
    InvalidUrl,
    /// MAC address could not be normalized to XX:XX:XX:XX:XX:XX.
    InvalidMac,
    /// Provider answered but rejected the credentials/account.
    AuthRejected,
    /// Provider says the account/device is blocked.
    Blocked,
    /// A required field was absent from a provider response.
    MissingField(&'static str),
    /// Response shape was not what the protocol promises.
    Parse(&'static str),
}

impl IptvError {
    /// Arabic user-facing message; never contains URLs/credentials.
    pub fn arabic(&self) -> String {
        match self {
            IptvError::InvalidUrl => "رابط الخادم غير صحيح. تحقق منه وحاول مجددًا".into(),
            IptvError::InvalidMac => "عنوان MAC غير صحيح".into(),
            IptvError::AuthRejected => {
                "رفض المزود بيانات الدخول. تحقق من اسم المستخدم وكلمة المرور".into()
            }
            IptvError::Blocked => "الحساب أو الجهاز محظور لدى المزود".into(),
            IptvError::MissingField(_) | IptvError::Parse(_) => {
                "رد غير متوقع من مزود القنوات. حاول مجددًا".into()
            }
        }
    }
}

impl fmt::Display for IptvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Tags only: safe to log, no provider bodies or URLs.
        match self {
            IptvError::InvalidUrl => write!(f, "iptv-invalid-url"),
            IptvError::InvalidMac => write!(f, "iptv-invalid-mac"),
            IptvError::AuthRejected => write!(f, "iptv-auth-rejected"),
            IptvError::Blocked => write!(f, "iptv-blocked"),
            IptvError::MissingField(k) => write!(f, "iptv-missing-field:{k}"),
            IptvError::Parse(k) => write!(f, "iptv-parse:{k}"),
        }
    }
}

impl std::error::Error for IptvError {}

pub type IptvResult<T> = Result<T, IptvError>;

// ------------------------------------------------------------- redaction

/// Host-only form of a URL for diagnostics: `https://host[:port]`.
/// Userinfo, path, query and fragment (where credentials and tokens
/// live) are stripped. Anything unparseable becomes `•••`.
pub fn redact_url_host(url: &str) -> String {
    let Some((scheme, rest)) = url.trim().split_once("://") else {
        return "\u{2022}\u{2022}\u{2022}".into();
    };
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return "\u{2022}\u{2022}\u{2022}".into();
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Strip userinfo (user:pass@host).
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if host_port.is_empty() || host_port.chars().any(|c| c.is_whitespace()) {
        return "\u{2022}\u{2022}\u{2022}".into();
    }
    format!("{}://{}", scheme.to_ascii_lowercase(), host_port)
}

/// Mask an identifier (username, MAC, token) for display: bullets
/// only. Even a tail would help correlate accounts across logs.
fn mask(_value: &str) -> &'static str {
    "\u{2022}\u{2022}\u{2022}"
}

// -------------------------------------------------------------- encoding

/// RFC 3986 percent-encoding (space as %20). Duplicates
/// `core::encode_query` on purpose: this module stays standalone.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Percent-decode (`+` as space, query-string style). Invalid
/// escapes are kept literally; result is lossy UTF-8.
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h << 4) | l);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Base64 decode (standard or URL-safe alphabet, padding optional,
/// whitespace ignored). No `base64` crate is a direct dependency,
/// and short-EPG titles are the only consumer. `None` on any
/// invalid character or impossible length.
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let mut acc: u32 = 0;
    let mut acc_bits: u32 = 0;
    let mut out = Vec::with_capacity(input.len() * 3 / 4 + 3);
    let mut seen_any = false;
    for &b in input.as_bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let v = val(b)?;
        seen_any = true;
        acc = (acc << 6) | v;
        acc_bits += 6;
        if acc_bits >= 8 {
            acc_bits -= 8;
            out.push((acc >> acc_bits) as u8);
        }
    }
    if !seen_any {
        return None;
    }
    // Leftover bits must be a partial byte of padding, not data:
    // 6 leftover bits would mean a dangling single sextet.
    if acc_bits >= 6 {
        return None;
    }
    Some(out)
}

/// Decode a provider string that is *supposed* to be base64 (Xtream
/// short-EPG title/description). Falls back to the raw string when
/// it does not decode to printable UTF-8 — some panels send plain
/// text despite the spec, and a plain word like "News" is itself
/// valid base64 alphabet but decodes to non-UTF-8 bytes.
pub fn decode_maybe_base64(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 4 {
        if let Some(bytes) = base64_decode(trimmed) {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                let printable = !text.is_empty()
                    && text
                        .chars()
                        .all(|c| !c.is_control() || matches!(c, '\n' | '\t'));
                if printable {
                    return text.trim().to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

/// FNV-1a 64-bit, hex. Stable ids for channels without a provider
/// id; not a security hash (never use for secrets).
fn stable_hash(parts: &[&str]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &b in part.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

// ------------------------------------------------------------------ time

/// Days since 1970-01-01 for a civil date (Howard Hinnant's
/// algorithm); avoids a chrono dependency for XMLTV timestamps.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((m + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_to_unix(y: i64, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<i64> {
    if !(1..=12).contains(&mo)
        || !(1..=31).contains(&d)
        || h > 23
        || mi > 59
        || s > 60
        || !(1970..=2100).contains(&y)
    {
        return None;
    }
    Some(
        days_from_civil(y, mo, d) * 86_400 + h as i64 * 3600 + mi as i64 * 60 + s.min(59) as i64,
    )
}

/// XMLTV timestamp: `YYYYMMDDHHMMSS` optionally followed by a zone
/// offset ` +0300` / `-0500`. No offset means UTC (the XMLTV spec
/// default), which is also how most panels emit it.
pub fn xmltv_time_to_unix(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() < 12 {
        return None;
    }
    let num = |a: usize, b: usize| digits[a..b].parse::<i64>().ok();
    let base = civil_to_unix(
        num(0, 4)?,
        num(4, 6)? as u32,
        num(6, 8)? as u32,
        num(8, 10)? as u32,
        num(10, 12)? as u32,
        if digits.len() >= 14 {
            num(12, 14)? as u32
        } else {
            0
        },
    )?;
    let rest = raw[digits.len()..].trim();
    if rest.is_empty() {
        return Some(base);
    }
    // Zone: +HHMM / -HHMM (a colon, +HH:MM, is tolerated).
    let sign: i64 = match rest.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let zone_digits: String = rest[1..].chars().filter(|c| c.is_ascii_digit()).collect();
    if zone_digits.len() != 4 {
        return None;
    }
    let zh: i64 = zone_digits[0..2].parse().ok()?;
    let zm: i64 = zone_digits[2..4].parse().ok()?;
    if zh > 14 || zm > 59 {
        return None;
    }
    Some(base - sign * (zh * 3600 + zm * 60))
}

/// `YYYY-MM-DD HH:MM:SS` (Xtream short-EPG fallback when the
/// `*_timestamp` fields are missing). Panels emit this in server
/// local time with no zone; treated as UTC, so prefer timestamps.
pub fn naive_datetime_to_unix(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let (date, time) = raw.split_once([' ', 'T'])?;
    let mut d = date.split('-');
    let y: i64 = d.next()?.parse().ok()?;
    let mo: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    let mut t = time.split(':');
    let h: u32 = t.next()?.parse().ok()?;
    let mi: u32 = t.next().unwrap_or("0").parse().ok()?;
    let s: u32 = t
        .next()
        .unwrap_or("0")
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0);
    civil_to_unix(y, mo, day, h, mi, s)
}

// ------------------------------------------------------------ JSON utils

/// Tolerant field readers: Xtream/Stalker panels freely mix numbers
/// and numeric strings, `null` and `""`.
fn jstr(v: &serde_json::Value, key: &str) -> Option<String> {
    match v.get(key)? {
        serde_json::Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn ji64(v: &serde_json::Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn ju32(v: &serde_json::Value, key: &str) -> Option<u32> {
    ji64(v, key).and_then(|n| u32::try_from(n).ok())
}

fn jbool(v: &serde_json::Value, key: &str) -> bool {
    match v.get(key) {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(serde_json::Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        }
        _ => false,
    }
}

/// The array a provider means: the value itself, or under `js`,
/// `js.data`, `data`, `epg_listings`, … depending on the endpoint.
fn jarray<'a>(v: &'a serde_json::Value, keys: &[&str]) -> Option<&'a Vec<serde_json::Value>> {
    if let Some(a) = v.as_array() {
        return Some(a);
    }
    for key in keys {
        if let Some(a) = v.get(key).and_then(|x| x.as_array()) {
            return Some(a);
        }
        if let Some(a) = v
            .get("js")
            .and_then(|js| js.get(key))
            .and_then(|x| x.as_array())
        {
            return Some(a);
        }
    }
    v.get("js").and_then(|js| js.as_array())
}

// --------------------------------------------------------------- structs

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaylistKind {
    M3u,
    Xtream,
    Stalker,
}

impl PlaylistKind {
    /// Health-check concurrency ceiling for this kind (PLAN.md:
    /// Xtream 1, public M3U up to 8; Stalker is an account too, so
    /// it gets the Xtream treatment).
    pub fn health_max_concurrent(self) -> usize {
        match self {
            PlaylistKind::M3u => 8,
            PlaylistKind::Xtream | PlaylistKind::Stalker => 1,
        }
    }
    /// Default pause between health checks, milliseconds.
    pub fn health_default_delay_ms(self) -> u64 {
        match self {
            PlaylistKind::M3u => 250,
            PlaylistKind::Xtream | PlaylistKind::Stalker => 1500,
        }
    }
}

/// Label of the synthetic group for channels with no group.
pub const UNGROUPED_LABEL: &str = "بدون مجموعة";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    /// Provider category id when there is one (Xtream/Stalker),
    /// otherwise the group name itself; `""` for ungrouped.
    pub id: String,
    pub name: String,
    pub channel_count: usize,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    /// Stable within its playlist (`xtream:123`, `stalker:45`,
    /// `m3u:<hash>`). Favorites key on playlist id + this id.
    pub id: String,
    pub name: String,
    /// Group/category display name, when known.
    pub group: Option<String>,
    /// Provider category id, when the source has one.
    pub group_id: Option<String>,
    pub logo_url: Option<String>,
    /// EPG matching id (`tvg-id` / `epg_channel_id`).
    pub epg_id: Option<String>,
    /// Provider channel number, when given.
    pub number: Option<u32>,
    /// Catch-up/archive depth in days, when advertised.
    pub catchup_days: Option<u32>,
    /// Direct stream URL. Secret-bearing (Xtream embeds the
    /// password, M3U often a token): redacted in `Debug`, never
    /// serialized to disk.
    #[serde(skip)]
    pub url: Option<String>,
    /// Stalker `cmd` that must be exchanged via `create_link`
    /// before playback. Same secrecy rules as `url`.
    #[serde(skip)]
    pub resolve_cmd: Option<String>,
    /// Extra request headers the source demands (M3U `EXTVLCOPT`
    /// user-agent/referrer, `url|Header=…` suffix). Values may
    /// carry tokens: redacted in `Debug`, never serialized.
    #[serde(skip)]
    pub headers: Vec<(String, String)>,
}

impl Channel {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Channel {
            id: id.into(),
            name: name.into(),
            group: None,
            group_id: None,
            logo_url: None,
            epg_id: None,
            number: None,
            catchup_days: None,
            url: None,
            resolve_cmd: None,
            headers: Vec::new(),
        }
    }
    /// Playable right now (has a direct URL).
    pub fn is_playable(&self) -> bool {
        self.url.as_deref().is_some_and(|u| !u.is_empty())
    }
    /// Needs a Stalker `create_link` round-trip before playback.
    pub fn needs_resolve(&self) -> bool {
        !self.is_playable() && self.resolve_cmd.is_some()
    }
    /// Host-only label of the stream URL, safe for diagnostics/UI.
    pub fn host_label(&self) -> Option<String> {
        self.url.as_deref().map(redact_url_host)
    }
}

impl fmt::Debug for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Channel")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("group", &self.group)
            .field("group_id", &self.group_id)
            .field("logo_url", &self.logo_url.as_deref().map(redact_url_host))
            .field("epg_id", &self.epg_id)
            .field("number", &self.number)
            .field("catchup_days", &self.catchup_days)
            .field("url", &self.url.as_deref().map(redact_url_host))
            .field(
                "resolve_cmd",
                &self.resolve_cmd.as_ref().map(|_| mask("")),
            )
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub kind: PlaylistKind,
    pub channels: Vec<Channel>,
    pub groups: Vec<Group>,
    /// XMLTV guide URL when the source advertises one. May embed
    /// credentials (Xtream): redacted in `Debug`, never serialized.
    #[serde(skip)]
    pub epg_url: Option<String>,
    pub fetched_at_unix: i64,
}

impl Playlist {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        kind: PlaylistKind,
        channels: Vec<Channel>,
    ) -> Self {
        let mut playlist = Playlist {
            id: id.into(),
            name: name.into(),
            kind,
            channels,
            groups: Vec::new(),
            epg_url: None,
            fetched_at_unix: 0,
        };
        playlist.refresh_groups();
        playlist
    }

    /// Rebuild `groups` from channels (first-seen order, counts).
    /// Call after replacing channels or merging category names.
    /// Provider category order is preserved by seeding `groups`
    /// before calling this: existing groups keep their position.
    pub fn refresh_groups(&mut self) {
        let derived = groups_from_channels(&self.channels);
        if self.groups.is_empty() {
            self.groups = derived;
            return;
        }
        // Keep the seeded order (e.g. Xtream category order), refresh
        // counts, drop empties, append any group the seed missed.
        let mut merged: Vec<Group> = Vec::new();
        for seeded in self.groups.drain(..) {
            if let Some(found) = derived
                .iter()
                .find(|g| g.id == seeded.id && g.name == seeded.name)
            {
                merged.push(found.clone());
            }
        }
        for g in derived {
            if !merged.iter().any(|m| m.id == g.id && m.name == g.name) {
                merged.push(g);
            }
        }
        self.groups = merged;
    }

    pub fn channels_in_group<'a>(&'a self, group: &Group) -> Vec<&'a Channel> {
        self.channels
            .iter()
            .filter(|c| channel_in_group(c, group))
            .collect()
    }

    pub fn search<'a>(&'a self, query: &str) -> Vec<&'a Channel> {
        search_channels(&self.channels, query)
    }

    pub fn channel_by_id(&self, id: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }
}

impl fmt::Debug for Playlist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Playlist")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("channels", &self.channels.len())
            .field("groups", &self.groups.len())
            .field("epg_url", &self.epg_url.as_deref().map(redact_url_host))
            .field("fetched_at_unix", &self.fetched_at_unix)
            .finish()
    }
}

/// Does a channel belong to a group? Matches provider id when both
/// sides have one, else the display name; the synthetic ungrouped
/// group (`id == ""`) matches channels with neither.
pub fn channel_in_group(channel: &Channel, group: &Group) -> bool {
    if group.id.is_empty() {
        return channel.group.is_none() && channel.group_id.is_none();
    }
    if let Some(gid) = &channel.group_id {
        if gid == &group.id {
            return true;
        }
    }
    channel.group.as_deref() == Some(group.name.as_str())
}

/// Derive groups from channels in first-seen order with counts.
/// Ungrouped channels collect under [`UNGROUPED_LABEL`] last.
pub fn groups_from_channels(channels: &[Channel]) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    let mut ungrouped = 0usize;
    for channel in channels {
        match (&channel.group_id, &channel.group) {
            (None, None) => ungrouped += 1,
            (gid, name) => {
                let id = gid.clone().unwrap_or_else(|| name.clone().unwrap_or_default());
                let name = name.clone().unwrap_or_else(|| id.clone());
                if let Some(g) = groups.iter_mut().find(|g| g.id == id && g.name == name) {
                    g.channel_count += 1;
                } else {
                    groups.push(Group {
                        id,
                        name,
                        channel_count: 1,
                    });
                }
            }
        }
    }
    if ungrouped > 0 {
        groups.push(Group {
            id: String::new(),
            name: UNGROUPED_LABEL.to_string(),
            channel_count: ungrouped,
        });
    }
    groups
}

// ------------------------------------------------------------------- M3U

/// Hard ceiling so a hostile/broken list cannot OOM the tablet.
/// Far above any real playlist; excess entries are dropped.
pub const MAX_CHANNELS: usize = 200_000;

#[derive(Default)]
struct PendingExtinf {
    name: String,
    tvg_id: Option<String>,
    tvg_name: Option<String>,
    logo: Option<String>,
    group: Option<String>,
    number: Option<u32>,
    catchup_days: Option<u32>,
    headers: Vec<(String, String)>,
}

/// Parse `#EXTINF:` attributes: `key="value"` or `key=value`,
/// keys case-insensitive, quoted values may contain commas/spaces.
/// Returns (attrs, display name after the first unquoted comma).
fn parse_extinf(rest: &str) -> (Vec<(String, String)>, String) {
    // Split attrs from name at the first comma outside quotes.
    let bytes = rest.as_bytes();
    let mut in_quotes = false;
    let mut split = rest.len();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                split = i;
                break;
            }
            _ => {}
        }
    }
    let (attr_part, name) = if split < rest.len() {
        (&rest[..split], rest[split + 1..].trim().to_string())
    } else {
        (rest, String::new())
    };
    // First token is the duration (-1, 0, …); skip it.
    let attr_part = match attr_part.find(char::is_whitespace) {
        Some(i) => &attr_part[i..],
        None => "",
    };
    let mut attrs: Vec<(String, String)> = Vec::new();
    let chars: Vec<char> = attr_part.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < chars.len() && chars[i] != '=' && !chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            // Stray token without '='; skip it.
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            continue;
        }
        let key: String = chars[key_start..i]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        i += 1; // '='
        let value: String = if i < chars.len() && chars[i] == '"' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let v: String = chars[start..i].iter().collect();
            if i < chars.len() {
                i += 1; // closing quote
            }
            v
        } else {
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            chars[start..i].iter().collect()
        };
        if !key.is_empty() {
            attrs.push((key, value.trim().to_string()));
        }
    }
    (attrs, name)
}

fn attr<'a>(attrs: &'a [(String, String)], keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|want| {
        attrs
            .iter()
            .find(|(k, v)| k == want && !v.is_empty())
            .map(|(_, v)| v.as_str())
    })
}

/// `http://…/stream.ts|User-Agent=X&Referer=Y` pipe options used by
/// some lists: split them into headers so the player can send them.
fn split_pipe_headers(raw_url: &str) -> (String, Vec<(String, String)>) {
    let Some((url, opts)) = raw_url.split_once('|') else {
        return (raw_url.trim().to_string(), Vec::new());
    };
    let mut headers = Vec::new();
    for pair in opts.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let key = match k.trim().to_ascii_lowercase().as_str() {
                "user-agent" | "http-user-agent" => "User-Agent",
                "referer" | "referrer" | "http-referrer" => "Referer",
                "cookie" => "Cookie",
                "origin" => "Origin",
                _ => continue,
            };
            headers.push((key.to_string(), percent_decode(v.trim())));
        }
    }
    (url.trim().to_string(), headers)
}

/// Parse an M3U/M3U8 playlist text into a [`Playlist`] (id/name
/// left empty for the caller to set). Handles `#EXTM3U` EPG hints
/// (`x-tvg-url` / `url-tvg`), `#EXTINF` with `tvg-id`, `tvg-logo`,
/// `group-title`, `tvg-name`, `tvg-chno`, `catchup-days`,
/// `#EXTGRP` (sticky group for following entries; an explicit
/// `group-title` wins per channel), `#EXTVLCOPT` user-agent /
/// referrer, pipe-header URL suffixes, BOM and CRLF. Order and
/// duplicates are preserved (duplicates are often backup streams);
/// ids are a stable hash of epg-id + name + group, with a numeric
/// suffix for exact duplicates, so favorites survive reordering
/// and token rotation in URLs.
pub fn parse_m3u(text: &str) -> Playlist {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut channels: Vec<Channel> = Vec::new();
    let mut epg_url: Option<String> = None;
    let mut pending: Option<PendingExtinf> = None;
    let mut sticky_group: Option<String> = None;
    let mut seen_ids: Vec<(String, usize)> = Vec::new();

    let push_channel = |channels: &mut Vec<Channel>,
                            seen_ids: &mut Vec<(String, usize)>,
                            mut channel: Channel| {
        let base = channel.id.clone();
        let count = seen_ids
            .iter_mut()
            .find(|(id, _)| *id == base)
            .map(|(_, n)| {
                *n += 1;
                *n
            })
            .unwrap_or_else(|| {
                seen_ids.push((base.clone(), 1));
                1
            });
        if count > 1 {
            channel.id = format!("{base}-{count}");
        }
        if channels.len() < MAX_CHANNELS {
            channels.push(channel);
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTM3U") {
            let (attrs, _) = parse_extinf(&format!("-1{rest}"));
            if let Some(url) = attr(&attrs, &["x-tvg-url", "url-tvg", "tvg-url"]) {
                // May list several guides comma-separated; take first.
                let first = url.split(',').next().unwrap_or("").trim();
                if !first.is_empty() {
                    epg_url = Some(first.to_string());
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let (attrs, name) = parse_extinf(rest);
            // group-title sometimes packs several groups with ';'.
            let group = attr(&attrs, &["group-title", "group"])
                .map(|g| g.split(';').next().unwrap_or("").trim().to_string())
                .filter(|g| !g.is_empty());
            pending = Some(PendingExtinf {
                name,
                tvg_id: attr(&attrs, &["tvg-id"]).map(str::to_string),
                tvg_name: attr(&attrs, &["tvg-name"]).map(str::to_string),
                logo: attr(&attrs, &["tvg-logo", "logo"]).map(str::to_string),
                group,
                number: attr(&attrs, &["tvg-chno", "channel-number", "ch-number"])
                    .and_then(|n| n.parse::<u32>().ok()),
                catchup_days: attr(&attrs, &["catchup-days", "timeshift", "catchup"])
                    .and_then(|n| n.parse::<u32>().ok())
                    .filter(|&d| d > 0),
                headers: Vec::new(),
            });
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTGRP:") {
            let group = rest.trim();
            sticky_group = if group.is_empty() {
                None
            } else {
                Some(group.to_string())
            };
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTVLCOPT:") {
            if let (Some(p), Some((k, v))) = (pending.as_mut(), rest.split_once('=')) {
                let key = match k.trim().to_ascii_lowercase().as_str() {
                    "http-user-agent" => Some("User-Agent"),
                    "http-referrer" | "http-referer" => Some("Referer"),
                    _ => None,
                };
                if let Some(key) = key {
                    p.headers.push((key.to_string(), v.trim().to_string()));
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue; // #KODIPROP, comments, variant tags, …
        }
        // A URL line completes the pending EXTINF (or stands alone).
        let (url, pipe_headers) = split_pipe_headers(line);
        if url.is_empty() {
            continue;
        }
        let p = pending.take().unwrap_or_default();
        let name = if !p.name.is_empty() {
            p.name
        } else if let Some(tvg_name) = p.tvg_name {
            tvg_name
        } else {
            // Bare URL: name it after the last path segment.
            let stem = url
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .rsplit('/')
                .next()
                .unwrap_or("")
                .rsplit('.')
                .last()
                .unwrap_or("")
                .trim();
            if stem.is_empty() {
                "قناة".to_string()
            } else {
                percent_decode(stem)
            }
        };
        let group = p.group.or_else(|| sticky_group.clone());
        let id = format!(
            "m3u:{}",
            stable_hash(&[
                p.tvg_id.as_deref().unwrap_or(""),
                &name,
                group.as_deref().unwrap_or(""),
            ])
        );
        let mut channel = Channel::new(id, name);
        channel.group = group;
        channel.logo_url = p.logo;
        channel.epg_id = p.tvg_id;
        channel.number = p.number;
        channel.catchup_days = p.catchup_days;
        channel.url = Some(url);
        channel.headers = p.headers;
        channel.headers.extend(pipe_headers);
        push_channel(&mut channels, &mut seen_ids, channel);
    }

    let mut playlist = Playlist::new("", "", PlaylistKind::M3u, channels);
    playlist.epg_url = epg_url;
    playlist
}

/// Bytes variant: playlists in the wild are not always UTF-8.
pub fn parse_m3u_bytes(bytes: &[u8]) -> Playlist {
    parse_m3u(&String::from_utf8_lossy(bytes))
}

// -------------------------------------------------- favorites / search

/// Favorite keys are `"<playlist_id>:<channel_id>"` so the same
/// provider id in two playlists never collides.
pub fn favorite_key(playlist_id: &str, channel_id: &str) -> String {
    format!("{playlist_id}:{channel_id}")
}

/// Persistable set of favorite keys (safe to store as JSON: ids
/// only, no URLs or credentials).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Favorites {
    pub keys: BTreeSet<String>,
}

impl Favorites {
    pub fn new() -> Self {
        Favorites::default()
    }
    pub fn contains(&self, playlist_id: &str, channel_id: &str) -> bool {
        self.keys.contains(&favorite_key(playlist_id, channel_id))
    }
    /// Toggle and return the new state (`true` = now favorite).
    pub fn toggle(&mut self, playlist_id: &str, channel_id: &str) -> bool {
        let key = favorite_key(playlist_id, channel_id);
        if self.keys.remove(&key) {
            false
        } else {
            self.keys.insert(key);
            true
        }
    }
    pub fn len(&self) -> usize {
        self.keys.len()
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
    /// Favorite channels of a playlist, in playlist order.
    pub fn channels_of<'a>(&self, playlist: &'a Playlist) -> Vec<&'a Channel> {
        playlist
            .channels
            .iter()
            .filter(|c| self.contains(&playlist.id, &c.id))
            .collect()
    }
}

/// Search normalization: lowercase, Arabic diacritics/tatweel
/// stripped, hamza/ya/ta-marbuta variants folded (أإآ→ا, ة→ه,
/// ى→ي, ؤ→و, ئ→ي), common Latin accents folded, whitespace
/// collapsed. Applied to both query and channel names/groups.
pub fn normalize_search(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let mapped = match c {
            '\u{0640}' | '\u{064b}'..='\u{0652}' | '\u{0670}' => continue,
            'أ' | 'إ' | 'آ' | 'ٱ' => 'ا',
            'ة' => 'ه',
            'ى' => 'ي',
            'ؤ' => 'و',
            'ئ' => 'ي',
            'à' | 'á' | 'â' | 'ä' | 'ã' => 'a',
            'è' | 'é' | 'ê' | 'ë' => 'e',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ò' | 'ó' | 'ô' | 'ö' | 'õ' => 'o',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            other => other,
        };
        for lower in mapped.to_lowercase() {
            if lower.is_whitespace() {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
            } else {
                out.push(lower);
            }
        }
    }
    out.trim_end().to_string()
}

/// Ranked substring search over name (then group). Empty query
/// returns everything in playlist order. Ranks: exact name, name
/// prefix, word prefix, name substring, group substring; ties keep
/// playlist order.
pub fn search_channels<'a>(channels: &'a [Channel], query: &str) -> Vec<&'a Channel> {
    rank_channels(channels.iter().collect(), query)
}

fn rank_channels<'a>(channels: Vec<&'a Channel>, query: &str) -> Vec<&'a Channel> {
    let q = normalize_search(query);
    if q.is_empty() {
        return channels;
    }
    let mut scored: Vec<(u8, usize, &Channel)> = Vec::new();
    for (index, channel) in channels.into_iter().enumerate() {
        let name = normalize_search(&channel.name);
        let rank = if name == q {
            0
        } else if name.starts_with(&q) {
            1
        } else if name.split(' ').any(|w| w.starts_with(&q)) {
            2
        } else if name.contains(&q) {
            3
        } else if channel
            .group
            .as_deref()
            .is_some_and(|g| normalize_search(g).contains(&q))
        {
            4
        } else {
            continue;
        };
        scored.push((rank, index, channel));
    }
    scored.sort_by_key(|(rank, index, _)| (*rank, *index));
    scored.into_iter().map(|(_, _, c)| c).collect()
}

/// Combined filter for the channel grid: optional group, optional
/// favorites-only, optional search query. With a query the result
/// is search-ranked; without, playlist order is kept.
pub fn filter_channels<'a>(
    playlist: &'a Playlist,
    group: Option<&Group>,
    favorites: Option<&Favorites>,
    query: &str,
) -> Vec<&'a Channel> {
    let base: Vec<&Channel> = playlist
        .channels
        .iter()
        .filter(|c| group.is_none_or(|g| channel_in_group(c, g)))
        .filter(|c| {
            favorites.is_none_or(|f| f.contains(&playlist.id, &c.id))
        })
        .collect();
    rank_channels(base, query)
}

/// Sort by provider number (unnumbered last), then name.
pub fn sort_channels_by_number(channels: &mut [Channel]) {
    channels.sort_by(|a, b| {
        a.number
            .unwrap_or(u32::MAX)
            .cmp(&b.number.unwrap_or(u32::MAX))
            .then_with(|| normalize_search(&a.name).cmp(&normalize_search(&b.name)))
    });
}

/// Sort by normalized name (Arabic variants folded).
pub fn sort_channels_by_name(channels: &mut [Channel]) {
    channels.sort_by(|a, b| normalize_search(&a.name).cmp(&normalize_search(&b.name)));
}

// ---------------------------------------------------------------- Xtream

/// Normalize a provider base URL: require http/https + host, strip
/// query/fragment/trailing slash and any well-known endpoint suffix
/// the user may have pasted (`/player_api.php`, `/get.php`, …).
/// Returns the base plus the pasted query string, if any, so
/// credentials embedded in a pasted `get.php?username=…` link can
/// be recovered instead of rejected.
fn normalize_base_url(raw: &str) -> IptvResult<(String, Option<String>)> {
    let raw = raw.trim();
    let (before_fragment, _) = match raw.split_once('#') {
        Some((a, _)) => (a, ()),
        None => (raw, ()),
    };
    let (base, query) = match before_fragment.split_once('?') {
        Some((a, q)) => (a, Some(q.to_string())),
        None => (before_fragment, None),
    };
    let Some((scheme, rest)) = base.split_once("://") else {
        return Err(IptvError::InvalidUrl);
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(IptvError::InvalidUrl);
    }
    let rest = rest.trim_end_matches('/');
    let host = rest.split('/').next().unwrap_or("");
    let host_only = host.rsplit('@').next().unwrap_or("");
    if host_only.is_empty() || host.chars().any(|c| c.is_whitespace()) {
        return Err(IptvError::InvalidUrl);
    }
    let mut path = rest[host.len()..].to_string();
    for suffix in [
        "/player_api.php",
        "/get.php",
        "/xmltv.php",
        "/portal.php",
        "/enigma2.php",
    ] {
        if let Some(stripped) = path.strip_suffix(suffix) {
            path = stripped.to_string();
            break;
        }
    }
    Ok((format!("{scheme}://{host}{path}"), query))
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k == key && !v.is_empty() {
            Some(percent_decode(v))
        } else {
            None
        }
    })
}

/// Xtream Codes account. No `Serialize`: store via the secure
/// store. `Debug` shows the host only.
#[derive(Clone, PartialEq, Eq)]
pub struct XtreamConfig {
    /// Normalized base, e.g. `http://host:8080` (no trailing slash).
    pub base_url: String,
    pub username: String,
    pub password: String,
}

impl XtreamConfig {
    /// Accepts a bare host URL or a pasted `player_api.php` /
    /// `get.php?username=…&password=…` link; explicit username /
    /// password arguments win over ones recovered from the link.
    pub fn new(base_url: &str, username: &str, password: &str) -> IptvResult<Self> {
        let (base, query) = normalize_base_url(base_url)?;
        let username = if username.trim().is_empty() {
            query
                .as_deref()
                .and_then(|q| query_param(q, "username"))
                .unwrap_or_default()
        } else {
            username.trim().to_string()
        };
        let password = if password.is_empty() {
            query
                .as_deref()
                .and_then(|q| query_param(q, "password"))
                .unwrap_or_default()
        } else {
            password.to_string()
        };
        if username.is_empty() || password.is_empty() {
            return Err(IptvError::MissingField("xtream-credentials"));
        }
        Ok(XtreamConfig {
            base_url: base,
            username,
            password,
        })
    }

    pub fn host_label(&self) -> String {
        redact_url_host(&self.base_url)
    }

    /// `player_api.php` URL. CONTAINS CREDENTIALS: fetch it, never
    /// log it or put it in an error/diagnostic.
    pub fn player_api_url(&self, action: Option<&str>, extra: &[(&str, &str)]) -> String {
        let mut url = format!(
            "{}/player_api.php?username={}&password={}",
            self.base_url,
            percent_encode(&self.username),
            percent_encode(&self.password)
        );
        if let Some(action) = action {
            url.push_str("&action=");
            url.push_str(&percent_encode(action));
        }
        for (k, v) in extra {
            url.push('&');
            url.push_str(&percent_encode(k));
            url.push('=');
            url.push_str(&percent_encode(v));
        }
        url
    }

    /// Account info (no action): auth, expiry, connection limits.
    pub fn account_url(&self) -> String {
        self.player_api_url(None, &[])
    }
    pub fn live_categories_url(&self) -> String {
        self.player_api_url(Some("get_live_categories"), &[])
    }
    /// All live streams, or one category when `category_id` is set.
    pub fn live_streams_url(&self, category_id: Option<&str>) -> String {
        match category_id {
            Some(id) if !id.is_empty() => {
                self.player_api_url(Some("get_live_streams"), &[("category_id", id)])
            }
            _ => self.player_api_url(Some("get_live_streams"), &[]),
        }
    }
    /// Short EPG for one stream (titles/descriptions base64).
    pub fn short_epg_url(&self, stream_id: i64, limit: u32) -> String {
        self.player_api_url(
            Some("get_short_epg"),
            &[
                ("stream_id", &stream_id.to_string()),
                ("limit", &limit.clamp(1, 50).to_string()),
            ],
        )
    }
    /// Full XMLTV guide. CONTAINS CREDENTIALS, same rules as above.
    pub fn xmltv_url(&self) -> String {
        format!(
            "{}/xmltv.php?username={}&password={}",
            self.base_url,
            percent_encode(&self.username),
            percent_encode(&self.password)
        )
    }
    /// The account as an M3U link (fallback / export). Secret.
    pub fn m3u_url(&self) -> String {
        format!(
            "{}/get.php?username={}&password={}&type=m3u_plus&output=ts",
            self.base_url,
            percent_encode(&self.username),
            percent_encode(&self.password)
        )
    }
    /// Direct live stream URL `{base}/live/{user}/{pass}/{id}.{ext}`.
    /// `ext` is sanitized to alphanumerics (`ts` default, `m3u8`
    /// when the panel's `allowed_output_formats` prefers it).
    /// CONTAINS THE PASSWORD: hand to the player, never log.
    pub fn stream_url(&self, stream_id: i64, ext: &str) -> String {
        let ext: String = ext.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let ext = if ext.is_empty() { "ts".to_string() } else { ext };
        format!(
            "{}/live/{}/{}/{}.{}",
            self.base_url,
            percent_encode(&self.username),
            percent_encode(&self.password),
            stream_id,
            ext
        )
    }
}

impl fmt::Debug for XtreamConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XtreamConfig")
            .field("base_url", &self.host_label())
            .field("username", &mask(&self.username))
            .field("password", &mask(&self.password))
            .finish()
    }
}

/// Parsed `player_api.php` account block. Username deliberately
/// not retained. Connection limits feed the health-check policy:
/// a check must never spend a connection the account does not have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XtreamAccount {
    pub status: String,
    pub exp_date_unix: Option<i64>,
    pub max_connections: Option<u32>,
    pub active_cons: Option<u32>,
    pub allowed_output_formats: Vec<String>,
    pub is_trial: bool,
}

impl XtreamAccount {
    pub fn is_active(&self) -> bool {
        self.status.eq_ignore_ascii_case("active")
    }
    /// `Some(true)` when a spare connection exists, `Some(false)`
    /// when the account is at its limit, `None` when the panel did
    /// not say (health policy then relies on its own 1-concurrent
    /// + never-during-playback rules).
    pub fn has_connection_headroom(&self) -> Option<bool> {
        match (self.max_connections, self.active_cons) {
            (Some(max), Some(active)) => Some(active < max),
            _ => None,
        }
    }
    /// Preferred stream extension from `allowed_output_formats`.
    pub fn preferred_ext(&self) -> &'static str {
        if self
            .allowed_output_formats
            .iter()
            .any(|f| f.eq_ignore_ascii_case("ts"))
        {
            "ts"
        } else if self
            .allowed_output_formats
            .iter()
            .any(|f| f.eq_ignore_ascii_case("m3u8"))
        {
            "m3u8"
        } else {
            "ts"
        }
    }
}

/// Parse the account response. `auth: 0` (or a missing `user_info`)
/// is an honest [`IptvError::AuthRejected`], not an empty account.
pub fn parse_xtream_account(v: &serde_json::Value) -> IptvResult<XtreamAccount> {
    let info = v
        .get("user_info")
        .ok_or(IptvError::MissingField("user_info"))?;
    if !jbool(info, "auth") {
        return Err(IptvError::AuthRejected);
    }
    let allowed = info
        .get("allowed_output_formats")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(XtreamAccount {
        status: jstr(info, "status").unwrap_or_default(),
        exp_date_unix: ji64(info, "exp_date").filter(|&t| t > 0),
        max_connections: ju32(info, "max_connections"),
        active_cons: ju32(info, "active_cons"),
        allowed_output_formats: allowed,
        is_trial: jbool(info, "is_trial"),
    })
}

/// `get_live_categories` → groups (counts filled later by
/// [`Playlist::refresh_groups`] once streams are known).
pub fn parse_xtream_categories(v: &serde_json::Value) -> Vec<Group> {
    let Some(rows) = jarray(v, &[]) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let id = jstr(row, "category_id")?;
            let name = jstr(row, "category_name").unwrap_or_else(|| id.clone());
            Some(Group {
                id,
                name,
                channel_count: 0,
            })
        })
        .collect()
}

/// `get_live_streams` → channels. With `config`, each channel gets
/// its direct stream URL (or the panel's `direct_source` when set);
/// without, URLs stay `None` and only metadata is kept (safe to
/// cache). `categories` supplies group display names.
pub fn parse_xtream_live_streams(
    v: &serde_json::Value,
    config: Option<&XtreamConfig>,
    ext: &str,
    categories: &[Group],
) -> Vec<Channel> {
    let Some(rows) = jarray(v, &[]) else {
        return Vec::new();
    };
    let mut channels = Vec::with_capacity(rows.len().min(MAX_CHANNELS));
    for row in rows.iter().take(MAX_CHANNELS) {
        let Some(stream_id) = ji64(row, "stream_id") else {
            continue;
        };
        let name = jstr(row, "name").unwrap_or_else(|| format!("قناة {stream_id}"));
        let group_id = jstr(row, "category_id");
        let group = group_id.as_ref().and_then(|gid| {
            categories
                .iter()
                .find(|g| &g.id == gid)
                .map(|g| g.name.clone())
        });
        let mut channel = Channel::new(format!("xtream:{stream_id}"), name);
        channel.group = group;
        channel.group_id = group_id;
        channel.logo_url = jstr(row, "stream_icon");
        channel.epg_id = jstr(row, "epg_channel_id");
        channel.number = ju32(row, "num");
        channel.catchup_days = if jbool(row, "tv_archive") {
            ju32(row, "tv_archive_duration").filter(|&d| d > 0)
        } else {
            None
        };
        if let Some(config) = config {
            channel.url = Some(match jstr(row, "direct_source") {
                Some(direct) if direct.starts_with("http") => direct,
                _ => config.stream_url(stream_id, ext),
            });
        }
        channels.push(channel);
    }
    channels
}

/// Assemble a playlist from Xtream categories + live-streams JSON,
/// preserving provider category order and wiring the XMLTV URL.
pub fn xtream_playlist(
    id: &str,
    name: &str,
    config: &XtreamConfig,
    ext: &str,
    categories_json: &serde_json::Value,
    streams_json: &serde_json::Value,
) -> Playlist {
    let categories = parse_xtream_categories(categories_json);
    let channels = parse_xtream_live_streams(streams_json, Some(config), ext, &categories);
    let mut playlist = Playlist::new(id, name, PlaylistKind::Xtream, channels);
    playlist.groups = categories;
    playlist.refresh_groups();
    playlist.epg_url = Some(config.xmltv_url());
    playlist
}

// ------------------------------------------------------------------- EPG

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpgProgram {
    /// Guide channel id (`tvg-id` / `epg_channel_id` / XMLTV id).
    pub channel_id: String,
    pub title: String,
    pub description: Option<String>,
    pub start_unix: i64,
    pub end_unix: i64,
}

impl EpgProgram {
    pub fn is_live_at(&self, now_unix: i64) -> bool {
        self.start_unix <= now_unix && now_unix < self.end_unix
    }
    /// Elapsed fraction 0.0..=1.0 while live, else `None`.
    pub fn progress_fraction(&self, now_unix: i64) -> Option<f32> {
        if !self.is_live_at(now_unix) || self.end_unix <= self.start_unix {
            return None;
        }
        Some((now_unix - self.start_unix) as f32 / (self.end_unix - self.start_unix) as f32)
    }
}

/// Now/next from a program list (any order): the program covering
/// `now_unix`, and the first starting after it (or after now when
/// nothing is live). Gaps are reported honestly as `None`.
pub fn now_next<'a>(
    programs: &'a [EpgProgram],
    now_unix: i64,
) -> (Option<&'a EpgProgram>, Option<&'a EpgProgram>) {
    let mut now: Option<&EpgProgram> = None;
    let mut next: Option<&EpgProgram> = None;
    for program in programs {
        if program.is_live_at(now_unix) {
            if now.is_none_or(|n| program.start_unix > n.start_unix) {
                now = Some(program);
            }
        } else if program.start_unix > now_unix
            && next.is_none_or(|n| program.start_unix < n.start_unix)
        {
            next = Some(program);
        }
    }
    (now, next)
}

/// `get_short_epg` → programs. Titles/descriptions are base64 per
/// spec (plain-text panels tolerated). `*_timestamp` fields win
/// over the zone-less `start`/`end` strings.
pub fn parse_xtream_short_epg(v: &serde_json::Value, channel_id: &str) -> Vec<EpgProgram> {
    let Some(rows) = jarray(v, &["epg_listings"]) else {
        return Vec::new();
    };
    let mut programs: Vec<EpgProgram> = rows
        .iter()
        .filter_map(|row| {
            let start = ji64(row, "start_timestamp")
                .filter(|&t| t > 0)
                .or_else(|| jstr(row, "start").and_then(|s| naive_datetime_to_unix(&s)))?;
            let end = ji64(row, "stop_timestamp")
                .filter(|&t| t > 0)
                .or_else(|| ji64(row, "end_timestamp").filter(|&t| t > 0))
                .or_else(|| jstr(row, "end").and_then(|s| naive_datetime_to_unix(&s)))?;
            let title = jstr(row, "title")
                .map(|t| decode_maybe_base64(&t))
                .unwrap_or_default();
            Some(EpgProgram {
                channel_id: jstr(row, "channel_id")
                    .unwrap_or_else(|| channel_id.to_string()),
                title,
                description: jstr(row, "description")
                    .map(|d| decode_maybe_base64(&d))
                    .filter(|d| !d.is_empty()),
                start_unix: start,
                end_unix: end,
            })
        })
        .collect();
    programs.sort_by_key(|p| p.start_unix);
    programs
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XmltvChannel {
    pub id: String,
    pub name: String,
}

/// Parsed XMLTV guide: channel id→name map plus all programmes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct XmltvGuide {
    pub channels: Vec<XmltvChannel>,
    pub programmes: Vec<EpgProgram>,
}

impl XmltvGuide {
    pub fn programmes_for<'a>(&'a self, channel_id: &str) -> Vec<&'a EpgProgram> {
        let mut list: Vec<&EpgProgram> = self
            .programmes
            .iter()
            .filter(|p| p.channel_id == channel_id)
            .collect();
        list.sort_by_key(|p| p.start_unix);
        list
    }
    pub fn now_next(
        &self,
        channel_id: &str,
        now_unix: i64,
    ) -> (Option<&EpgProgram>, Option<&EpgProgram>) {
        let mut now: Option<&EpgProgram> = None;
        let mut next: Option<&EpgProgram> = None;
        for program in self
            .programmes
            .iter()
            .filter(|p| p.channel_id == channel_id)
        {
            if program.is_live_at(now_unix) {
                if now.is_none_or(|n| program.start_unix > n.start_unix) {
                    now = Some(program);
                }
            } else if program.start_unix > now_unix
                && next.is_none_or(|n| program.start_unix < n.start_unix)
            {
                next = Some(program);
            }
        }
        (now, next)
    }
    pub fn channel_name(&self, channel_id: &str) -> Option<&str> {
        self.channels
            .iter()
            .find(|c| c.id == channel_id)
            .map(|c| c.name.as_str())
    }
}

/// Decode XML entities (`&amp;`, `&#123;`, `&#x7B;`, …). Unknown
/// entities are left as-is rather than dropping text.
fn xml_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(end) = tail.find(';').filter(|&e| e <= 12) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded: Option<String> = match entity {
            "amp" => Some("&".into()),
            "lt" => Some("<".into()),
            "gt" => Some(">".into()),
            "quot" => Some("\"".into()),
            "apos" => Some("'".into()),
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x").or(entity.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok()
                } else {
                    None
                };
                code.and_then(char::from_u32).map(|c| c.to_string())
            }
        };
        match decoded {
            Some(text) => out.push_str(&text),
            None => out.push_str(&tail[..=end]),
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Attributes of one XML tag body (`start="…" channel='…'`).
fn xml_attrs(tag_body: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let chars: Vec<char> = tag_body.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == '/') {
            i += 1;
        }
        let key_start = i;
        while i < chars.len() && chars[i] != '=' && !chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            break;
        }
        let key: String = chars[key_start..i].iter().collect();
        i += 1;
        if i >= chars.len() || (chars[i] != '"' && chars[i] != '\'') {
            break;
        }
        let quote = chars[i];
        i += 1;
        let value_start = i;
        while i < chars.len() && chars[i] != quote {
            i += 1;
        }
        let value: String = chars[value_start..i].iter().collect();
        if i < chars.len() {
            i += 1;
        }
        attrs.push((key.to_ascii_lowercase(), xml_unescape(&value)));
    }
    attrs
}

fn xml_attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// Text of the first `<tag …>…</tag>` inside `body`, plus its
/// `lang` attribute. CDATA is unwrapped, entities decoded.
fn xml_child_text(body: &str, tag: &str) -> Vec<(Option<String>, String)> {
    let mut found = Vec::new();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut rest = body;
    while let Some(pos) = rest.find(&open) {
        let after = &rest[pos + open.len()..];
        // Next char must end the tag name (space, '>', '/').
        if !after.starts_with([' ', '\t', '\n', '>', '/']) {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else { break };
        let attrs = xml_attrs(&after[..gt]);
        let inner_start = &after[gt + 1..];
        if after[..gt].trim_end().ends_with('/') {
            rest = inner_start;
            continue;
        }
        let Some(end) = inner_start.find(&close) else {
            break;
        };
        let raw = inner_start[..end].trim();
        let text = if let Some(cdata) = raw
            .strip_prefix("<![CDATA[")
            .and_then(|r| r.strip_suffix("]]>"))
        {
            cdata.trim().to_string()
        } else {
            xml_unescape(raw).trim().to_string()
        };
        found.push((xml_attr(&attrs, "lang").map(str::to_string), text));
        rest = &inner_start[end + close.len()..];
    }
    found
}

/// Pick a localized child: Arabic first, then English, then first
/// non-empty (EMBER artwork/metadata language priority).
fn pick_localized(options: Vec<(Option<String>, String)>) -> Option<String> {
    let non_empty: Vec<&(Option<String>, String)> =
        options.iter().filter(|(_, t)| !t.is_empty()).collect();
    for want in ["ar", "en"] {
        if let Some((_, text)) = non_empty
            .iter()
            .find(|(lang, _)| lang.as_deref().is_some_and(|l| l.starts_with(want)))
        {
            return Some(text.clone());
        }
    }
    non_empty.first().map(|(_, text)| text.clone())
}

/// Parse an XMLTV guide (hand-rolled: no XML crate is a direct
/// dependency). Tolerant of attribute order, CDATA, entities,
/// multi-language titles (Arabic preferred) and zone offsets.
/// Programmes with unparseable times are skipped, not guessed.
pub fn parse_xmltv(text: &str) -> XmltvGuide {
    let mut guide = XmltvGuide::default();
    // <channel id="…"><display-name>…</display-name></channel>
    let mut rest = text;
    while let Some(pos) = rest.find("<channel") {
        let after = &rest[pos + "<channel".len()..];
        if !after.starts_with([' ', '\t', '\n', '>', '/']) {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else { break };
        let attrs = xml_attrs(&after[..gt]);
        let body_start = &after[gt + 1..];
        let (body, next) = match body_start.find("</channel>") {
            Some(end) => (&body_start[..end], &body_start[end + 10..]),
            None => ("", body_start),
        };
        if let Some(id) = xml_attr(&attrs, "id").filter(|s| !s.is_empty()) {
            let name = pick_localized(xml_child_text(body, "display-name"))
                .unwrap_or_else(|| id.to_string());
            guide.channels.push(XmltvChannel {
                id: id.to_string(),
                name,
            });
        }
        rest = next;
    }
    // <programme start="…" stop="…" channel="…">…</programme>
    let mut rest = text;
    while let Some(pos) = rest.find("<programme") {
        if guide.programmes.len() >= MAX_CHANNELS * 5 {
            break;
        }
        let after = &rest[pos + "<programme".len()..];
        if !after.starts_with([' ', '\t', '\n', '>', '/']) {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else { break };
        let attrs = xml_attrs(&after[..gt]);
        let body_start = &after[gt + 1..];
        let (body, next) = match body_start.find("</programme>") {
            Some(end) => (&body_start[..end], &body_start[end + 12..]),
            None => break,
        };
        rest = next;
        let (Some(channel_id), Some(start), Some(end)) = (
            xml_attr(&attrs, "channel").filter(|s| !s.is_empty()),
            xml_attr(&attrs, "start").and_then(xmltv_time_to_unix),
            xml_attr(&attrs, "stop").and_then(xmltv_time_to_unix),
        ) else {
            continue;
        };
        guide.programmes.push(EpgProgram {
            channel_id: channel_id.to_string(),
            title: pick_localized(xml_child_text(body, "title")).unwrap_or_default(),
            description: pick_localized(xml_child_text(body, "desc")),
            start_unix: start,
            end_unix: end,
        });
    }
    guide
}

// --------------------------------------------------------------- Stalker

/// Stalker portal account (MAC-based, MAG set-top-box protocol).
/// Honest limits: many portals only serve provisioned MACs, some
/// check the MAG user-agent/serial, and tokens expire. This module
/// builds the standard handshake/profile/channel requests and
/// parses the answers; it does not spoof serials, rotate MACs, or
/// otherwise bypass portal provisioning — a rejected handshake or
/// blocked profile is surfaced as an error for the UI to show.
/// No `Serialize`: store via the secure store. `Debug` is masked.
#[derive(Clone, PartialEq, Eq)]
pub struct StalkerConfig {
    /// Portal endpoint, e.g. `http://host/stalker_portal/server/load.php`
    /// or `http://host/portal.php` (normalized by [`StalkerConfig::new`]).
    pub portal_url: String,
    /// Normalized `XX:XX:XX:XX:XX:XX` (uppercase).
    pub mac: String,
}

/// Normalize a MAC from colon/dash/dot/no separators.
pub fn normalize_mac(raw: &str) -> IptvResult<String> {
    let hex: String = raw
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_uppercase();
    // Reject inputs with other junk (e.g. a pasted URL): after
    // removing separators the whole string must be 12 hex digits.
    let stripped: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.' | ' '))
        .collect();
    if hex.len() != 12 || stripped.len() != 12 {
        return Err(IptvError::InvalidMac);
    }
    let pairs: Vec<&str> = (0..6).map(|i| &hex[i * 2..i * 2 + 2]).collect();
    Ok(pairs.join(":"))
}

impl StalkerConfig {
    /// `portal_url` may be a bare host, a path, or a full endpoint
    /// ending in `.php` (kept as-is — portals differ:
    /// `/portal.php`, `/stalker_portal/server/load.php`). Without
    /// an endpoint, `/portal.php` is appended.
    pub fn new(portal_url: &str, mac: &str) -> IptvResult<Self> {
        let mac = normalize_mac(mac)?;
        let raw = portal_url.trim();
        // Reuse base normalization but keep an explicit .php path:
        // detect it before normalize_base_url strips suffixes.
        let without_query = raw.split(['?', '#']).next().unwrap_or("");
        let has_endpoint = without_query
            .rsplit('/')
            .next()
            .is_some_and(|last| last.to_ascii_lowercase().ends_with(".php"));
        let (base, _) = if has_endpoint {
            // Validate scheme/host by normalizing a copy, then keep
            // the original path (minus trailing slash).
            let _ = normalize_base_url(raw)?;
            (
                without_query.trim_end_matches('/').to_string(),
                None,
            )
        } else {
            normalize_base_url(raw)?
        };
        let portal_url = if has_endpoint {
            base
        } else {
            format!("{base}/portal.php")
        };
        Ok(StalkerConfig { portal_url, mac })
    }

    pub fn host_label(&self) -> String {
        redact_url_host(&self.portal_url)
    }

    /// `scheme://host[:port]` for resolving relative logo paths.
    fn origin(&self) -> String {
        redact_url_host(&self.portal_url)
    }

    fn request(&self, params: &[(&str, &str)], token: Option<&str>) -> StalkerRequest {
        let mut url = format!("{}?", self.portal_url);
        let mut first = true;
        for (k, v) in params {
            if !first {
                url.push('&');
            }
            first = false;
            url.push_str(&percent_encode(k));
            url.push('=');
            url.push_str(&percent_encode(v));
        }
        // Standard MAG identity headers. The MAC rides in the
        // cookie; the token (after handshake) in Authorization.
        let mut headers = vec![
            (
                "Cookie".to_string(),
                format!("mac={}; stb_lang=en; timezone=Asia/Riyadh", self.mac),
            ),
            (
                "X-User-Agent".to_string(),
                "Model: MAG250; Link: Ethernet".to_string(),
            ),
            (
                "User-Agent".to_string(),
                "Mozilla/5.0 (QtEmbedded; U; Linux; C) AppleWebKit/533.3 \
                 (KHTML, like Gecko) MAG200 stbapp ver: 2 rev: 250 Safari/533.3"
                    .to_string(),
            ),
            ("Accept".to_string(), "application/json".to_string()),
        ];
        if let Some(token) = token {
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
        }
        StalkerRequest { url, headers }
    }

    /// Step 1: `type=stb&action=handshake` → [`parse_stalker_handshake`].
    pub fn handshake_request(&self) -> StalkerRequest {
        self.request(
            &[
                ("type", "stb"),
                ("action", "handshake"),
                ("token", ""),
                ("prehash", "0"),
                ("JsHttpRequest", "1-xml"),
            ],
            None,
        )
    }

    /// Step 2: `action=get_profile` — where a portal says whether
    /// this MAC is provisioned or blocked ([`parse_stalker_profile`]).
    pub fn profile_request(&self, session: &StalkerSession) -> StalkerRequest {
        self.request(
            &[
                ("type", "stb"),
                ("action", "get_profile"),
                ("hd", "1"),
                ("num_banks", "2"),
                ("JsHttpRequest", "1-xml"),
            ],
            Some(&session.token),
        )
    }

    /// Channel genres (groups): `type=itv&action=get_genres`.
    pub fn genres_request(&self, session: &StalkerSession) -> StalkerRequest {
        self.request(
            &[
                ("type", "itv"),
                ("action", "get_genres"),
                ("JsHttpRequest", "1-xml"),
            ],
            Some(&session.token),
        )
    }

    /// All channels in one answer: `type=itv&action=get_all_channels`.
    /// Some portals cap this; fall back to ordered-list paging.
    pub fn all_channels_request(&self, session: &StalkerSession) -> StalkerRequest {
        self.request(
            &[
                ("type", "itv"),
                ("action", "get_all_channels"),
                ("JsHttpRequest", "1-xml"),
            ],
            Some(&session.token),
        )
    }

    /// Paged channel list for one genre (`"*"` = all), page `p`
    /// starting at 0. Response carries `total_items`/`max_page_items`
    /// under `js` for the caller to page through.
    pub fn ordered_list_request(
        &self,
        session: &StalkerSession,
        genre_id: Option<&str>,
        page: u32,
    ) -> StalkerRequest {
        self.request(
            &[
                ("type", "itv"),
                ("action", "get_ordered_list"),
                ("genre", genre_id.unwrap_or("*")),
                ("fav", "0"),
                ("sortby", "number"),
                ("hd", "0"),
                ("p", &page.to_string()),
                ("JsHttpRequest", "1-xml"),
            ],
            Some(&session.token),
        )
    }

    /// Exchange a channel `cmd` for a playable (often temporary,
    /// load-balanced) URL: `type=itv&action=create_link`.
    /// The cmd may embed tokens: fetch, never log.
    pub fn create_link_request(
        &self,
        session: &StalkerSession,
        cmd: &str,
    ) -> StalkerRequest {
        self.request(
            &[
                ("type", "itv"),
                ("action", "create_link"),
                ("cmd", cmd),
                ("series", "0"),
                ("forced_storage", "0"),
                ("disable_ad", "0"),
                ("download", "0"),
                ("force_ch_link_check", "0"),
                ("JsHttpRequest", "1-xml"),
            ],
            Some(&session.token),
        )
    }
}

impl fmt::Debug for StalkerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StalkerConfig")
            .field("portal_url", &self.host_label())
            .field("mac", &mask(&self.mac))
            .finish()
    }
}

/// One portal HTTP request to perform with `core::get_json`.
/// Headers carry the MAC and bearer token: `Debug` shows header
/// names and the host only.
#[derive(Clone, PartialEq, Eq)]
pub struct StalkerRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

impl StalkerRequest {
    /// Borrowed header pairs in the shape `core::get_json` takes.
    pub fn header_refs(&self) -> Vec<(&str, &str)> {
        self.headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }
}

impl fmt::Debug for StalkerRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StalkerRequest")
            .field("url", &redact_url_host(&self.url))
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// Portal session from the handshake. Token is a credential:
/// masked `Debug`, no `Serialize`, keep in memory only. On a 401/
/// empty answer mid-session, re-handshake once, then give up.
#[derive(Clone, PartialEq, Eq)]
pub struct StalkerSession {
    pub token: String,
    pub random: Option<String>,
}

impl fmt::Debug for StalkerSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StalkerSession")
            .field("token", &mask(&self.token))
            .finish()
    }
}

/// Parse `handshake` answer: `{"js":{"token":"…","random":"…"}}`.
/// A missing/empty token means the portal refused this MAC.
pub fn parse_stalker_handshake(v: &serde_json::Value) -> IptvResult<StalkerSession> {
    let js = v.get("js").unwrap_or(v);
    let token = jstr(js, "token").ok_or(IptvError::AuthRejected)?;
    Ok(StalkerSession {
        token,
        random: jstr(js, "random"),
    })
}

/// Parse `get_profile`: `Ok(())` when the MAC is provisioned.
/// `blocked: 1` → [`IptvError::Blocked`]; no profile at all →
/// [`IptvError::AuthRejected`]. Nothing here tries to work around
/// either answer.
pub fn parse_stalker_profile(v: &serde_json::Value) -> IptvResult<()> {
    let js = v.get("js").unwrap_or(v);
    if jbool(js, "blocked") {
        return Err(IptvError::Blocked);
    }
    if jstr(js, "id").is_none() && jstr(js, "name").is_none() && jstr(js, "mac").is_none() {
        return Err(IptvError::AuthRejected);
    }
    Ok(())
}

/// `get_genres` → groups. The `"*"` pseudo-genre (all channels) is
/// dropped; it is a filter, not a group.
pub fn parse_stalker_genres(v: &serde_json::Value) -> Vec<Group> {
    let Some(rows) = jarray(v, &["data"]) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let id = jstr(row, "id")?;
            if id == "*" {
                return None;
            }
            let name = jstr(row, "title")
                .or_else(|| jstr(row, "name"))
                .unwrap_or_else(|| id.clone());
            Some(Group {
                id,
                name,
                channel_count: 0,
            })
        })
        .collect()
}

/// Extract a playable URL from a Stalker `cmd`
/// (`"ffmpeg http://…"`, `"auto http://…"`, `"ffrt3 http://…"`,
/// or a bare URL). `None` when the cmd carries no http(s) URL —
/// those channels need `create_link` or are simply not playable.
pub fn stalker_cmd_url(cmd: &str) -> Option<String> {
    let start = cmd.find("http://").or_else(|| cmd.find("https://"))?;
    let url = cmd[start..].split_whitespace().next().unwrap_or("");
    if url.is_empty() {
        None
    } else {
        Some(url.to_string())
    }
}

/// Parse `get_all_channels` / `get_ordered_list` answers
/// (`js.data[]` or `js[]`). A channel gets a direct `url` only
/// when its cmd already contains one AND the portal does not flag
/// it as a temporary/load-balanced link (`use_http_tmp_link` /
/// `use_load_balancing`): those keep `url: None` plus
/// `resolve_cmd` for a `create_link` exchange at play time, rather
/// than pretending a stale URL will work. Relative logos are
/// resolved against the portal origin when `config` is given;
/// `genres` supplies group names.
pub fn parse_stalker_channels(
    v: &serde_json::Value,
    config: Option<&StalkerConfig>,
    genres: &[Group],
) -> Vec<Channel> {
    let Some(rows) = jarray(v, &["data"]) else {
        return Vec::new();
    };
    let mut channels = Vec::with_capacity(rows.len().min(MAX_CHANNELS));
    for row in rows.iter().take(MAX_CHANNELS) {
        let Some(id) = jstr(row, "id") else {
            continue;
        };
        let name = jstr(row, "name").unwrap_or_else(|| format!("قناة {id}"));
        let group_id = jstr(row, "tv_genre_id").filter(|g| g != "*");
        let group = group_id.as_ref().and_then(|gid| {
            genres
                .iter()
                .find(|g| &g.id == gid)
                .map(|g| g.name.clone())
        });
        let mut channel = Channel::new(format!("stalker:{id}"), name);
        channel.group = group;
        channel.group_id = group_id;
        channel.number = ju32(row, "number");
        channel.epg_id = jstr(row, "xmltv_id").or_else(|| Some(id.clone()));
        channel.logo_url = jstr(row, "logo").map(|logo| {
            if logo.starts_with("http://") || logo.starts_with("https://") {
                logo
            } else if let Some(config) = config {
                if let Some(path) = logo.strip_prefix('/') {
                    format!("{}/{path}", config.origin())
                } else {
                    format!("{}/{logo}", config.origin())
                }
            } else {
                logo
            }
        });
        channel.catchup_days = ju32(row, "tv_archive_duration")
            .filter(|&d| d > 0 && jbool(row, "enable_tv_archive"));
        if let Some(cmd) = jstr(row, "cmd") {
            let tmp_link = jbool(row, "use_http_tmp_link") || jbool(row, "use_load_balancing");
            match stalker_cmd_url(&cmd) {
                Some(url) if !tmp_link => channel.url = Some(url),
                _ => channel.resolve_cmd = Some(cmd),
            }
        }
        channels.push(channel);
    }
    channels
}

/// Parse a `create_link` answer into the playable URL
/// (`js.cmd`, possibly `ffmpeg`-prefixed). `None` = portal would
/// not issue a link for this channel right now.
pub fn parse_stalker_create_link(v: &serde_json::Value) -> Option<String> {
    let js = v.get("js").unwrap_or(v);
    jstr(js, "cmd").and_then(|cmd| stalker_cmd_url(&cmd))
}

// ---------------------------------------------------------- health check

/// Provider refusals that stop a health-check run immediately:
/// the provider is telling us to stop spending its connections.
pub fn health_status_is_refusal(status: u16) -> bool {
    matches!(status, 403 | 429 | 451)
}

/// A check counts as alive on any 2xx/3xx (redirects to the actual
/// stream host are normal). 401/404/5xx fail that channel only.
pub fn health_status_is_ok(status: u16) -> bool {
    (200..400).contains(&status)
}

/// Opt-in health-check settings for one playlist. Concurrency is
/// clamped to the kind's ceiling at construction and cannot be
/// raised afterwards: Xtream/Stalker exactly 1, M3U at most 8.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthPolicy {
    pub kind: PlaylistKind,
    /// Opt-in switch, per playlist. Default off.
    pub enabled: bool,
    pub max_concurrent: usize,
    /// Minimum pause between check starts and after each finish.
    pub delay_ms: u64,
}

impl HealthPolicy {
    pub fn new(kind: PlaylistKind, enabled: bool, requested_concurrent: usize) -> Self {
        HealthPolicy {
            kind,
            enabled,
            max_concurrent: requested_concurrent.clamp(1, kind.health_max_concurrent()),
            delay_ms: kind.health_default_delay_ms(),
        }
    }
    pub fn disabled(kind: PlaylistKind) -> Self {
        HealthPolicy::new(kind, false, 1)
    }
    pub fn with_delay_ms(mut self, delay_ms: u64) -> Self {
        // A floor, so a settings typo cannot hammer a provider.
        self.delay_ms = delay_ms.max(100);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthState {
    /// Opt-in is off; `start` refuses.
    Disabled,
    Idle,
    Running,
    /// Playback started (or was already running): no new checks
    /// are dispatched until it ends. In-flight checks may finish.
    PausedPlayback,
    /// Provider refused (403/429/451); run stopped. `until_ms` is
    /// when a fresh run may be attempted (Retry-After honored).
    StoppedRefusal { status: u16, until_ms: u64 },
    Finished,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthBlock {
    Disabled,
    CoolingDown { until_ms: u64 },
    NoConnectionHeadroom,
}

impl HealthBlock {
    pub fn arabic(&self) -> String {
        match self {
            HealthBlock::Disabled => "فحص القنوات غير مفعّل لهذه القائمة".into(),
            HealthBlock::CoolingDown { .. } => {
                "أوقف المزود الفحص مؤقتًا. حاول لاحقًا".into()
            }
            HealthBlock::NoConnectionHeadroom => {
                "كل اتصالات الحساب مشغولة الآن، لن يبدأ الفحص".into()
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthEvent {
    /// Keep going; poll `try_dispatch` for the next slot.
    Continue,
    PausedPlayback,
    StoppedRefusal { status: u16 },
    Finished,
    /// Result arrived for a run that is not active; ignored.
    Ignored,
}

/// Health-check policy state machine. Pure and clock-injected
/// (monotonic milliseconds) so every rule is unit-testable; the
/// caller owns threads/HTTP and reports each finished check with
/// its HTTP status (`None` = network error/timeout).
///
/// Rules enforced here, not by caller discipline:
/// opt-in only; concurrency ceiling per kind; never dispatch
/// during playback; delay between checks; 403/429/451 stops the
/// whole run and starts a cooldown; a known-full Xtream account
/// (`active_cons >= max_connections`) blocks dispatch.
#[derive(Debug, Clone)]
pub struct HealthChecker {
    policy: HealthPolicy,
    state: HealthState,
    total: usize,
    next_index: usize,
    in_flight: usize,
    checked: usize,
    ok: usize,
    failed: usize,
    playback_active: bool,
    next_allowed_ms: u64,
    refusal_until_ms: u64,
    account_max: Option<u32>,
    account_active: Option<u32>,
}

impl HealthChecker {
    pub fn new(policy: HealthPolicy, total: usize) -> Self {
        HealthChecker {
            policy,
            state: if policy.enabled {
                HealthState::Idle
            } else {
                HealthState::Disabled
            },
            total,
            next_index: 0,
            in_flight: 0,
            checked: 0,
            ok: 0,
            failed: 0,
            playback_active: false,
            next_allowed_ms: 0,
            refusal_until_ms: 0,
            account_max: None,
            account_active: None,
        }
    }

    pub fn policy(&self) -> HealthPolicy {
        self.policy
    }
    pub fn state(&self) -> HealthState {
        self.state
    }
    pub fn total(&self) -> usize {
        self.total
    }
    pub fn checked(&self) -> usize {
        self.checked
    }
    pub fn ok_count(&self) -> usize {
        self.ok
    }
    pub fn failed_count(&self) -> usize {
        self.failed
    }
    pub fn in_flight(&self) -> usize {
        self.in_flight
    }
    pub fn is_done(&self) -> bool {
        matches!(
            self.state,
            HealthState::Finished | HealthState::Cancelled | HealthState::StoppedRefusal { .. }
        )
    }

    /// Replace the policy (e.g. user toggles opt-in). Turning it
    /// off mid-run cancels dispatch; in-flight results are ignored.
    pub fn set_policy(&mut self, policy: HealthPolicy) {
        self.policy = policy;
        if !policy.enabled {
            self.state = HealthState::Disabled;
            self.in_flight = 0;
        } else if self.state == HealthState::Disabled {
            self.state = HealthState::Idle;
        }
    }

    /// Feed Xtream account limits when known (`None` = unknown).
    pub fn set_account_limits(&mut self, max_connections: Option<u32>, active_cons: Option<u32>) {
        self.account_max = max_connections;
        self.account_active = active_cons;
    }

    fn account_full(&self) -> bool {
        matches!(
            (self.account_max, self.account_active),
            (Some(max), Some(active)) if active >= max
        )
    }

    /// Begin (or restart after finish/cancel/refusal-cooldown) a
    /// run over `total` channels. Starting during playback is
    /// allowed but parks in `PausedPlayback` — nothing dispatches
    /// until playback ends.
    pub fn start(&mut self, now_ms: u64, total: usize) -> Result<(), HealthBlock> {
        if !self.policy.enabled {
            self.state = HealthState::Disabled;
            return Err(HealthBlock::Disabled);
        }
        if now_ms < self.refusal_until_ms {
            return Err(HealthBlock::CoolingDown {
                until_ms: self.refusal_until_ms,
            });
        }
        if self.account_full() {
            return Err(HealthBlock::NoConnectionHeadroom);
        }
        self.total = total;
        self.next_index = 0;
        self.in_flight = 0;
        self.checked = 0;
        self.ok = 0;
        self.failed = 0;
        self.next_allowed_ms = now_ms;
        self.state = if total == 0 {
            HealthState::Finished
        } else if self.playback_active {
            HealthState::PausedPlayback
        } else {
            HealthState::Running
        };
        Ok(())
    }

    pub fn cancel(&mut self) {
        if matches!(self.state, HealthState::Running | HealthState::PausedPlayback) {
            self.state = HealthState::Cancelled;
            self.in_flight = 0;
        }
    }

    /// Playback gate. Starting playback pauses dispatch at once;
    /// ending it resumes after one delay interval so the freed
    /// account connection is really free before a check spends it.
    pub fn set_playback_active(&mut self, active: bool, now_ms: u64) {
        self.playback_active = active;
        if active && self.state == HealthState::Running {
            self.state = HealthState::PausedPlayback;
        } else if !active && self.state == HealthState::PausedPlayback {
            self.state = HealthState::Running;
            self.next_allowed_ms = self
                .next_allowed_ms
                .max(now_ms.saturating_add(self.policy.delay_ms));
        }
    }

    /// Next channel index to check, if every rule allows dispatch
    /// right now. Each dispatch also pushes the next allowed start
    /// by the policy delay, so concurrent M3U checks stagger
    /// instead of bursting.
    pub fn try_dispatch(&mut self, now_ms: u64) -> Option<usize> {
        if self.state != HealthState::Running
            || self.playback_active
            || !self.policy.enabled
            || self.in_flight >= self.policy.max_concurrent
            || self.next_index >= self.total
            || now_ms < self.next_allowed_ms
            || self.account_full()
        {
            return None;
        }
        let index = self.next_index;
        self.next_index += 1;
        self.in_flight += 1;
        self.next_allowed_ms = now_ms.saturating_add(self.policy.delay_ms);
        Some(index)
    }

    /// Milliseconds until `try_dispatch` could succeed on timing
    /// alone (0 = now, `None` = blocked by state, not time).
    pub fn dispatch_wait_ms(&self, now_ms: u64) -> Option<u64> {
        if self.state != HealthState::Running || self.next_index >= self.total {
            return None;
        }
        Some(self.next_allowed_ms.saturating_sub(now_ms))
    }

    /// Report one finished check. `status: None` = network
    /// error/timeout (channel fails, run continues). A refusal
    /// status stops the entire run immediately and cools down for
    /// `retry_after_secs` when the provider sent one (else 60s).
    pub fn on_result(
        &mut self,
        now_ms: u64,
        status: Option<u16>,
        retry_after_secs: Option<u64>,
    ) -> HealthEvent {
        if self.in_flight == 0
            || !matches!(
                self.state,
                HealthState::Running
                    | HealthState::PausedPlayback
                    | HealthState::StoppedRefusal { .. }
            )
        {
            return HealthEvent::Ignored;
        }
        self.in_flight -= 1;
        self.checked += 1;
        match status {
            Some(s) if health_status_is_ok(s) => self.ok += 1,
            _ => self.failed += 1,
        }
        if let Some(s) = status {
            if health_status_is_refusal(s) {
                let cooldown_ms = retry_after_secs
                    .unwrap_or(60)
                    .clamp(5, 3600)
                    .saturating_mul(1000);
                self.refusal_until_ms = now_ms.saturating_add(cooldown_ms);
                self.state = HealthState::StoppedRefusal {
                    status: s,
                    until_ms: self.refusal_until_ms,
                };
                return HealthEvent::StoppedRefusal { status: s };
            }
        }
        if matches!(self.state, HealthState::StoppedRefusal { .. }) {
            // Late result from a check that was in flight when the
            // provider refused: counted above, run stays stopped.
            return HealthEvent::StoppedRefusal {
                status: match self.state {
                    HealthState::StoppedRefusal { status, .. } => status,
                    _ => 0,
                },
            };
        }
        // Delay after every finish too: for the 1-concurrent kinds
        // this is the real gap between checks.
        self.next_allowed_ms = self
            .next_allowed_ms
            .max(now_ms.saturating_add(self.policy.delay_ms));
        if self.checked >= self.total && self.in_flight == 0 {
            self.state = HealthState::Finished;
            return HealthEvent::Finished;
        }
        if self.state == HealthState::PausedPlayback {
            return HealthEvent::PausedPlayback;
        }
        HealthEvent::Continue
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---------------------------------------------------------- redaction

    #[test]
    fn redact_strips_credentials_path_and_query() {
        assert_eq!(
            redact_url_host("http://user:pass@host.example:8080/live/u/p/1.ts?token=abc"),
            "http://host.example:8080"
        );
        assert_eq!(
            redact_url_host("https://[2001:db8::1]:8443/x"),
            "https://[2001:db8::1]:8443"
        );
        assert_eq!(redact_url_host("not a url"), "•••");
        assert_eq!(redact_url_host(""), "•••");
    }

    #[test]
    fn debug_never_shows_secrets() {
        let cfg = XtreamConfig::new("http://h.example:8080", "alice", "s3cret-pw").unwrap();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("s3cret-pw") && !dbg.contains("alice"));
        assert!(dbg.contains("h.example:8080"));

        let mut ch = Channel::new("xtream:1", "One");
        ch.url = Some(cfg.stream_url(1, "ts"));
        ch.headers = vec![("Cookie".into(), "session=abc".into())];
        let dbg = format!("{ch:?}");
        assert!(!dbg.contains("s3cret-pw") && !dbg.contains("session=abc"));
        assert!(dbg.contains("h.example:8080"));

        let stalker = StalkerConfig::new("http://p.example", "00:1a:79:aa:bb:cc").unwrap();
        let session = StalkerSession {
            token: "tok-secret".into(),
            random: None,
        };
        let req = stalker.all_channels_request(&session);
        let dbg = format!("{stalker:?} {session:?} {req:?}");
        assert!(!dbg.contains("tok-secret"));
        assert!(!dbg.contains("00:1A:79"));
        assert!(dbg.contains("p.example"));
    }

    #[test]
    fn serialized_playlist_holds_no_stream_urls() {
        let playlist = parse_m3u(
            "#EXTM3U x-tvg-url=\"http://h.example/guide.xml?key=secret\"\n\
             #EXTINF:-1 tvg-id=\"a\" group-title=\"News\",Chan A\n\
             http://h.example/live/u/p/1.ts\n",
        );
        let json = serde_json::to_string(&playlist).unwrap();
        assert!(!json.contains("secret"));
        assert!(!json.contains("/live/u/p/"));
        assert!(json.contains("Chan A"));
        let back: Playlist = serde_json::from_str(&json).unwrap();
        assert_eq!(back.channels.len(), 1);
        assert!(back.channels[0].url.is_none());
        assert!(back.epg_url.is_none());
    }

    // ---------------------------------------------------------------- M3U

    #[test]
    fn m3u_parses_attrs_groups_and_epg_hint() {
        let playlist = parse_m3u(
            "\u{feff}#EXTM3U x-tvg-url=\"http://h.example/epg.xml,http://h.example/epg2.xml\"\r\n\
             #EXTINF:-1 tvg-id=\"mbc1\" tvg-logo=\"http://img.example/mbc,1.png\" \
             group-title=\"عربي, عام\" tvg-chno=\"5\" catchup-days=\"7\",MBC 1, HD\r\n\
             http://h.example/mbc1.ts\r\n\
             #EXTGRP:Sports\r\n\
             #EXTINF:-1 tvg-name=\"Fallback Name\",\r\n\
             http://h.example/sport.m3u8\r\n\
             #EXTINF:0 group-title=\"Sports;HD\",beIN\n\
             #EXTVLCOPT:http-user-agent=MyAgent/1.0\n\
             #EXTVLCOPT:http-referrer=http://ref.example/\n\
             http://h.example/bein.ts|User-Agent=PipeAgent&Referer=http%3A%2F%2Fr.example%2F\n",
        );
        assert_eq!(playlist.epg_url.as_deref(), Some("http://h.example/epg.xml"));
        assert_eq!(playlist.channels.len(), 3);

        let mbc = &playlist.channels[0];
        assert_eq!(mbc.name, "MBC 1, HD");
        assert_eq!(mbc.epg_id.as_deref(), Some("mbc1"));
        assert_eq!(mbc.logo_url.as_deref(), Some("http://img.example/mbc,1.png"));
        assert_eq!(mbc.group.as_deref(), Some("عربي, عام"));
        assert_eq!(mbc.number, Some(5));
        assert_eq!(mbc.catchup_days, Some(7));
        assert!(mbc.id.starts_with("m3u:"));

        // EXTGRP is sticky; tvg-name fills an empty display name.
        let sport = &playlist.channels[1];
        assert_eq!(sport.name, "Fallback Name");
        assert_eq!(sport.group.as_deref(), Some("Sports"));

        // group-title beats EXTGRP, ';' packs take the first group,
        // EXTVLCOPT and pipe headers both land in headers.
        let bein = &playlist.channels[2];
        assert_eq!(bein.group.as_deref(), Some("Sports"));
        assert_eq!(bein.url.as_deref(), Some("http://h.example/bein.ts"));
        assert!(bein
            .headers
            .contains(&("User-Agent".into(), "MyAgent/1.0".into())));
        assert!(bein
            .headers
            .contains(&("User-Agent".into(), "PipeAgent".into())));
        assert!(bein
            .headers
            .contains(&("Referer".into(), "http://r.example/".into())));

        let sports = playlist
            .groups
            .iter()
            .find(|g| g.name == "Sports")
            .unwrap();
        assert_eq!(sports.channel_count, 2);
        assert_eq!(playlist.channels_in_group(sports).len(), 2);
    }

    #[test]
    fn m3u_bare_urls_duplicates_and_ungrouped() {
        let playlist = parse_m3u(
            "http://h.example/news%20live.ts\n\
             #EXTINF:-1,Same\nhttp://h.example/a.ts?token=1\n\
             #EXTINF:-1,Same\nhttp://h.example/a.ts?token=2\n",
        );
        assert_eq!(playlist.channels.len(), 3);
        assert_eq!(playlist.channels[0].name, "news live");
        // Duplicate name/group: ids differ by suffix, order kept.
        assert_ne!(playlist.channels[1].id, playlist.channels[2].id);
        assert!(playlist.channels[2].id.ends_with("-2"));
        let ungrouped = playlist.groups.last().unwrap();
        assert_eq!(ungrouped.name, UNGROUPED_LABEL);
        assert_eq!(ungrouped.channel_count, 3);
    }

    #[test]
    fn m3u_id_stable_across_token_rotation() {
        let a = parse_m3u("#EXTINF:-1 tvg-id=\"x\" group-title=\"G\",Chan\nhttp://h/1.ts?t=aaa\n");
        let b = parse_m3u("#EXTINF:-1 tvg-id=\"x\" group-title=\"G\",Chan\nhttp://h/1.ts?t=bbb\n");
        assert_eq!(a.channels[0].id, b.channels[0].id);
    }

    // ------------------------------------------------------------- Xtream

    #[test]
    fn xtream_config_normalizes_and_recovers_pasted_link() {
        let cfg = XtreamConfig::new(
            "http://h.example:8080/player_api.php?username=u%20ser&password=p%40ss",
            "",
            "",
        )
        .unwrap();
        assert_eq!(cfg.base_url, "http://h.example:8080");
        assert_eq!(cfg.username, "u ser");
        assert_eq!(cfg.password, "p@ss");
        assert!(cfg
            .account_url()
            .starts_with("http://h.example:8080/player_api.php?username=u%20ser&password=p%40ss"));
        assert_eq!(
            cfg.stream_url(42, "ts"),
            "http://h.example:8080/live/u%20ser/p%40ss/42.ts"
        );
        assert_eq!(cfg.stream_url(42, "../evil"), "http://h.example:8080/live/u%20ser/p%40ss/42.evil");
        assert!(cfg
            .live_streams_url(Some("7"))
            .contains("action=get_live_streams&category_id=7"));
        assert!(cfg.xmltv_url().contains("/xmltv.php?username="));
        assert!(XtreamConfig::new("h.example", "u", "p").is_err());
        assert!(XtreamConfig::new("http://h.example", "", "").is_err());
    }

    #[test]
    fn xtream_account_and_auth_rejection() {
        let ok = json!({"user_info": {
            "auth": 1, "status": "Active", "exp_date": "1893456000",
            "max_connections": "2", "active_cons": 1,
            "allowed_output_formats": ["m3u8", "ts"], "is_trial": "0"
        }});
        let account = parse_xtream_account(&ok).unwrap();
        assert!(account.is_active());
        assert_eq!(account.max_connections, Some(2));
        assert_eq!(account.has_connection_headroom(), Some(true));
        assert_eq!(account.preferred_ext(), "ts");

        let full = json!({"user_info": {"auth": 1, "status": "Active",
            "max_connections": 1, "active_cons": 1}});
        assert_eq!(
            parse_xtream_account(&full).unwrap().has_connection_headroom(),
            Some(false)
        );
        let denied = json!({"user_info": {"auth": 0}});
        assert_eq!(parse_xtream_account(&denied), Err(IptvError::AuthRejected));
    }

    #[test]
    fn xtream_categories_and_streams() {
        let cfg = XtreamConfig::new("http://h.example:8080", "u", "p").unwrap();
        let cats = json!([
            {"category_id": "7", "category_name": "رياضة"},
            {"category_id": 8, "category_name": "أخبار"}
        ]);
        let streams = json!([
            {"stream_id": 101, "name": "beIN 1", "stream_icon": "http://i.example/b.png",
             "epg_channel_id": "bein1", "category_id": "7", "num": 3,
             "tv_archive": 1, "tv_archive_duration": 3},
            {"stream_id": "102", "name": "News", "category_id": "8",
             "direct_source": "http://cdn.example/news.m3u8"},
            {"name": "no id, skipped"}
        ]);
        let playlist = xtream_playlist("pl1", "Mine", &cfg, "ts", &cats, &streams);
        assert_eq!(playlist.channels.len(), 2);
        let bein = &playlist.channels[0];
        assert_eq!(bein.id, "xtream:101");
        assert_eq!(bein.group.as_deref(), Some("رياضة"));
        assert_eq!(bein.catchup_days, Some(3));
        assert_eq!(
            bein.url.as_deref(),
            Some("http://h.example:8080/live/u/p/101.ts")
        );
        assert_eq!(
            playlist.channels[1].url.as_deref(),
            Some("http://cdn.example/news.m3u8")
        );
        // Provider category order preserved, counts filled.
        assert_eq!(playlist.groups[0].name, "رياضة");
        assert_eq!(playlist.groups[0].channel_count, 1);
        assert!(playlist.epg_url.as_deref().unwrap().contains("xmltv.php"));
        // Metadata-only parse keeps no URLs (cache-safe).
        let bare = parse_xtream_live_streams(&streams, None, "ts", &[]);
        assert!(bare.iter().all(|c| c.url.is_none()));
    }

    #[test]
    fn xtream_short_epg_base64_titles() {
        let v = json!({"epg_listings": [
            {"title": "2YbYtNix2Kkg2KfZhNij2K7YqNin2LE=",
             "description": "2YjYtdmBINin2YTYqNix2YbYp9mF2Kw=",
             "start_timestamp": 1797174000, "stop_timestamp": 1797177600,
             "channel_id": "mbc1"},
            {"title": "News", "start": "2026-12-13 16:00:00",
             "end": "2026-12-13 17:00:00"}
        ]});
        let programs = parse_xtream_short_epg(&v, "fallback");
        assert_eq!(programs.len(), 2);
        assert_eq!(programs[0].title, "نشرة الأخبار");
        assert_eq!(programs[0].description.as_deref(), Some("وصف البرنامج"));
        assert_eq!(programs[0].channel_id, "mbc1");
        // Plain-text title that is also base64 alphabet stays plain.
        assert_eq!(programs[1].title, "News");
        assert_eq!(programs[1].channel_id, "fallback");
        let (now, next) = now_next(&programs, 1797174000 + 60);
        assert_eq!(now.unwrap().title, "نشرة الأخبار");
        assert!(next.is_none() || next.unwrap().start_unix > 1797174000);
        assert!(programs[0]
            .progress_fraction(1797174000 + 1800)
            .is_some_and(|f| (f - 0.5).abs() < 0.01));
    }

    #[test]
    fn base64_tolerant() {
        assert_eq!(base64_decode("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(base64_decode("SGVsbG8").unwrap(), b"Hello");
        assert_eq!(base64_decode("SGVs bG8=\n").unwrap(), b"Hello");
        assert!(base64_decode("!!!").is_none());
        assert!(base64_decode("").is_none());
        assert_eq!(decode_maybe_base64("TmV3cyBhdCBOaW5l"), "News at Nine");
        assert_eq!(decode_maybe_base64("plain text!"), "plain text!");
    }

    // -------------------------------------------------------------- XMLTV

    #[test]
    fn xmltv_times_and_guide() {
        // 2026-12-13 18:00 +0300 == 15:00 UTC.
        assert_eq!(
            xmltv_time_to_unix("20261213180000 +0300"),
            Some(1797174000)
        );
        assert_eq!(xmltv_time_to_unix("20261213150000"), Some(1797174000));
        assert_eq!(xmltv_time_to_unix("20261301150000"), None);
        assert_eq!(xmltv_time_to_unix("junk"), None);

        let guide = parse_xmltv(
            r#"<?xml version="1.0"?>
            <tv>
              <channel id="mbc1"><display-name lang="en">MBC 1</display-name>
                <display-name lang="ar">إم بي سي 1</display-name></channel>
              <programme start="20261213180000 +0300" stop="20261213190000 +0300" channel="mbc1">
                <title lang="en">News &amp; Weather</title>
                <title lang="ar">الأخبار والطقس</title>
                <desc><![CDATA[وصف <خاص>]]></desc>
              </programme>
              <programme channel="mbc1" start="20261213190000 +0300" stop="20261213200000 +0300">
                <title>Next &#8212; Show</title>
              </programme>
              <programme start="bad" stop="20261213200000 +0300" channel="mbc1">
                <title>Skipped</title>
              </programme>
            </tv>"#,
        );
        assert_eq!(guide.channel_name("mbc1"), Some("إم بي سي 1"));
        assert_eq!(guide.programmes.len(), 2);
        let (now, next) = guide.now_next("mbc1", 1797174000 + 600);
        assert_eq!(now.unwrap().title, "الأخبار والطقس");
        assert_eq!(now.unwrap().description.as_deref(), Some("وصف <خاص>"));
        assert_eq!(next.unwrap().title, "Next \u{2014} Show");
        let (gap_now, _) = guide.now_next("mbc1", 1797174000 - 3600);
        assert!(gap_now.is_none());
    }

    // ------------------------------------------------------------ Stalker

    #[test]
    fn stalker_config_and_mac() {
        assert_eq!(normalize_mac("00-1a-79-aa-bb-cc").unwrap(), "00:1A:79:AA:BB:CC");
        assert_eq!(normalize_mac("001a79aabbcc").unwrap(), "00:1A:79:AA:BB:CC");
        assert!(normalize_mac("00:1A:79").is_err());
        assert!(normalize_mac("http://x.example/001a79aabbcc").is_err());

        let bare = StalkerConfig::new("http://p.example:8080/", "00:1A:79:AA:BB:CC").unwrap();
        assert_eq!(bare.portal_url, "http://p.example:8080/portal.php");
        let full = StalkerConfig::new(
            "http://p.example/stalker_portal/server/load.php",
            "00:1A:79:AA:BB:CC",
        )
        .unwrap();
        assert_eq!(
            full.portal_url,
            "http://p.example/stalker_portal/server/load.php"
        );
        let handshake = bare.handshake_request();
        assert!(handshake.url.contains("action=handshake"));
        assert!(handshake
            .headers
            .iter()
            .any(|(k, v)| k == "Cookie" && v.contains("mac=00:1A:79:AA:BB:CC")));
    }

    #[test]
    fn stalker_handshake_profile_and_channels() {
        let session = parse_stalker_handshake(&json!({"js": {"token": "abc", "random": "r1"}}))
            .unwrap();
        assert_eq!(session.token, "abc");
        assert_eq!(
            parse_stalker_handshake(&json!({"js": {}})),
            Err(IptvError::AuthRejected)
        );
        assert!(parse_stalker_profile(&json!({"js": {"id": "9", "blocked": "0"}})).is_ok());
        assert_eq!(
            parse_stalker_profile(&json!({"js": {"id": "9", "blocked": 1}})),
            Err(IptvError::Blocked)
        );

        let cfg = StalkerConfig::new("http://p.example", "00:1A:79:AA:BB:CC").unwrap();
        let genres = parse_stalker_genres(&json!({"js": [
            {"id": "*", "title": "All"},
            {"id": "3", "title": "رياضة"}
        ]}));
        assert_eq!(genres.len(), 1);
        let channels = parse_stalker_channels(
            &json!({"js": {"data": [
                {"id": "11", "name": "Direct", "number": "2", "tv_genre_id": "3",
                 "logo": "/logos/d.png", "cmd": "ffmpeg http://cdn.example/d.ts"},
                {"id": "12", "name": "TmpLink", "tv_genre_id": "3",
                 "cmd": "ffmpeg http://cdn.example/t.ts", "use_http_tmp_link": "1"},
                {"id": "13", "name": "NoUrl", "cmd": "auto /ch/13"}
            ], "total_items": 3}}),
            Some(&cfg),
            &genres,
        );
        assert_eq!(channels.len(), 3);
        assert_eq!(channels[0].group.as_deref(), Some("رياضة"));
        assert_eq!(
            channels[0].logo_url.as_deref(),
            Some("http://p.example/logos/d.png")
        );
        assert!(channels[0].is_playable());
        // Temporary-link and url-less cmds are resolve-only, honestly.
        assert!(!channels[1].is_playable() && channels[1].needs_resolve());
        assert!(!channels[2].is_playable() && channels[2].needs_resolve());

        let link = parse_stalker_create_link(
            &json!({"js": {"cmd": "ffmpeg http://cdn.example/fresh.ts?token=x"}}),
        );
        assert_eq!(link.as_deref(), Some("http://cdn.example/fresh.ts?token=x"));
        assert!(parse_stalker_create_link(&json!({"js": {}})).is_none());
        assert_eq!(
            stalker_cmd_url("ffrt3 https://cdn.example/a.m3u8 extra").as_deref(),
            Some("https://cdn.example/a.m3u8")
        );
    }

    // ---------------------------------------------- favorites / search

    #[test]
    fn favorites_and_arabic_search() {
        let mut playlist = parse_m3u(
            "#EXTINF:-1 group-title=\"رياضة\",قناة الرياضة الأولى\nhttp://h/1.ts\n\
             #EXTINF:-1 group-title=\"أخبار\",الأخبار الآن\nhttp://h/2.ts\n\
             #EXTINF:-1,News Sport HD\nhttp://h/3.ts\n",
        );
        playlist.id = "pl".into();
        let mut favorites = Favorites::new();
        let first_id = playlist.channels[0].id.clone();
        assert!(favorites.toggle("pl", &first_id));
        assert!(favorites.contains("pl", &first_id));
        assert!(!favorites.contains("other", &first_id));
        assert_eq!(favorites.channels_of(&playlist).len(), 1);
        assert!(!favorites.toggle("pl", &first_id));
        assert!(favorites.is_empty());

        // Diacritics/hamza-insensitive Arabic search.
        let hits = playlist.search("الاخبار");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "الأخبار الآن");
        assert_eq!(normalize_search("ٱلْأَخْبَــار"), "الاخبار");
        // Ranked: name word-prefix beats group-only match.
        let hits = playlist.search("sport");
        assert_eq!(hits[0].name, "News Sport HD");
        let hits = playlist.search("رياضه");
        assert_eq!(hits[0].name, "قناة الرياضة الأولى");
        assert_eq!(playlist.search("").len(), 3);
        assert!(playlist.search("zzz").is_empty());

        // Combined filter: group + query.
        let sports = playlist
            .groups
            .iter()
            .find(|g| g.name == "رياضة")
            .unwrap()
            .clone();
        let filtered = filter_channels(&playlist, Some(&sports), None, "الاولي");
        assert_eq!(filtered.len(), 1);
        let none = filter_channels(&playlist, Some(&sports), Some(&favorites), "");
        assert!(none.is_empty());
    }

    // ------------------------------------------------------ health checks

    #[test]
    fn health_policy_clamps_concurrency() {
        assert_eq!(
            HealthPolicy::new(PlaylistKind::Xtream, true, 8).max_concurrent,
            1
        );
        assert_eq!(
            HealthPolicy::new(PlaylistKind::Stalker, true, 4).max_concurrent,
            1
        );
        assert_eq!(
            HealthPolicy::new(PlaylistKind::M3u, true, 99).max_concurrent,
            8
        );
        assert_eq!(
            HealthPolicy::new(PlaylistKind::M3u, true, 0).max_concurrent,
            1
        );
        assert!(!HealthPolicy::disabled(PlaylistKind::M3u).enabled);
    }

    #[test]
    fn health_opt_in_and_playback_gate() {
        let mut off = HealthChecker::new(HealthPolicy::disabled(PlaylistKind::Xtream), 3);
        assert_eq!(off.start(0, 3), Err(HealthBlock::Disabled));
        assert_eq!(off.try_dispatch(0), None);

        let mut checker = HealthChecker::new(
            HealthPolicy::new(PlaylistKind::Xtream, true, 1),
            3,
        );
        checker.set_playback_active(true, 0);
        checker.start(0, 3).unwrap();
        // Started during playback: parked, nothing dispatches.
        assert_eq!(checker.state(), HealthState::PausedPlayback);
        assert_eq!(checker.try_dispatch(10_000), None);
        checker.set_playback_active(false, 10_000);
        // Resume waits one delay (1500ms) after playback ends.
        assert_eq!(checker.try_dispatch(10_000), None);
        assert_eq!(checker.dispatch_wait_ms(10_000), Some(1500));
        assert_eq!(checker.try_dispatch(11_500), Some(0));
        // Xtream: exactly one in flight.
        assert_eq!(checker.try_dispatch(20_000), None);
        // Playback starting mid-check pauses further dispatch.
        checker.set_playback_active(true, 11_600);
        assert_eq!(
            checker.on_result(11_700, Some(200), None),
            HealthEvent::PausedPlayback
        );
        assert_eq!(checker.try_dispatch(99_000), None);
        checker.set_playback_active(false, 99_000);
        assert_eq!(checker.try_dispatch(100_500), Some(1));
        assert_eq!(
            checker.on_result(100_600, Some(404), None),
            HealthEvent::Continue
        );
        assert_eq!(checker.try_dispatch(102_100), Some(2));
        assert_eq!(
            checker.on_result(102_200, None, None),
            HealthEvent::Finished
        );
        assert_eq!(checker.ok_count(), 1);
        assert_eq!(checker.failed_count(), 2);
        assert!(checker.is_done());
    }

    #[test]
    fn health_m3u_concurrency_and_delay_stagger() {
        let mut checker =
            HealthChecker::new(HealthPolicy::new(PlaylistKind::M3u, true, 8), 20);
        checker.start(0, 20).unwrap();
        assert_eq!(checker.try_dispatch(0), Some(0));
        // Starts stagger by the 250ms delay even with free slots.
        assert_eq!(checker.try_dispatch(0), None);
        assert_eq!(checker.try_dispatch(250), Some(1));
        for i in 2..8usize {
            assert_eq!(checker.try_dispatch(250 * i as u64), Some(i));
        }
        // Eight in flight is the ceiling.
        assert_eq!(checker.try_dispatch(100_000), None);
        assert_eq!(checker.in_flight(), 8);
        checker.on_result(100_000, Some(200), None);
        assert_eq!(checker.try_dispatch(100_250), Some(8));
    }

    #[test]
    fn health_refusal_stops_run_and_cools_down() {
        for status in [403u16, 429, 451] {
            let mut checker =
                HealthChecker::new(HealthPolicy::new(PlaylistKind::M3u, true, 8), 10);
            checker.start(0, 10).unwrap();
            assert_eq!(checker.try_dispatch(0), Some(0));
            assert_eq!(checker.try_dispatch(250), Some(1));
            assert_eq!(
                checker.on_result(300, Some(status), Some(120)),
                HealthEvent::StoppedRefusal { status }
            );
            // No further dispatch, late results counted but stopped.
            assert_eq!(checker.try_dispatch(999_999), None);
            assert!(matches!(
                checker.on_result(400, Some(200), None),
                HealthEvent::StoppedRefusal { .. }
            ));
            assert_eq!(checker.checked(), 2);
            // Restart blocked until Retry-After cooldown passes.
            assert!(matches!(
                checker.start(60_000, 10),
                Err(HealthBlock::CoolingDown { .. })
            ));
            checker.start(300 + 120_000, 10).unwrap();
            assert_eq!(checker.state(), HealthState::Running);
        }
        // 404/500 fail one channel only.
        assert!(!health_status_is_refusal(404));
        assert!(!health_status_is_refusal(500));
        assert!(health_status_is_ok(206) && health_status_is_ok(302));
        assert!(!health_status_is_ok(401));
    }

    #[test]
    fn health_account_headroom_and_cancel() {
        let mut checker =
            HealthChecker::new(HealthPolicy::new(PlaylistKind::Xtream, true, 1), 5);
        checker.set_account_limits(Some(1), Some(1));
        assert_eq!(
            checker.start(0, 5),
            Err(HealthBlock::NoConnectionHeadroom)
        );
        checker.set_account_limits(Some(2), Some(1));
        checker.start(0, 5).unwrap();
        assert_eq!(checker.try_dispatch(0), Some(0));
        // Account fills up mid-run: dispatch pauses, check finishes.
        checker.set_account_limits(Some(2), Some(2));
        checker.on_result(100, Some(200), None);
        assert_eq!(checker.try_dispatch(100_000), None);
        checker.set_account_limits(Some(2), Some(0));
        assert_eq!(checker.try_dispatch(100_000), Some(1));
        checker.cancel();
        assert_eq!(checker.state(), HealthState::Cancelled);
        assert_eq!(checker.on_result(100_100, Some(200), None), HealthEvent::Ignored);
        // Turning opt-in off mid-run stops everything.
        checker.start(200_000, 5).unwrap();
        checker.set_policy(HealthPolicy::disabled(PlaylistKind::Xtream));
        assert_eq!(checker.state(), HealthState::Disabled);
        assert_eq!(checker.try_dispatch(200_000), None);
    }
}
