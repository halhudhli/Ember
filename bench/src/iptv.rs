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

use std::collections::{BTreeSet, HashMap};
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

/// Inverse of [`civil_to_unix`] (UTC): `(year, month, day, hour,
/// minute, second)`. Used to format panel-clock dates for Xtream
/// timeshift URLs and account expiry labels without a chrono dep.
pub fn unix_to_civil_utc(unix: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, (secs / 3600) as u32, ((secs % 3600) / 60) as u32, (secs % 60) as u32)
}

/// `YYYY-MM-DD:HH-MM` for a unix instant read as UTC civil time —
/// the Xtream timeshift path segment (callers add the panel clock
/// offset first, see [`XtreamAccount::panel_offset_secs`]).
pub fn format_timeshift_stamp(unix: i64) -> String {
    let (y, mo, d, h, mi, _) = unix_to_civil_utc(unix);
    format!("{y:04}-{mo:02}-{d:02}:{h:02}-{mi:02}")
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

/// Provider id as a canonical string: numbers and numeric strings
/// agree (`7`, `"7"`, `7.0` all become `"7"` — panels mix these
/// between the categories and streams answers, and a mismatch
/// silently loses every category name), arrays take their first
/// element (`category_id: [7, 8]`), comma lists their first entry.
fn jid(v: &serde_json::Value, key: &str) -> Option<String> {
    value_to_id(v.get(key)?)
}

fn value_to_id(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => {
            let s = s.trim().split(',').next().unwrap_or("").trim();
            if s.is_empty() {
                None
            } else if let Ok(n) = s.parse::<i64>() {
                Some(n.to_string())
            } else if let Ok(f) = s.parse::<f64>() {
                if f.fract() == 0.0 && f.abs() < 9.0e15 {
                    Some((f as i64).to_string())
                } else {
                    Some(s.to_string())
                }
            } else {
                Some(s.to_string())
            }
        }
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i.to_string())
            } else if let Some(u) = n.as_u64() {
                Some(u.to_string())
            } else {
                n.as_f64().map(|f| {
                    if f.fract() == 0.0 && f.abs() < 9.0e15 {
                        (f as i64).to_string()
                    } else {
                        f.to_string()
                    }
                })
            }
        }
        serde_json::Value::Array(a) => a.first().and_then(value_to_id),
        _ => None,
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
    for key in ["result", "items", "movies", "vod_streams", "series_list"] {
        if let Some(a) = v.get(key).and_then(|x| x.as_array()) {
            return Some(a);
        }
    }
    v.get("js").and_then(|js| js.as_array())
}

/// Rows from array/wrapper or object-map shape (parity with live).
fn jrows<'a>(v: &'a serde_json::Value, keys: &[&str], id_keys: &[&str]) -> Vec<&'a serde_json::Value> {
    if let Some(arr) = jarray(v, keys) {
        return arr.iter().collect();
    }
    match v.as_object() {
        Some(map) => map.values().filter(|row| id_keys.iter().any(|k| jid(row, k).is_some())).collect(),
        None => Vec::new(),
    }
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
    /// M3U catch-up URL template/suffix (`catchup-source`). May
    /// embed a token exactly like `url`: redacted in `Debug`,
    /// never serialized to disk or the channel snapshot.
    #[serde(skip)]
    pub catchup_source: Option<String>,
    /// Catch-up scheme (`default`/`append`/`shift`/`flussonic`/
    /// `xc` from M3U, `xtream`/`stalker` for account playlists).
    /// A plain scheme name, safe to persist.
    #[serde(default)]
    pub catchup_type: Option<String>,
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
            catchup_source: None,
            catchup_type: None,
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
    /// Archive playback is advertised (depth, scheme or template).
    pub fn has_catchup(&self) -> bool {
        self.catchup_days.is_some_and(|d| d > 0)
            || self.catchup_source.is_some()
            || self.catchup_type.is_some()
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
            .field(
                "catchup_source",
                &self.catchup_source.as_deref().map(redact_url_host),
            )
            .field("catchup_type", &self.catchup_type)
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
    /// Every advertised XMLTV source (`url-tvg` may list several,
    /// comma-separated): all are tried and merged, not just the
    /// first. Same secrecy rules as `epg_url`.
    #[serde(skip)]
    pub epg_urls: Vec<String>,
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
            epg_urls: Vec::new(),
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
        // O(groups) via an id index — the old nested `find`/`any`
        // was O(groups^2) and, through groups_from_channels,
        // O(channels x groups) on a 20k-channel account.
        let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(derived.len());
        for (i, g) in derived.iter().enumerate() {
            by_id.entry(g.id.as_str()).or_insert(i);
        }
        let mut used = vec![false; derived.len()];
        let mut merged: Vec<Group> = Vec::with_capacity(derived.len());
        for seeded in self.groups.drain(..) {
            if let Some(&i) = by_id.get(seeded.id.as_str()) {
                if !used[i] && derived[i].name == seeded.name {
                    used[i] = true;
                    merged.push(derived[i].clone());
                }
            }
        }
        for (i, g) in derived.into_iter().enumerate() {
            if !used[i] {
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
            .field("epg_urls", &self.epg_urls.len())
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
    // O(channels): id -> group index map. The old linear `find`
    // per channel was 20k x 263 string compares on the owner's
    // account. Groups are distinct by (id, name); the map keys on
    // id and verifies the name, falling back to a scan only for
    // the pathological same-id-different-name case.
    let mut groups: Vec<Group> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut ungrouped = 0usize;
    for channel in channels {
        let (id, name): (&str, &str) = match (&channel.group_id, &channel.group) {
            (None, None) => {
                ungrouped += 1;
                continue;
            }
            (Some(gid), Some(name)) => (gid.as_str(), name.as_str()),
            (Some(gid), None) => (gid.as_str(), gid.as_str()),
            (None, Some(name)) => (name.as_str(), name.as_str()),
        };
        let index = match by_id.get(id) {
            Some(&i) if groups[i].name == name => i,
            Some(_) => match groups.iter().position(|g| g.id == id && g.name == name) {
                Some(i) => i,
                None => {
                    groups.push(Group {
                        id: id.to_string(),
                        name: name.to_string(),
                        channel_count: 0,
                    });
                    groups.len() - 1
                }
            },
            None => {
                by_id.insert(id.to_string(), groups.len());
                groups.push(Group {
                    id: id.to_string(),
                    name: name.to_string(),
                    channel_count: 0,
                });
                groups.len() - 1
            }
        };
        groups[index].channel_count += 1;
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
    catchup_source: Option<String>,
    catchup_type: Option<String>,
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
    let mut epg_urls: Vec<String> = Vec::new();
    let mut pending: Option<PendingExtinf> = None;
    let mut sticky_group: Option<String> = None;
    // Playlist-level catch-up defaults from `#EXTM3U` (per-channel
    // attributes win). `catchup="7"` is a depth, `catchup="shift"`
    // a scheme — both spellings exist in the wild.
    let mut header_catchup_days: Option<u32> = None;
    let mut header_catchup_source: Option<String> = None;
    let mut header_catchup_type: Option<String> = None;
    let mut seen_ids: HashMap<String, usize> = HashMap::new();

    let push_channel = |channels: &mut Vec<Channel>,
                            seen_ids: &mut HashMap<String, usize>,
                            mut channel: Channel| {
        // O(1) duplicate suffixing; a linear scan here made a
        // 20k-entry M3U quadratic.
        let count = {
            let entry = seen_ids.entry(channel.id.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        if count > 1 {
            channel.id = format!("{}-{count}", channel.id);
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
            // Every guide source attribute, each possibly a
            // comma-separated list: all are kept and later tried.
            for (key, url) in &attrs {
                if ["x-tvg-url", "url-tvg", "tvg-url"].contains(&key.as_str()) {
                    for part in url.split(',') {
                        let part = part.trim();
                        if !part.is_empty()
                            && !epg_urls.iter().any(|u| u == part)
                            && epg_urls.len() < 8
                        {
                            epg_urls.push(part.to_string());
                        }
                    }
                }
            }
            header_catchup_source =
                attr(&attrs, &["catchup-source"]).map(str::to_string);
            header_catchup_type =
                attr(&attrs, &["catchup-type"]).map(|t| t.to_ascii_lowercase());
            header_catchup_days = attr(&attrs, &["catchup-days", "timeshift"])
                .and_then(|n| n.parse::<u32>().ok())
                .filter(|&d| d > 0);
            if let Some(raw) = attr(&attrs, &["catchup"]) {
                match raw.parse::<u32>() {
                    Ok(days) if days > 0 => {
                        header_catchup_days.get_or_insert(days);
                    }
                    _ => {
                        header_catchup_type
                            .get_or_insert_with(|| raw.to_ascii_lowercase());
                    }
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
                catchup_source: attr(&attrs, &["catchup-source"]).map(str::to_string),
                catchup_type: attr(&attrs, &["catchup-type"])
                    .map(|t| t.to_ascii_lowercase())
                    .or_else(|| {
                        // `catchup="shift"` (non-numeric) is a scheme.
                        attr(&attrs, &["catchup"])
                            .filter(|v| v.parse::<u32>().is_err())
                            .map(|t| t.to_ascii_lowercase())
                    }),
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
        channel.catchup_days = p.catchup_days.or(header_catchup_days);
        channel.catchup_source = p.catchup_source.or_else(|| header_catchup_source.clone());
        channel.catchup_type = p.catchup_type.or_else(|| header_catchup_type.clone());
        channel.url = Some(url);
        channel.headers = p.headers;
        channel.headers.extend(pipe_headers);
        push_channel(&mut channels, &mut seen_ids, channel);
    }

    let mut playlist = Playlist::new("", "", PlaylistKind::M3u, channels);
    playlist.epg_url = epg_urls.first().cloned();
    playlist.epg_urls = epg_urls;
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
    archive_only: bool,
) -> Vec<&'a Channel> {
    let base: Vec<&Channel> = playlist
        .channels
        .iter()
        .filter(|c| !archive_only || c.has_catchup())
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

// --------------------------------------------------------- smart paste
//
// One-paste detection (mawj-style): whatever the user pastes — a
// `get.php` / `player_api.php` / `xmltv.php` / `enigma2.php` link, a
// bare `host:port`, `user:pass@host`, a scheme-less link, an M3U URL,
// a Stalker portal with a MAC somewhere in the text, or labelled
// `Server:/Username:/Password:/MAC:` lines — is split into its parts
// so the UI only asks for what is actually missing. Credentials are
// percent-decoded; `Debug` never shows them, and nothing here logs.

/// What a paste turned out to be. `base_url` is
/// `protocol://host[:port][path-prefix]` with userinfo, endpoint,
/// query and fragment stripped. `url` carries the full link only
/// where the link itself is the payload (generic M3U, Stalker
/// portal endpoint); for Xtream it is `None` because
/// base+username+password rebuild everything, and retaining the
/// pasted secret-bearing string would only invite logging it.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedPaste {
    pub kind: PlaylistKind,
    pub base_url: String,
    pub protocol: String,
    pub host: String,
    pub port: Option<u16>,
    /// Path prefix before the endpoint (`/panel` in
    /// `http://host/panel/get.php?…`), `""` when there is none.
    pub path_prefix: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub mac: Option<String>,
    pub url: Option<String>,
    /// Endpoint file the paste pointed at (`get.php`, `portal.php`,
    /// `live` for a `/live/user/pass/id.ts` stream link, …).
    pub endpoint: Option<String>,
}

impl ParsedPaste {
    /// `protocol://host[:port]`, safe for diagnostics/UI notes.
    pub fn host_label(&self) -> String {
        redact_url_host(&self.base_url)
    }
    /// True when this was an Xtream M3U link (`get.php?…type=m3u…`)
    /// rather than a generic M3U file: fetch it as Xtream, not as a
    /// raw playlist download.
    pub fn is_xtream_m3u_link(&self) -> bool {
        self.kind == PlaylistKind::Xtream && self.endpoint.as_deref() == Some("get.php")
    }
    /// True only for an actual `.m3u`/`.m3u8` file link, as
    /// opposed to a generic path (`/panel`, `/playlist`) whose
    /// kind cannot be told from the URL alone.
    pub fn is_m3u_file(&self) -> bool {
        self.url
            .as_deref()
            .map(|u| u.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase())
            .is_some_and(|path| path.ends_with(".m3u") || path.ends_with(".m3u8"))
    }
    pub fn has_credentials(&self) -> bool {
        self.username.as_deref().is_some_and(|u| !u.is_empty())
            && self.password.as_deref().is_some_and(|p| !p.is_empty())
    }
}

impl fmt::Debug for ParsedPaste {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let present = |v: &Option<String>| v.as_ref().map(|_| mask(""));
        f.debug_struct("ParsedPaste")
            .field("kind", &self.kind)
            .field("base_url", &self.host_label())
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path_prefix", &self.path_prefix)
            .field("username", &present(&self.username))
            .field("password", &present(&self.password))
            .field("mac", &present(&self.mac))
            .field("url", &self.url.as_deref().map(redact_url_host))
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

/// Xtream shape the add-playlist UI consumes: empty strings (not
/// `None`) for missing credentials, so a bare host still returns
/// `Some` and the UI asks only for what is missing.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedXtreamLink {
    pub base_url: String,
    pub protocol: String,
    pub host: String,
    pub port: Option<u16>,
    pub path_prefix: String,
    pub username: String,
    pub password: String,
    pub host_label: String,
}

impl fmt::Debug for ParsedXtreamLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedXtreamLink")
            .field("base_url", &self.host_label)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path_prefix", &self.path_prefix)
            .field("username", &mask(&self.username))
            .field("password", &mask(&self.password))
            .finish()
    }
}

/// Stalker shape the add-playlist UI consumes; `mac` is `""` when
/// the paste carried none.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedStalkerLink {
    pub portal_url: String,
    pub protocol: String,
    pub host: String,
    pub port: Option<u16>,
    pub mac: String,
    pub host_label: String,
}

impl fmt::Debug for ParsedStalkerLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedStalkerLink")
            .field("portal_url", &self.host_label)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("mac", &mask(&self.mac))
            .finish()
    }
}

/// Percent-decode without the query-string `+`→space rule (userinfo
/// and path segments keep a literal `+`).
fn percent_decode_strict(s: &str) -> String {
    percent_decode(&s.replace('+', "%2B"))
}

/// First MAC address in free text: `00:1A:79:XX:XX:XX` (also
/// dash-separated), a `mac=`/`MAC:` labelled value in any common
/// spelling (colon/dash/dot/bare 12 hex), percent-encoded or not.
/// Normalized to uppercase colon form. `None` when absent — a
/// random hex string or a stream id is never guessed into a MAC.
pub fn extract_mac_address(text: &str) -> Option<String> {
    // Labelled forms first: `mac=001A79AABBCC`, `MAC: 00-1a-79-…`.
    let lower = text.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(pos) = lower[search_from..].find("mac") {
        let at = search_from + pos;
        let rest = text[at + 3..].trim_start();
        if let Some(value) = rest.strip_prefix(['=', ':']) {
            let token: String = value
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '-' | '.'))
                .collect();
            if let Ok(mac) = normalize_mac(&token) {
                return Some(mac);
            }
            // Percent-encoded labelled value: mac=00%3A1A%3A…
            let raw_token: String = value
                .trim_start()
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, '&' | '"' | '\''))
                .collect();
            if let Ok(mac) = normalize_mac(&percent_decode_strict(&raw_token)) {
                return Some(mac);
            }
        }
        search_from = at + 3;
    }
    // Bare colon/dash form anywhere in the text.
    let bytes = text.as_bytes();
    let is_hex = |b: u8| b.is_ascii_hexdigit();
    let mut i = 0;
    while i + 17 <= bytes.len() {
        let sep = bytes[i + 2];
        if (sep == b':' || sep == b'-')
            && (i == 0 || !(is_hex(bytes[i - 1]) || bytes[i - 1] == sep))
            && (0..6).all(|g| {
                let at = i + g * 3;
                is_hex(bytes[at]) && is_hex(bytes[at + 1]) && (g == 5 || bytes[at + 2] == sep)
            })
            && (i + 17 == bytes.len() || !(is_hex(bytes[i + 17]) || bytes[i + 17] == sep))
        {
            if let Ok(mac) = normalize_mac(&text[i..i + 17]) {
                return Some(mac);
            }
        }
        i += 1;
    }
    None
}

/// `Server: … / Username: … / Password: … / MAC: …` labelled lines
/// (also `=`), as providers send them in welcome messages.
fn labelled_fields(text: &str) -> HashMap<&'static str, String> {
    let mut out: HashMap<&'static str, String> = HashMap::new();
    for line in text.lines() {
        let line = line.trim().trim_start_matches(['-', '*', '•', ' ']);
        let Some((key, value)) = line.split_once([':', '=']) else {
            continue;
        };
        let key_norm: String = key
            .trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let slot = match key_norm.as_str() {
            "server" | "host" | "url" | "portal" | "link" | "serverurl" | "portalurl" => "url",
            "username" | "user" | "login" => "username",
            "password" | "pass" | "passwd" => "password",
            "mac" | "macaddress" => "mac",
            _ => continue,
        };
        // A URL line splits at its scheme colon (`http://…`): the
        // key would be "http", never a slot, so this is safe. But
        // `URL: http://…` keeps the whole value — good.
        let value = value
            .trim()
            .trim_matches(['"', '\'', '<', '>', ',', ';'])
            .to_string();
        if !value.is_empty() {
            out.entry(slot).or_insert(value);
        }
    }
    out
}

fn looks_like_host_token(token: &str) -> bool {
    let token = token.trim_matches(['"', '\'', '<', '>', '(', ')', '[', ']', ',', ';']);
    if token.is_empty() || token.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    if token.contains("://") {
        return true;
    }
    let lower = token.to_ascii_lowercase();
    if [
        "get.php",
        "player_api.php",
        "xmltv.php",
        "enigma2.php",
        "portal.php",
        "load.php",
        ".m3u",
        "stalker_portal",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }
    // host[:port][/path] or user:pass@host — needs a dot in the host
    // part, a port, or userinfo, so plain words are not hosts.
    let authority = token.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = host_port.rsplit(':').next().unwrap_or("");
    let has_port = host_port
        .rsplit(':')
        .next()
        .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        && host_port.contains(':');
    (host.contains('.') && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')))
        || has_port
        || authority.contains('@')
}

/// The URL-ish token inside a paste: a labelled server line wins,
/// else the first token that looks like a link/host (preferring one
/// with a scheme or a known endpoint over a bare host mention).
fn paste_candidate<'a>(text: &'a str, labelled: &'a HashMap<&'static str, String>) -> Option<String> {
    if let Some(url) = labelled.get("url") {
        return Some(url.clone());
    }
    let mut bare: Option<String> = None;
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(['"', '\'', '<', '>', '(', ')', ',', ';']);
        if !looks_like_host_token(token) {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if token.contains("://")
            || lower.contains(".php")
            || lower.contains(".m3u")
            || token.contains('@')
            || token.contains('?')
        {
            return Some(token.to_string());
        }
        if bare.is_none() {
            bare = Some(token.to_string());
        }
    }
    bare
}

const XTREAM_ENDPOINTS: [&str; 5] = [
    "get.php",
    "player_api.php",
    "xmltv.php",
    "enigma2.php",
    "panel_api.php",
];

/// Parse any pasted playlist source. See the section docs above.
/// `None` when nothing host-like is present at all.
pub fn parse_pasted_source(input: &str) -> Option<ParsedPaste> {
    let text = input.trim();
    if text.is_empty() || text.len() > 64 * 1024 {
        return None;
    }
    let labelled = labelled_fields(text);
    let candidate = paste_candidate(text, &labelled)?;
    let mac_in_text = extract_mac_address(text)
        .or_else(|| labelled.get("mac").and_then(|m| normalize_mac(m).ok()));

    // Fragment never carries meaning here (a MAC inside it was
    // already found by extract_mac_address over the whole text).
    let no_fragment = candidate.split('#').next().unwrap_or("");
    let (before_query, query) = match no_fragment.split_once('?') {
        Some((a, q)) => (a, q),
        None => (no_fragment, ""),
    };
    // Query params, any order, case-insensitive keys, `&` or `;`.
    let mut params: HashMap<String, String> = HashMap::new();
    for pair in query.split(['&', ';']) {
        if let Some((k, v)) = pair.split_once('=') {
            let key = percent_decode_strict(k.trim()).to_ascii_lowercase();
            let value = percent_decode(v.trim());
            if !value.is_empty() {
                params.entry(key).or_insert(value);
            }
        }
    }
    let param = |keys: &[&str]| keys.iter().find_map(|k| params.get(*k).cloned());

    // Scheme: explicit http/https, protocol-relative, or missing
    // (default http — Xtream panels; https when the port says so,
    // decided after the port is known).
    let (explicit_scheme, rest) = if let Some((scheme, rest)) = before_query.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        (Some(scheme), rest)
    } else if let Some(rest) = before_query.strip_prefix("//") {
        (None, rest)
    } else {
        (None, before_query)
    };
    let (authority, raw_path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.chars().any(|c| c.is_whitespace()) {
        return None;
    }
    // user:pass@host (percent-encoded creds decoded, `+` literal).
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((ui, hp)) if !hp.is_empty() => (Some(ui), hp),
        _ => (None, authority),
    };
    let (ui_user, ui_pass) = match userinfo {
        Some(ui) => match ui.split_once(':') {
            Some((u, p)) => (
                Some(percent_decode_strict(u)),
                Some(percent_decode_strict(p)),
            ),
            None => (Some(percent_decode_strict(ui)), None),
        },
        None => (None, None),
    };
    // Host / port, IPv6-aware.
    let (host, port) = if let Some(close) = host_port.strip_prefix('[').and_then(|r| {
        r.find(']').map(|i| (r[..i].to_string(), &r[i + 1..]))
    }) {
        let (host, tail) = close;
        let port = match tail.strip_prefix(':') {
            Some(p) => Some(p.parse::<u16>().ok().filter(|&p| p > 0)?),
            None if tail.is_empty() => None,
            None => return None,
        };
        (host.to_ascii_lowercase(), port)
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                (h.to_ascii_lowercase(), Some(p.parse::<u16>().ok().filter(|&p| p > 0)?))
            }
            Some(_) => return None, // colon with a non-port tail
            None => (host_port.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':'))
        || (!host.contains('.') && !host.contains(':') && host != "localhost" && port.is_none() && raw_path.is_empty())
    {
        return None;
    }
    let protocol = explicit_scheme.unwrap_or_else(|| {
        if port == Some(443) {
            "https".to_string()
        } else {
            "http".to_string()
        }
    });
    let host_display = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let origin = match port {
        Some(p) => format!("{protocol}://{host_display}:{p}"),
        None => format!("{protocol}://{host_display}"),
    };

    // Path: endpoint detection, prefix, /live/user/pass/id pattern.
    let path = raw_path.trim_end_matches('/');
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let last_lower = segments.last().map(|s| s.to_ascii_lowercase());
    let mut endpoint: Option<String> = None;
    let mut prefix_segments: &[&str] = &segments;
    let mut path_user: Option<String> = None;
    let mut path_pass: Option<String> = None;
    if let Some(last) = &last_lower {
        if XTREAM_ENDPOINTS.contains(&last.as_str())
            || last == "portal.php"
            || last == "load.php"
            || last == "enigma2"
        {
            endpoint = Some(if last == "enigma2" {
                "enigma2.php".to_string()
            } else {
                last.clone()
            });
            prefix_segments = &segments[..segments.len() - 1];
        }
    }
    if endpoint.is_none() {
        // /live/{user}/{pass}/{id}.ts (also movie/series): the
        // stream link itself carries the account.
        if let Some(i) = segments
            .iter()
            .position(|s| matches!(s.to_ascii_lowercase().as_str(), "live" | "movie" | "series"))
        {
            if segments.len() >= i + 4 {
                endpoint = Some("live".to_string());
                prefix_segments = &segments[..i];
                path_user = Some(percent_decode_strict(segments[i + 1]));
                path_pass = Some(percent_decode_strict(segments[i + 2]));
            }
        }
    }
    let is_m3u_file = last_lower
        .as_deref()
        .is_some_and(|l| l.ends_with(".m3u") || l.ends_with(".m3u8"));
    let path_prefix = if prefix_segments.is_empty() {
        String::new()
    } else {
        format!("/{}", prefix_segments.join("/"))
    };
    let base_url = format!("{origin}{path_prefix}");

    let username = param(&["username", "user"])
        .or(ui_user)
        .or(path_user)
        .or_else(|| labelled.get("username").cloned())
        .filter(|u| !u.trim().is_empty())
        .map(|u| u.trim().to_string());
    let password = param(&["password", "pass"])
        .or(ui_pass)
        .or(path_pass)
        .or_else(|| labelled.get("password").cloned())
        .filter(|p| !p.is_empty());
    let mac = param(&["mac"])
        .and_then(|m| normalize_mac(&m).ok())
        .or(mac_in_text);

    let stalker_path = path.to_ascii_lowercase().contains("stalker_portal")
        || matches!(endpoint.as_deref(), Some("portal.php") | Some("load.php"))
        || last_lower.as_deref() == Some("c");
    let kind = if endpoint
        .as_deref()
        .is_some_and(|e| XTREAM_ENDPOINTS.contains(&e) || e == "live")
    {
        PlaylistKind::Xtream
    } else if stalker_path || (mac.is_some() && username.is_none() && !is_m3u_file) {
        PlaylistKind::Stalker
    } else if is_m3u_file {
        PlaylistKind::M3u
    } else if username.is_some() && password.is_some() {
        // Bare host + credentials (query/userinfo/labelled): an
        // Xtream account, not a playlist file.
        PlaylistKind::Xtream
    } else if raw_path.is_empty() || path_prefix.is_empty() {
        // Bare host[:port]: the Xtream server field shape. The UI
        // asks for credentials next; Stalker callers use
        // parse_stalker_link, which also accepts a bare host.
        PlaylistKind::Xtream
    } else {
        PlaylistKind::M3u
    };

    let url = match kind {
        PlaylistKind::M3u => {
            // The link is the payload: rebuild it whole (scheme
            // filled in, userinfo/query preserved as pasted).
            let mut full = format!("{protocol}://{authority}{raw_path}");
            if !query.is_empty() {
                full.push('?');
                full.push_str(query);
            }
            Some(full)
        }
        PlaylistKind::Stalker => {
            // Portal endpoint as pasted (query dropped: a mac= in
            // it was extracted above), or the base for
            // StalkerConfig to complete.
            if endpoint.is_some() || last_lower.as_deref() == Some("c") {
                Some(format!("{origin}{path}"))
            } else {
                Some(base_url.clone())
            }
        }
        PlaylistKind::Xtream => None,
    };

    Some(ParsedPaste {
        kind,
        base_url,
        protocol,
        host,
        port,
        path_prefix,
        username,
        password,
        mac,
        url,
        endpoint,
    })
}

/// Xtream view of a paste. `Some` for Xtream links and bare hosts
/// (credentials possibly empty); `None` for a generic M3U file or a
/// Stalker portal, so the M3U flow can keep those untouched.
pub fn parse_xtream_link(input: &str) -> Option<ParsedXtreamLink> {
    let parsed = parse_pasted_source(input)?;
    if parsed.kind == PlaylistKind::Stalker || parsed.is_m3u_file() {
        return None;
    }
    Some(ParsedXtreamLink {
        host_label: parsed.host_label(),
        base_url: parsed.base_url,
        protocol: parsed.protocol,
        host: parsed.host,
        port: parsed.port,
        path_prefix: parsed.path_prefix,
        username: parsed.username.unwrap_or_default(),
        password: parsed.password.unwrap_or_default(),
    })
}

/// Stalker view of a paste. `Some` for portal links, a host with a
/// MAC anywhere in the text, and bare hosts (the Stalker add flow
/// asks for the MAC next); `None` for Xtream links / M3U files.
pub fn parse_stalker_link(input: &str) -> Option<ParsedStalkerLink> {
    let parsed = parse_pasted_source(input)?;
    let bare_host = parsed.endpoint.is_none() && parsed.username.is_none();
    if (parsed.kind != PlaylistKind::Stalker && !bare_host) || parsed.is_m3u_file() {
        return None;
    }
    Some(ParsedStalkerLink {
        host_label: parsed.host_label(),
        portal_url: parsed.url.unwrap_or_else(|| parsed.base_url.clone()),
        protocol: parsed.protocol,
        host: parsed.host,
        port: parsed.port,
        mac: parsed.mac.unwrap_or_default(),
    })
}

/// True when an M3U-field paste is really an Xtream `get.php` link
/// (fetch as Xtream; a raw M3U download of it also works but loses
/// categories/account/EPG wiring).
pub fn is_xtream_m3u_link(input: &str) -> bool {
    parse_pasted_source(input).is_some_and(|p| p.is_xtream_m3u_link())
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
    /// Accepts anything [`parse_pasted_source`] understands as
    /// Xtream (bare `host:port`, scheme-less, `user:pass@host`,
    /// pasted endpoint links); explicit username / password
    /// arguments win over ones recovered from the paste.
    pub fn new(base_url: &str, username: &str, password: &str) -> IptvResult<Self> {
        // Smart paste: bare host:port, missing scheme, user:pass@
        // host, and pasted get.php/player_api.php/xmltv.php/
        // enigma2.php links (any query order, percent-encoded
        // credentials, path prefix) all normalize here. Explicit
        // username/password arguments win over recovered ones.
        let parsed = parse_pasted_source(base_url).ok_or(IptvError::InvalidUrl)?;
        // A generic path (/panel) classifies as M3u from the URL
        // alone; in this constructor's context it is an Xtream
        // base with a prefix. Only a real playlist file or a
        // Stalker portal is rejected.
        if parsed.kind == PlaylistKind::Stalker || parsed.is_m3u_file() {
            return Err(IptvError::InvalidUrl);
        }
        let username = if username.trim().is_empty() {
            parsed.username.unwrap_or_default()
        } else {
            username.trim().to_string()
        };
        let password = if password.is_empty() {
            parsed.password.unwrap_or_default()
        } else {
            password.to_string()
        };
        if username.is_empty() || password.is_empty() {
            return Err(IptvError::MissingField("xtream-credentials"));
        }
        Ok(XtreamConfig {
            base_url: parsed.base_url,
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
    /// Simple data table for one stream: the full EPG including
    /// past programmes with `has_archive` flags — the catch-up
    /// guide source (short EPG only looks forward). Secret URL.
    pub fn simple_epg_url(&self, stream_id: i64) -> String {
        self.player_api_url(
            Some("get_simple_data_table"),
            &[("stream_id", &stream_id.to_string())],
        )
    }
    /// Canonical Xtream timeshift (archive) URL:
    /// `{base}/timeshift/{user}/{pass}/{minutes}/{yyyy-MM-dd:HH-mm}/{id}.{ext}`.
    /// The stamp is panel-local time, so `panel_offset_secs`
    /// (panel clock minus UTC, see
    /// [`XtreamAccount::panel_offset_secs`]) is added to the UTC
    /// start before formatting. CONTAINS THE PASSWORD.
    pub fn timeshift_url(
        &self,
        stream_id: i64,
        start_unix: i64,
        end_unix: i64,
        ext: &str,
        panel_offset_secs: i64,
    ) -> String {
        let ext: String = ext.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let ext = if ext.is_empty() { "ts".to_string() } else { ext };
        let minutes = ((end_unix - start_unix).max(60) + 59) / 60;
        format!(
            "{}/timeshift/{}/{}/{}/{}/{}.{}",
            self.base_url,
            percent_encode(&self.username),
            percent_encode(&self.password),
            minutes,
            format_timeshift_stamp(start_unix + panel_offset_secs),
            stream_id,
            ext
        )
    }
    /// Ordered timeshift candidates, canonical form first. The
    /// caller tries them in order and stops at the first that
    /// answers — a ladder, never a blind retry of the same URL:
    /// canonical, alternate container, un-shifted stamp (when a
    /// panel offset was applied), then the legacy
    /// `streaming/timeshift.php` form some panels still serve.
    pub fn timeshift_urls(
        &self,
        stream_id: i64,
        start_unix: i64,
        end_unix: i64,
        ext: &str,
        panel_offset_secs: i64,
    ) -> Vec<String> {
        let minutes = ((end_unix - start_unix).max(60) + 59) / 60;
        let alt_ext = if ext.eq_ignore_ascii_case("m3u8") { "ts" } else { "m3u8" };
        let mut urls = vec![
            self.timeshift_url(stream_id, start_unix, end_unix, ext, panel_offset_secs),
            self.timeshift_url(stream_id, start_unix, end_unix, alt_ext, panel_offset_secs),
        ];
        if panel_offset_secs != 0 {
            urls.push(self.timeshift_url(stream_id, start_unix, end_unix, ext, 0));
        }
        urls.push(format!(
            "{}/streaming/timeshift.php?username={}&password={}&stream={}&start={}&duration={}",
            self.base_url,
            percent_encode(&self.username),
            percent_encode(&self.password),
            stream_id,
            format_timeshift_stamp(start_unix + panel_offset_secs).replace(':', "-"),
            minutes
        ));
        urls.dedup();
        urls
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
    /// Panel clock as a unix instant (`server_info.timestamp_now`),
    /// when the panel reports it.
    #[serde(default)]
    pub server_time_unix: Option<i64>,
    /// Panel wall-clock (`server_info.time_now`, zone-less) read as
    /// civil time; with the local clock this yields the panel's
    /// UTC offset for timeshift stamps.
    #[serde(default)]
    pub server_naive_unix: Option<i64>,
    #[serde(default)]
    pub server_timezone: Option<String>,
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
    /// Panel clock offset from UTC in seconds, for formatting
    /// timeshift stamps in panel-local time. From the zone-less
    /// `time_now` when present (rounded to the nearest quarter
    /// hour — real zone offsets are), else 0. Clamped to ±14h so
    /// a broken panel clock cannot shift archive requests by days.
    pub fn panel_offset_secs(&self, local_now_unix: i64) -> i64 {
        panel_clock_offset_secs(self.server_naive_unix, local_now_unix)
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

/// Panel UTC offset from its zone-less wall clock: naive panel
/// time minus local unix time, rounded to a quarter hour and
/// clamped to ±14h. `None` (panel said nothing) means UTC.
pub fn panel_clock_offset_secs(server_naive_unix: Option<i64>, local_now_unix: i64) -> i64 {
    let Some(naive) = server_naive_unix else { return 0 };
    let raw = naive - local_now_unix;
    let rounded = (raw as f64 / 900.0).round() as i64 * 900;
    rounded.clamp(-14 * 3600, 14 * 3600)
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
    let server = v.get("server_info");
    Ok(XtreamAccount {
        status: jstr(info, "status").unwrap_or_default(),
        exp_date_unix: ji64(info, "exp_date").filter(|&t| t > 0),
        max_connections: ju32(info, "max_connections"),
        active_cons: ju32(info, "active_cons"),
        allowed_output_formats: allowed,
        is_trial: jbool(info, "is_trial"),
        server_time_unix: server
            .and_then(|s| ji64(s, "timestamp_now"))
            .filter(|&t| t > 0),
        server_naive_unix: server
            .and_then(|s| jstr(s, "time_now"))
            .and_then(|t| naive_datetime_to_unix(&t)),
        server_timezone: server.and_then(|s| jstr(s, "timezone")),
    })
}

/// Outcome of parsing a categories answer, with name coverage so
/// the fetcher can tell "panel sent names" from "names missing,
/// groups will show as numeric ids" and retry / warn honestly
/// instead of silently degrading (the owner's 263 numeric groups).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryParse {
    pub groups: Vec<Group>,
    /// Groups whose display name is a real name, not the id.
    pub named_count: usize,
    /// Groups that fell back to showing their numeric id.
    pub unnamed_count: usize,
}

impl CategoryParse {
    pub fn has_names(&self) -> bool {
        self.named_count > 0
    }
    /// Worth one retry: nothing parsed, or every group is numeric.
    pub fn needs_retry(&self) -> bool {
        self.groups.is_empty() || self.named_count == 0
    }
}

fn category_name_of(row: &serde_json::Value) -> Option<String> {
    ["category_name", "name", "title", "category", "group_name"]
        .iter()
        .find_map(|k| jstr(row, k))
}

fn category_id_of(row: &serde_json::Value) -> Option<String> {
    ["category_id", "id", "cat_id"]
        .iter()
        .find_map(|k| jid(row, k))
}

/// `get_live_categories` → groups (counts filled later by
/// [`Playlist::refresh_groups`] once streams are known).
///
/// Shape variants seen from real panels, all handled: a bare array;
/// wrapped under `categories`/`data`/`js`/`result`; an object map
/// `{"7": "Sports", "8": {"category_name": "News"}}`;
/// `category_name: null` (falls back to other name keys, then the
/// id, counted in `unnamed_count`); numeric/string/float ids
/// canonicalized by [`jid`]; `parent_id` naming a known parent
/// prefixes the child (`Parent / Child`). Duplicate ids keep
/// first-seen order, with a later named row upgrading an earlier
/// unnamed one.
pub fn parse_xtream_categories_detailed(v: &serde_json::Value) -> CategoryParse {
    // Collect (id, name, parent_id) rows from every known shape.
    let mut rows: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    fn collect_array(
        rows: &mut Vec<(String, Option<String>, Option<String>)>,
        arr: &[serde_json::Value],
    ) {
        for row in arr {
            if let Some(id) = category_id_of(row) {
                rows.push((
                    id,
                    category_name_of(row),
                    jid(row, "parent_id").filter(|p| p != "0"),
                ));
            }
        }
    }
    fn collect_map(
        rows: &mut Vec<(String, Option<String>, Option<String>)>,
        map: &serde_json::Map<String, serde_json::Value>,
    ) {
        for (key, value) in map {
            // Only id -> name / id -> row entries are categories;
            // an error/account object must not become groups.
            let (name, parent) = match value {
                serde_json::Value::String(s) if !s.trim().is_empty() => {
                    (Some(s.trim().to_string()), None)
                }
                serde_json::Value::Object(_) => (
                    category_name_of(value),
                    jid(value, "parent_id").filter(|p| p != "0"),
                ),
                _ => continue,
            };
            if value.is_object()
                && name.is_none()
                && category_id_of(value).is_none()
                && !["category_name", "name", "title", "parent_id"]
                    .iter()
                    .any(|k| value.get(k).is_some())
            {
                continue;
            }
            if let Some(id) = value_to_id(&serde_json::Value::String(key.clone())) {
                rows.push((id, name, parent));
            }
        }
    }
    match v {
        serde_json::Value::Array(arr) => collect_array(&mut rows, arr),
        serde_json::Value::Object(map) => {
            let mut found = false;
            for key in ["categories", "data", "js", "result", "items"] {
                match map.get(key) {
                    Some(serde_json::Value::Array(arr)) => {
                        collect_array(&mut rows, arr);
                        found = true;
                        break;
                    }
                    Some(serde_json::Value::Object(inner)) => {
                        collect_map(&mut rows, inner);
                        found = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !found {
                collect_map(&mut rows, map);
            }
        }
        _ => {}
    }

    let mut groups: Vec<Group> = Vec::with_capacity(rows.len());
    let mut parents: Vec<Option<String>> = Vec::with_capacity(rows.len());
    let mut by_id: HashMap<String, usize> = HashMap::with_capacity(rows.len());
    for (id, name, parent) in rows {
        if let Some(&i) = by_id.get(&id) {
            // Upgrade an unnamed first sighting with a later name.
            if groups[i].name == groups[i].id {
                if let Some(name) = name {
                    groups[i].name = name;
                }
            }
            continue;
        }
        by_id.insert(id.clone(), groups.len());
        groups.push(Group {
            name: name.unwrap_or_else(|| id.clone()),
            id,
            channel_count: 0,
        });
        parents.push(parent);
    }
    // Parent prefix, once every name is known.
    let name_by_id: HashMap<String, String> = groups
        .iter()
        .filter(|g| g.name != g.id)
        .map(|g| (g.id.clone(), g.name.clone()))
        .collect();
    for (group, parent) in groups.iter_mut().zip(parents.iter()) {
        if group.name == group.id {
            continue;
        }
        if let Some(parent_name) = parent.as_ref().and_then(|p| name_by_id.get(p)) {
            if parent_name != &group.name && !group.name.starts_with(parent_name.as_str()) {
                group.name = format!("{parent_name} / {}", group.name);
            }
        }
    }
    let named_count = groups.iter().filter(|g| g.name != g.id).count();
    CategoryParse {
        unnamed_count: groups.len() - named_count,
        named_count,
        groups,
    }
}

pub fn parse_xtream_categories(v: &serde_json::Value) -> Vec<Group> {
    parse_xtream_categories_detailed(v).groups
}

/// Fill channel group names from categories wherever the channel
/// has none (or only its numeric id). O(channels + categories).
/// For categories that arrive after the streams; returns how many
/// channels gained a real name.
pub fn apply_category_names(channels: &mut [Channel], categories: &[Group]) -> usize {
    let by_id: HashMap<&str, &str> = categories
        .iter()
        .filter(|g| g.name != g.id)
        .map(|g| (g.id.as_str(), g.name.as_str()))
        .collect();
    let mut filled = 0;
    for channel in channels.iter_mut() {
        let needs = match (&channel.group, &channel.group_id) {
            (None, Some(_)) => true,
            (Some(name), Some(gid)) => name == gid,
            _ => false,
        };
        if needs {
            if let Some(name) = channel
                .group_id
                .as_deref()
                .and_then(|gid| by_id.get(gid))
            {
                channel.group = Some((*name).to_string());
                filled += 1;
            }
        }
    }
    filled
}

/// Normalized live-stream fields shared by the `Value` parser and
/// the typed-bytes parser, so both build identical channels.
struct StreamFields {
    stream_id: i64,
    name: Option<String>,
    category_id: Option<String>,
    category_name: Option<String>,
    logo: Option<String>,
    epg_id: Option<String>,
    number: Option<u32>,
    catchup_days: Option<u32>,
    /// `tv_archive` flag itself: catch-up is offered even when
    /// the panel does not declare a depth in days.
    has_archive: bool,
    direct_source: Option<String>,
}

fn channel_from_fields(
    fields: StreamFields,
    config: Option<&XtreamConfig>,
    ext: &str,
    name_by_id: &HashMap<&str, &str>,
) -> Channel {
    let group = fields
        .category_id
        .as_deref()
        .and_then(|gid| name_by_id.get(gid).map(|n| (*n).to_string()))
        .or(fields.category_name);
    let mut channel = Channel::new(
        format!("xtream:{}", fields.stream_id),
        fields
            .name
            .unwrap_or_else(|| format!("قناة {}", fields.stream_id)),
    );
    channel.group = group;
    channel.group_id = fields.category_id;
    channel.logo_url = fields.logo;
    channel.epg_id = fields.epg_id;
    channel.number = fields.number;
    channel.catchup_days = fields.catchup_days;
    if fields.has_archive || channel.catchup_days.is_some() {
        channel.catchup_type = Some("xtream".to_string());
    }
    if let Some(config) = config {
        channel.url = Some(match fields.direct_source {
            Some(direct) if direct.starts_with("http") => direct,
            _ => config.stream_url(fields.stream_id, ext),
        });
    }
    channel
}

fn category_name_map<'a>(categories: &'a [Group]) -> HashMap<&'a str, &'a str> {
    // O(categories) once, O(1) per channel. The old linear `find`
    // per channel was 20k x 263 on the owner's account. First
    // sighting wins, matching the old find semantics.
    let mut map: HashMap<&str, &str> = HashMap::with_capacity(categories.len());
    for g in categories {
        map.entry(g.id.as_str()).or_insert(g.name.as_str());
    }
    map
}

/// `get_live_streams` → channels. With `config`, each channel gets
/// its direct stream URL (or the panel's `direct_source` when set);
/// without, URLs stay `None` and only metadata is kept (safe to
/// cache). `categories` supplies group display names; a
/// `category_name` on the stream row itself is the fallback when
/// the categories answer failed.
pub fn parse_xtream_live_streams(
    v: &serde_json::Value,
    config: Option<&XtreamConfig>,
    ext: &str,
    categories: &[Group],
) -> Vec<Channel> {
    let rows: Vec<&serde_json::Value> = match jarray(v, &["streams", "data"]) {
        Some(arr) => arr.iter().collect(),
        None => match v.as_object() {
            // Object map of rows: {"101": {...}, ...}
            Some(map) => map
                .values()
                .filter(|row| ji64(row, "stream_id").is_some())
                .collect(),
            None => return Vec::new(),
        },
    };
    let name_by_id = category_name_map(categories);
    let mut channels = Vec::with_capacity(rows.len().min(MAX_CHANNELS));
    for row in rows.into_iter().take(MAX_CHANNELS) {
        let Some(stream_id) = ji64(row, "stream_id") else {
            continue;
        };
        channels.push(channel_from_fields(
            StreamFields {
                stream_id,
                name: jstr(row, "name"),
                category_id: jid(row, "category_id"),
                category_name: jstr(row, "category_name")
                    .or_else(|| jstr(row, "group_name")),
                logo: jstr(row, "stream_icon"),
                epg_id: jstr(row, "epg_channel_id"),
                number: ju32(row, "num"),
                catchup_days: if jbool(row, "tv_archive") {
                    ju32(row, "tv_archive_duration").filter(|&d| d > 0)
                } else {
                    None
                },
                has_archive: jbool(row, "tv_archive"),
                direct_source: jstr(row, "direct_source"),
            },
            config,
            ext,
            &name_by_id,
        ));
    }
    channels
}

/// Typed live-stream row for [`parse_xtream_live_streams_bytes`].
/// Fields stay `Value` individually (panels mix types freely) but
/// unknown fields — the bulk of each row on big panels — are
/// skipped by serde without allocating, and no whole-document
/// `Value` tree ever coexists with the channel vec. That tree was
/// the peak-memory moment of a 20k-channel fetch.
#[derive(Deserialize)]
struct LiveStreamRow {
    #[serde(default)]
    stream_id: Option<serde_json::Value>,
    #[serde(default)]
    name: Option<serde_json::Value>,
    #[serde(default)]
    stream_icon: Option<serde_json::Value>,
    #[serde(default)]
    epg_channel_id: Option<serde_json::Value>,
    #[serde(default)]
    category_id: Option<serde_json::Value>,
    #[serde(default)]
    category_name: Option<serde_json::Value>,
    #[serde(default)]
    num: Option<serde_json::Value>,
    #[serde(default)]
    tv_archive: Option<serde_json::Value>,
    #[serde(default)]
    tv_archive_duration: Option<serde_json::Value>,
    #[serde(default)]
    direct_source: Option<serde_json::Value>,
}

fn value_string(v: Option<serde_json::Value>) -> Option<String> {
    match v? {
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

fn value_i64(v: &Option<serde_json::Value>) -> Option<i64> {
    match v.as_ref()? {
        serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_bool(v: &Option<serde_json::Value>) -> bool {
    match v.as_ref() {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(serde_json::Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        }
        _ => false,
    }
}

/// Streaming-ish `get_live_streams` parse straight from response
/// bytes: typed rows, unknown fields skipped, no `Value` tree.
/// `None` when the body is not a JSON array / known wrapper, so
/// the caller can fall back to [`parse_xtream_live_streams`] on a
/// `Value` (exotic panel shapes) instead of failing the fetch.
pub fn parse_xtream_live_streams_bytes(
    bytes: &[u8],
    config: Option<&XtreamConfig>,
    ext: &str,
    categories: &[Group],
) -> Option<Vec<Channel>> {
    #[derive(Deserialize)]
    struct Wrapper {
        #[serde(default)]
        streams: Option<Vec<LiveStreamRow>>,
        #[serde(default)]
        data: Option<Vec<LiveStreamRow>>,
        #[serde(default)]
        js: Option<Vec<LiveStreamRow>>,
    }
    let rows: Vec<LiveStreamRow> = match serde_json::from_slice::<Vec<LiveStreamRow>>(bytes) {
        Ok(rows) => rows,
        Err(_) => {
            let wrapper: Wrapper = serde_json::from_slice(bytes).ok()?;
            wrapper.streams.or(wrapper.data).or(wrapper.js)?
        }
    };
    let name_by_id = category_name_map(categories);
    let mut channels = Vec::with_capacity(rows.len().min(MAX_CHANNELS));
    for row in rows.into_iter().take(MAX_CHANNELS) {
        let Some(stream_id) = value_i64(&row.stream_id) else {
            continue;
        };
        let has_archive = value_bool(&row.tv_archive);
        let catchup_days = if has_archive {
            value_i64(&row.tv_archive_duration)
                .and_then(|d| u32::try_from(d).ok())
                .filter(|&d| d > 0)
        } else {
            None
        };
        channels.push(channel_from_fields(
            StreamFields {
                stream_id,
                name: value_string(row.name),
                category_id: row.category_id.as_ref().and_then(value_to_id),
                category_name: value_string(row.category_name),
                logo: value_string(row.stream_icon),
                epg_id: value_string(row.epg_channel_id),
                number: value_i64(&row.num).and_then(|n| u32::try_from(n).ok()),
                catchup_days,
                has_archive,
                direct_source: value_string(row.direct_source),
            },
            config,
            ext,
            &name_by_id,
        ));
    }
    Some(channels)
}

/// Assemble a playlist from already-parsed Xtream categories +
/// channels, preserving provider category order. One
/// `refresh_groups` pass, not two.
pub fn xtream_playlist_from_channels(
    id: &str,
    name: &str,
    config: &XtreamConfig,
    categories: Vec<Group>,
    channels: Vec<Channel>,
) -> Playlist {
    let mut playlist = Playlist {
        id: id.to_string(),
        name: name.to_string(),
        kind: PlaylistKind::Xtream,
        channels,
        groups: categories,
        epg_url: Some(config.xmltv_url()),
        epg_urls: vec![config.xmltv_url()],
        fetched_at_unix: 0,
    };
    playlist.refresh_groups();
    playlist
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
    xtream_playlist_from_channels(id, name, config, categories, channels)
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
    /// The provider keeps an archive recording of this programme
    /// (Xtream `has_archive`, Stalker `tv_archive`). Past
    /// programmes without it are guide history only.
    #[serde(default)]
    pub has_archive: bool,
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
                has_archive: jbool(row, "has_archive"),
            })
        })
        .collect();
    programs.sort_by_key(|p| p.start_unix);
    programs
}

/// `get_simple_data_table` → programmes including the past week,
/// each flagged with `has_archive` when the panel recorded it.
/// Same base64 title/description convention as short EPG; rows
/// are sorted, deduped and capped so a broken panel cannot flood
/// the guide panel. This is the Xtream catch-up guide source.
pub fn parse_xtream_simple_epg(v: &serde_json::Value, channel_id: &str) -> Vec<EpgProgram> {
    let mut programs = parse_xtream_short_epg(v, channel_id);
    programs.dedup_by(|a, b| {
        a.start_unix == b.start_unix && a.end_unix == b.end_unix && a.title == b.title
    });
    // Keep the most recent slice when capped: drop oldest past
    // first, never the upcoming tail.
    const CAP: usize = 512;
    if programs.len() > CAP {
        programs.drain(..programs.len() - CAP);
    }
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
    // Byte scan, no Vec<char>: this runs per programme on guides
    // with hundreds of thousands of entries. Slices land on ASCII
    // delimiters, so UTF-8 values stay intact.
    let bytes = tag_body.as_bytes();
    let mut attrs = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = &tag_body[key_start..i];
        i += 1;
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            break;
        }
        let quote = bytes[i];
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let value = &tag_body[value_start..i];
        if i < bytes.len() {
            i += 1;
        }
        attrs.push((key.to_ascii_lowercase(), xml_unescape(value)));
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

/// Hard ceiling on retained programmes. A 20k-channel panel's
/// full guide can carry millions; now/next needs a window, not
/// the archive. Excess programmes are dropped, earliest kept.
pub const MAX_EPG_PROGRAMMES: usize = 250_000;

/// Rolling EPG window (skill ref 07): keep [now-6h, now+48h].
/// Now/next and a two-day grid need no more; a wider window only
/// multiplies programmes on a 20k-channel panel.
pub const EPG_WINDOW_PAST_SECS: i64 = 6 * 3600;
pub const EPG_WINDOW_FUTURE_SECS: i64 = 48 * 3600;

/// Parse an XMLTV guide (hand-rolled: no XML crate is a direct
/// dependency). Tolerant of attribute order, CDATA, entities,
/// multi-language titles (Arabic preferred) and zone offsets.
/// Programmes with unparseable times are skipped, not guessed.
pub fn parse_xmltv(text: &str) -> XmltvGuide {
    parse_xmltv_inner(text, None, MAX_CHANNELS * 5)
}

/// [`parse_xmltv`] pruned to the rolling [now-6h, now+48h] window
/// *during* the parse:
/// out-of-window programmes are skipped before their title/desc
/// are ever allocated, and retention is capped at
/// [`MAX_EPG_PROGRAMMES`]. This is the fetch path for big panels.
pub fn parse_xmltv_pruned(text: &str, now_unix: i64) -> XmltvGuide {
    parse_xmltv_inner(
        text,
        Some((now_unix - EPG_WINDOW_PAST_SECS, now_unix + EPG_WINDOW_FUTURE_SECS)),
        MAX_EPG_PROGRAMMES,
    )
}

fn parse_xmltv_inner(text: &str, window: Option<(i64, i64)>, cap: usize) -> XmltvGuide {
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
        if guide.programmes.len() >= cap {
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
        // Prune before allocating title/description.
        if let Some((from, until)) = window {
            if end <= from || start >= until {
                continue;
            }
        }
        guide.programmes.push(EpgProgram {
            channel_id: channel_id.to_string(),
            title: pick_localized(xml_child_text(body, "title")).unwrap_or_default(),
            description: pick_localized(xml_child_text(body, "desc")),
            start_unix: start,
            end_unix: end,
            // XMLTV carries no archive flag; catch-up availability
            // comes from the channel's advertised depth instead.
            has_archive: false,
        });
    }
    guide
}


// ------------------------------------------------------------- gunzip
//
// Minimal RFC 1951/1952 inflate for `.gz` XMLTV file bodies.
// flate2 is already in Cargo.lock (via ureq) but is not a direct
// dependency, and this module stays dependency-light; a guide is
// the only consumer. Output is hard-capped by the caller, so a
// zip-bomb guide cannot OOM the tablet. `None` on any corruption.

struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    bit_buf: u32,
    bit_len: u32,
}

impl<'a> BitReader<'a> {
    fn bits(&mut self, need: u32) -> Option<u32> {
        while self.bit_len < need {
            self.bit_buf |= (*self.bytes.get(self.pos)? as u32) << self.bit_len;
            self.pos += 1;
            self.bit_len += 8;
        }
        let value = self.bit_buf & ((1u32 << need) - 1);
        self.bit_buf >>= need;
        self.bit_len -= need;
        Some(value)
    }
    fn align_byte(&mut self) {
        let drop = self.bit_len % 8;
        self.bit_buf >>= drop;
        self.bit_len -= drop;
    }
}

/// Canonical Huffman decoder (puff-style counts + symbols).
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Option<Huffman> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if len > 15 {
                return None;
            }
            counts[len as usize] += 1;
        }
        if counts[0] as usize == lengths.len() {
            return None; // no codes at all
        }
        // Over-subscribed / incomplete check (single-code tables
        // are legal in DEFLATE, e.g. one distance code).
        let mut left: i32 = 1;
        for len in 1..16 {
            left <<= 1;
            left -= counts[len] as i32;
            if left < 0 {
                return None;
            }
        }
        let mut offsets = [0u16; 16];
        for len in 1..15 {
            offsets[len + 1] = offsets[len] + counts[len];
        }
        let mut symbols = vec![0u16; lengths.len() - counts[0] as usize];
        for (symbol, &len) in lengths.iter().enumerate() {
            if len != 0 {
                symbols[offsets[len as usize] as usize] = symbol as u16;
                offsets[len as usize] += 1;
            }
        }
        Some(Huffman { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader) -> Option<u16> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..16 {
            code |= reader.bits(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return self.symbols.get((index + (code - first)) as usize).copied();
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

const LENGTH_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
    131, 163, 195, 227, 258,
];
const LENGTH_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn inflate_block(
    reader: &mut BitReader,
    lit: &Huffman,
    dist: &Huffman,
    out: &mut Vec<u8>,
    cap: usize,
) -> Option<()> {
    loop {
        let symbol = lit.decode(reader)?;
        match symbol {
            0..=255 => {
                if out.len() >= cap {
                    return None;
                }
                out.push(symbol as u8);
            }
            256 => return Some(()),
            257..=285 => {
                let i = (symbol - 257) as usize;
                let length = LENGTH_BASE[i] + reader.bits(LENGTH_EXTRA[i])? as usize;
                let dist_symbol = dist.decode(reader)? as usize;
                if dist_symbol >= 30 {
                    return None;
                }
                let distance =
                    DIST_BASE[dist_symbol] + reader.bits(DIST_EXTRA[dist_symbol])? as usize;
                if distance > out.len() || out.len() + length > cap {
                    return None;
                }
                let start = out.len() - distance;
                for j in 0..length {
                    let byte = out[start + j];
                    out.push(byte);
                }
            }
            _ => return None,
        }
    }
}

/// Decompress a gzip member, refusing output over `cap` bytes.
/// Trailing members/garbage after the first member are ignored;
/// the CRC is not verified (the XMLTV parser tolerates damage,
/// and a bad guide degrades to empty, never to a crash).
pub fn gunzip_capped(bytes: &[u8], cap: usize) -> Option<Vec<u8>> {
    if bytes.len() < 18 || bytes[0] != 0x1f || bytes[1] != 0x8b || bytes[2] != 8 {
        return None;
    }
    let flags = bytes[3];
    let mut pos = 10;
    if flags & 0x04 != 0 {
        // FEXTRA
        let xlen = u16::from_le_bytes([*bytes.get(pos)?, *bytes.get(pos + 1)?]) as usize;
        pos += 2 + xlen;
    }
    for flag in [0x08u8, 0x10] {
        // FNAME, FCOMMENT: zero-terminated
        if flags & flag != 0 {
            while *bytes.get(pos)? != 0 {
                pos += 1;
            }
            pos += 1;
        }
    }
    if flags & 0x02 != 0 {
        pos += 2; // FHCRC
    }
    if pos >= bytes.len() {
        return None;
    }
    let mut reader = BitReader {
        bytes: &bytes[pos..],
        pos: 0,
        bit_buf: 0,
        bit_len: 0,
    };
    let mut out: Vec<u8> = Vec::new();
    loop {
        let is_final = reader.bits(1)?;
        let block_type = reader.bits(2)?;
        match block_type {
            0 => {
                reader.align_byte();
                // Stored: LEN/NLEN then raw bytes. The bit buffer
                // may hold whole bytes; drain it first.
                let mut raw: Vec<u8> = Vec::new();
                while reader.bit_len >= 8 {
                    raw.push((reader.bit_buf & 0xff) as u8);
                    reader.bit_buf >>= 8;
                    reader.bit_len -= 8;
                }
                raw.extend_from_slice(&reader.bytes[reader.pos..]);
                if raw.len() < 4 {
                    return None;
                }
                let len = u16::from_le_bytes([raw[0], raw[1]]) as usize;
                let nlen = u16::from_le_bytes([raw[2], raw[3]]);
                if len != (!nlen) as usize || raw.len() < 4 + len || out.len() + len > cap {
                    return None;
                }
                out.extend_from_slice(&raw[4..4 + len]);
                // Rebuild the reader past the stored block:
                // `buffered` of the consumed bytes came from the
                // bit buffer, the rest from the byte stream; any
                // buffered surplus goes back into the bit buffer.
                let consumed = 4 + len;
                let buffered = raw.len() - (reader.bytes.len() - reader.pos);
                if consumed >= buffered {
                    reader.pos += consumed - buffered;
                    reader.bit_buf = 0;
                    reader.bit_len = 0;
                } else {
                    reader.bit_buf = 0;
                    reader.bit_len = 0;
                    for &byte in raw[consumed..buffered].iter().rev() {
                        reader.bit_buf = (reader.bit_buf << 8) | byte as u32;
                        reader.bit_len += 8;
                    }
                }
            }
            1 => {
                let mut lit_lengths = [8u8; 288];
                lit_lengths[144..256].fill(9);
                lit_lengths[256..280].fill(7);
                let lit = Huffman::new(&lit_lengths)?;
                let dist = Huffman::new(&[5u8; 30])?;
                inflate_block(&mut reader, &lit, &dist, &mut out, cap)?;
            }
            2 => {
                let hlit = reader.bits(5)? as usize + 257;
                let hdist = reader.bits(5)? as usize + 1;
                let hclen = reader.bits(4)? as usize + 4;
                const ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut code_lengths = [0u8; 19];
                for &slot in ORDER.iter().take(hclen) {
                    code_lengths[slot] = reader.bits(3)? as u8;
                }
                let code_huffman = Huffman::new(&code_lengths)?;
                let total = hlit + hdist;
                let mut lengths = vec![0u8; total];
                let mut i = 0;
                while i < total {
                    let symbol = code_huffman.decode(&mut reader)?;
                    match symbol {
                        0..=15 => {
                            lengths[i] = symbol as u8;
                            i += 1;
                        }
                        16 => {
                            if i == 0 {
                                return None;
                            }
                            let repeat = 3 + reader.bits(2)? as usize;
                            let prev = lengths[i - 1];
                            for _ in 0..repeat {
                                if i >= total {
                                    return None;
                                }
                                lengths[i] = prev;
                                i += 1;
                            }
                        }
                        17 => {
                            let repeat = 3 + reader.bits(3)? as usize;
                            i = i.checked_add(repeat).filter(|&n| n <= total)?;
                        }
                        18 => {
                            let repeat = 11 + reader.bits(7)? as usize;
                            i = i.checked_add(repeat).filter(|&n| n <= total)?;
                        }
                        _ => return None,
                    }
                }
                if lengths[256] == 0 {
                    return None; // end-of-block code must exist
                }
                let lit = Huffman::new(&lengths[..hlit])?;
                let dist = Huffman::new(&lengths[hlit..])?;
                inflate_block(&mut reader, &lit, &dist, &mut out, cap)?;
            }
            _ => return None,
        }
        if is_final == 1 {
            break;
        }
    }
    Some(out)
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
    /// `portal_url` may be a bare host (scheme optional), a path,
    /// or a full endpoint (kept as-is — portals differ:
    /// `/portal.php`, `/stalker_portal/server/load.php`, `/c`).
    /// Without an endpoint, `/portal.php` is appended. `mac` may
    /// be empty when the paste itself carries one.
    pub fn new(portal_url: &str, mac: &str) -> IptvResult<Self> {
        // Smart paste: scheme-less portal, full endpoint
        // (`/portal.php`, `/stalker_portal/server/load.php`, `/c`),
        // and a MAC carried in the paste (`?mac=…` or anywhere in
        // the text) when the explicit argument is empty. An
        // explicit non-empty MAC must itself be valid.
        let parsed = parse_pasted_source(portal_url).ok_or(IptvError::InvalidUrl)?;
        if parsed.is_m3u_file()
            || (parsed.kind == PlaylistKind::Xtream && parsed.endpoint.is_some())
        {
            return Err(IptvError::InvalidUrl);
        }
        let mac = if mac.trim().is_empty() {
            match parsed.mac {
                Some(mac) => mac,
                None => return Err(IptvError::InvalidMac),
            }
        } else {
            normalize_mac(mac)?
        };
        let portal = parsed.url.unwrap_or_else(|| parsed.base_url.clone());
        let portal_url = if portal.to_ascii_lowercase().ends_with(".php")
            || portal.trim_end_matches('/').ends_with("/c")
        {
            portal.trim_end_matches('/').to_string()
        } else if portal.trim_end_matches('/').ends_with("stalker_portal") {
            format!("{}/server/load.php", portal.trim_end_matches('/'))
        } else {
            format!("{}/portal.php", portal.trim_end_matches('/'))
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

    /// Whole-portal guide: `type=itv&action=get_epg_info` for the
    /// next `period_hours`. Big answer — the caller caps bytes and
    /// prunes to the rolling window before retaining anything.
    pub fn epg_info_request(
        &self,
        session: &StalkerSession,
        period_hours: u32,
    ) -> StalkerRequest {
        self.request(
            &[
                ("type", "itv"),
                ("action", "get_epg_info"),
                ("period", &period_hours.clamp(1, 24 * 7).to_string()),
                ("JsHttpRequest", "1-xml"),
            ],
            Some(&session.token),
        )
    }

    /// One channel's guide: `type=itv&action=get_short_epg`
    /// (`size` programmes around now, past ones included on
    /// archive portals). The per-channel catch-up guide source.
    pub fn short_epg_request(
        &self,
        session: &StalkerSession,
        channel_id: &str,
        size: u32,
    ) -> StalkerRequest {
        self.request(
            &[
                ("type", "itv"),
                ("action", "get_short_epg"),
                ("ch_id", channel_id),
                ("size", &size.clamp(1, 200).to_string()),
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
    let mut groups: Vec<Group> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut push = |groups: &mut Vec<Group>, id: String, name: Option<String>| {
        if id == "*" {
            return; // the "all channels" pseudo-genre is a filter
        }
        if let Some(&i) = seen.get(&id) {
            if groups[i].name == groups[i].id {
                if let Some(name) = name {
                    groups[i].name = name;
                }
            }
            return;
        }
        seen.insert(id.clone(), groups.len());
        groups.push(Group {
            name: name.unwrap_or_else(|| id.clone()),
            id,
            channel_count: 0,
        });
    };
    match jarray(v, &["data"]) {
        Some(rows) => {
            for row in rows {
                if let Some(id) = jid(row, "id") {
                    push(
                        &mut groups,
                        id,
                        jstr(row, "title")
                            .or_else(|| jstr(row, "name"))
                            .or_else(|| jstr(row, "genre_name")),
                    );
                }
            }
        }
        None => {
            // Object map shape: {"3": "Sports", "4": {"title": …}}
            let map = v
                .get("js")
                .and_then(|js| js.as_object())
                .or_else(|| v.as_object());
            if let Some(map) = map {
                for (key, value) in map {
                    let name = match value {
                        serde_json::Value::String(s) if !s.trim().is_empty() => {
                            Some(s.trim().to_string())
                        }
                        serde_json::Value::Object(_) => jstr(value, "title")
                            .or_else(|| jstr(value, "name")),
                        _ => continue,
                    };
                    if let Some(id) =
                        value_to_id(&serde_json::Value::String(key.clone()))
                    {
                        push(&mut groups, id, name);
                    }
                }
            }
        }
    }
    groups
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
    let name_by_id = category_name_map(genres);
    let mut channels = Vec::with_capacity(rows.len().min(MAX_CHANNELS));
    for row in rows.iter().take(MAX_CHANNELS) {
        let Some(id) = jid(row, "id") else {
            continue;
        };
        let name = jstr(row, "name").unwrap_or_else(|| format!("قناة {id}"));
        let group_id = jid(row, "tv_genre_id").filter(|g| g != "*");
        let group = group_id
            .as_deref()
            .and_then(|gid| name_by_id.get(gid).map(|n| (*n).to_string()))
            .or_else(|| jstr(row, "genre_name").or_else(|| jstr(row, "tv_genre_name")));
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
        if jbool(row, "enable_tv_archive") || channel.catchup_days.is_some() {
            // Offered even when the portal declares no depth.
            channel.catchup_type = Some("stalker".to_string());
        }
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

/// One Stalker EPG row → programme. Portals mix unix timestamps,
/// zone-less `YYYY-MM-DD HH:MM:SS` strings and several title/desc
/// key spellings; unparseable times skip the row, never guess.
fn stalker_programme(row: &serde_json::Value, fallback_channel: &str) -> Option<EpgProgram> {
    let time_of = |ts_key: &str, str_key: &str| -> Option<i64> {
        ji64(row, ts_key)
            .filter(|&t| t > 0)
            .or_else(|| jstr(row, str_key).and_then(|s| {
                s.trim()
                    .parse::<i64>()
                    .ok()
                    .filter(|&t| t > 0)
                    .or_else(|| naive_datetime_to_unix(&s))
            }))
    };
    let start = time_of("start_timestamp", "start")?;
    let end = time_of("stop_timestamp", "end")
        .or_else(|| time_of("end_timestamp", "stop"))?;
    if end <= start {
        return None;
    }
    Some(EpgProgram {
        channel_id: jid(row, "ch_id")
            .or_else(|| jid(row, "channel_id"))
            .unwrap_or_else(|| fallback_channel.to_string()),
        title: jstr(row, "name")
            .or_else(|| jstr(row, "title"))
            .unwrap_or_default(),
        description: jstr(row, "descr")
            .or_else(|| jstr(row, "description"))
            .filter(|d| !d.is_empty()),
        start_unix: start,
        end_unix: end,
        has_archive: jbool(row, "tv_archive") || jbool(row, "has_archive"),
    })
}

/// `get_short_epg` answer (`js.data[]` / `js[]`) for one channel,
/// sorted by start.
pub fn parse_stalker_short_epg(v: &serde_json::Value, channel_id: &str) -> Vec<EpgProgram> {
    let Some(rows) = jarray(v, &["data"]) else {
        return Vec::new();
    };
    let mut programs: Vec<EpgProgram> = rows
        .iter()
        .filter_map(|row| stalker_programme(row, channel_id))
        .collect();
    programs.sort_by_key(|p| p.start_unix);
    programs
}

/// `get_epg_info` answer: `js.data` is usually a map of channel
/// id → programme rows (a flat array also occurs). Retention is
/// capped at [`MAX_EPG_PROGRAMMES`] during the parse — the caller
/// byte-caps the download and prunes to the rolling window, so a
/// huge portal guide never lands whole in memory twice.
pub fn parse_stalker_epg_info(v: &serde_json::Value) -> Vec<EpgProgram> {
    let mut programs: Vec<EpgProgram> = Vec::new();
    let js = v.get("js").unwrap_or(v);
    match js.get("data") {
        Some(serde_json::Value::Object(map)) => {
            for (channel_id, rows) in map {
                let Some(rows) = rows.as_array() else { continue };
                for row in rows {
                    if programs.len() >= MAX_EPG_PROGRAMMES {
                        return programs;
                    }
                    if let Some(p) = stalker_programme(row, channel_id) {
                        programs.push(p);
                    }
                }
            }
        }
        _ => {
            if let Some(rows) = jarray(v, &["data"]) {
                for row in rows.iter().take(MAX_EPG_PROGRAMMES) {
                    if let Some(p) = stalker_programme(row, "") {
                        if !p.channel_id.is_empty() {
                            programs.push(p);
                        }
                    }
                }
            }
        }
    }
    programs
}

// ------------------------------------------------------------- catch-up
//
// Archive URL construction for the schemes providers declare.
// Ideas follow the conventions Tuvora (GPL-3.0) documents for
// M3U/Xtream catch-up; the implementation here is EMBER's own.

/// Substitute catch-up template placeholders: `{utc}`/`{start}`
/// (programme start, unix), `{end}`, `{duration}` (seconds),
/// `{utcend}`, `{lutc}`/`{now}` (request time). Unknown
/// placeholders are left untouched rather than guessed.
fn fill_catchup_template(template: &str, start: i64, end: i64, now: i64) -> String {
    template
        .replace("{utcend}", &end.to_string())
        .replace("{utc}", &start.to_string())
        .replace("{start}", &start.to_string())
        .replace("{end}", &end.to_string())
        .replace("{duration}", &(end - start).max(0).to_string())
        .replace("{lutc}", &now.to_string())
        .replace("{now}", &now.to_string())
}

/// Flussonic archive form of a live URL:
/// `…/index.m3u8` → `…/archive-{start}-{duration}.m3u8`
/// (query string preserved). Also used on a fresh Stalker
/// `create_link` URL, whose portals are usually Flussonic-backed.
pub fn flussonic_archive_url(live_url: &str, start: i64, end: i64) -> Option<String> {
    let (base, query) = match live_url.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (live_url, None),
    };
    let duration = (end - start).max(1);
    let archived = if let Some(stripped) = base.strip_suffix("index.m3u8") {
        format!("{stripped}archive-{start}-{duration}.m3u8")
    } else if let Some(stripped) = base.strip_suffix(".m3u8") {
        format!("{stripped}-archive-{start}-{duration}.m3u8")
    } else {
        return None;
    };
    Some(match query {
        Some(q) if !q.is_empty() => format!("{archived}?{q}"),
        _ => archived,
    })
}

/// Xtream-style timeshift derived from a live URL path
/// (`…/live/{user}/{pass}/{id}.{ext}` →
/// `…/timeshift/{user}/{pass}/{minutes}/{stamp}/{id}.{ext}`),
/// for M3U entries that declare `catchup-type="xc"`. The stamp is
/// UTC here; account playlists use [`XtreamConfig::timeshift_urls`]
/// with the panel offset instead.
fn xc_archive_url(live_url: &str, start: i64, end: i64) -> Option<String> {
    let (scheme, rest) = live_url.split_once("://")?;
    let (authority, path) = rest.split_once('/')?;
    let path = path.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // …/live/{user}/{pass}/{id}.{ext} — user/pass/id are the last
    // three segments after the literal `live`.
    let live_at = segments.iter().rposition(|s| *s == "live")?;
    let tail = &segments[live_at + 1..];
    if tail.len() != 3 {
        return None;
    }
    let prefix = if live_at == 0 {
        String::new()
    } else {
        format!("/{}", segments[..live_at].join("/"))
    };
    let minutes = ((end - start).max(60) + 59) / 60;
    Some(format!(
        "{scheme}://{authority}{prefix}/timeshift/{}/{}/{minutes}/{}/{}",
        tail[0],
        tail[1],
        format_timeshift_stamp(start),
        tail[2]
    ))
}

/// Archive URL for one past programme on an M3U channel, by its
/// declared scheme:
///
/// * `default` (or a bare `catchup-source` template): the
///   template with `{utc}`/`{start}`/`{end}`/`{duration}` filled;
///   without a template, `?utc={start}&lutc={now}` appended.
/// * `append`: the filled source appended to the live URL.
/// * `shift`: `?utc={start}&lutc={now}` on the live URL.
/// * `flussonic`: [`flussonic_archive_url`] (or the template).
/// * `xc`: Xtream timeshift derived from the live URL path.
///
/// `None` when the channel declares no catch-up at all or the
/// programme is not in the past — never an invented URL.
pub fn m3u_catchup_url(
    channel: &Channel,
    start_unix: i64,
    end_unix: i64,
    now_unix: i64,
) -> Option<String> {
    if end_unix <= start_unix || start_unix >= now_unix {
        return None;
    }
    let live = channel.url.as_deref().filter(|u| !u.is_empty());
    let source = channel
        .catchup_source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let kind = channel
        .catchup_type
        .as_deref()
        .unwrap_or(if source.is_some() { "default" } else { "" })
        .to_ascii_lowercase();
    if kind.is_empty() && channel.catchup_days.is_none() {
        return None;
    }
    let shift_url = |live: &str| {
        let sep = if live.contains('?') { '&' } else { '?' };
        format!("{live}{sep}utc={start_unix}&lutc={now_unix}")
    };
    match kind.as_str() {
        "append" => {
            let live = live?;
            match source {
                Some(template) => Some(format!(
                    "{live}{}",
                    fill_catchup_template(template, start_unix, end_unix, now_unix)
                )),
                None => Some(shift_url(live)),
            }
        }
        "shift" => live.map(shift_url),
        "flussonic" => match source {
            Some(template) => Some(fill_catchup_template(
                template,
                start_unix,
                end_unix,
                now_unix,
            )),
            None => live.and_then(|u| flussonic_archive_url(u, start_unix, end_unix)),
        },
        "xc" => live.and_then(|u| xc_archive_url(u, start_unix, end_unix)),
        // "default" and anything unrecognised with a template:
        // fill it; without one, the shift query is the de-facto
        // default panels honour.
        _ => match source {
            Some(template) => Some(fill_catchup_template(
                template,
                start_unix,
                end_unix,
                now_unix,
            )),
            None => live.map(shift_url),
        },
    }
}

/// Channel list ordering chosen by the owner. `Provider` keeps
/// playlist order (the default); the other two are stable sorts
/// over the already-filtered index list, so pagination windows
/// and the filter cache stay index-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelSort {
    #[default]
    Provider,
    Number,
    Name,
}

impl ChannelSort {
    pub fn from_key(key: &str) -> Self {
        match key {
            "number" => ChannelSort::Number,
            "name" => ChannelSort::Name,
            _ => ChannelSort::Provider,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            ChannelSort::Provider => "provider",
            ChannelSort::Number => "number",
            ChannelSort::Name => "name",
        }
    }
    pub fn next(self) -> Self {
        match self {
            ChannelSort::Provider => ChannelSort::Number,
            ChannelSort::Number => ChannelSort::Name,
            ChannelSort::Name => ChannelSort::Provider,
        }
    }
}

/// Stable-sort filtered channel indices in place. Name keys are
/// normalized once per index (not per comparison).
pub fn sort_channel_indices(channels: &[Channel], indices: &mut [usize], sort: ChannelSort) {
    match sort {
        ChannelSort::Provider => {}
        ChannelSort::Number => {
            indices.sort_by_key(|&i| {
                channels
                    .get(i)
                    .and_then(|c| c.number)
                    .unwrap_or(u32::MAX)
            });
        }
        ChannelSort::Name => {
            let mut keyed: Vec<(String, usize)> = indices
                .iter()
                .map(|&i| {
                    (
                        channels
                            .get(i)
                            .map(|c| normalize_search(&c.name))
                            .unwrap_or_default(),
                        i,
                    )
                })
                .collect();
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
            for (slot, (_, i)) in indices.iter_mut().zip(keyed) {
                *slot = i;
            }
        }
    }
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

// ------------------------------------------------------------- VOD / series
//
// Movies + series from the same Xtream account / Stalker portal
// as live TV, as their own sections. EMBER's own parsers and
// design; the reading conventions (actions, fields, create_link
// exchange) are the providers' documented shapes. Playable URLs
// and Stalker cmds are secrets: `#[serde(skip)]`, masked Debug,
// never persisted — a saved VOD snapshot is metadata only and
// URLs are rebuilt / re-minted at play time.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VodKind {
    Movie,
    Series,
}

impl VodKind {
    pub fn arabic(self) -> &'static str {
        match self {
            VodKind::Movie => "الأفلام",
            VodKind::Series => "المسلسلات",
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            VodKind::Movie => "movie",
            VodKind::Series => "series",
        }
    }
}

/// One movie or series in a VOD section.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct VodItem {
    /// `xtream-vod:<id>` / `xtream-series:<id>` /
    /// `stalker-vod:<id>` / `stalker-series:<id>`.
    pub id: String,
    pub kind: VodKind,
    pub name: String,
    pub group: Option<String>,
    pub group_id: Option<String>,
    pub poster_url: Option<String>,
    pub rating: Option<String>,
    pub year: Option<String>,
    pub plot: Option<String>,
    /// Container extension the panel declares (`mp4`, `mkv`, …).
    pub container_ext: Option<String>,
    /// Direct playable URL (movies). Secret: never serialized.
    #[serde(skip)]
    pub url: Option<String>,
    /// Stalker cmd exchanged via `create_link` at play time.
    #[serde(skip)]
    pub resolve_cmd: Option<String>,
    /// Stalker `is_series` rows carry episodes behind the item.
    #[serde(default)]
    pub is_series: bool,
}

impl VodItem {
    pub fn new(id: impl Into<String>, kind: VodKind, name: impl Into<String>) -> Self {
        VodItem {
            id: id.into(),
            kind,
            name: name.into(),
            group: None,
            group_id: None,
            poster_url: None,
            rating: None,
            year: None,
            plot: None,
            container_ext: None,
            url: None,
            resolve_cmd: None,
            is_series: kind == VodKind::Series,
        }
    }
    /// Provider numeric id (`xtream-vod:123` -> `123`).
    pub fn provider_id(&self) -> Option<&str> {
        self.id.rsplit(':').next().filter(|s| !s.is_empty())
    }
    pub fn subtitle(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(year) = &self.year {
            parts.push(year.clone());
        }
        if let Some(rating) = &self.rating {
            parts.push(format!("★ {rating}"));
        }
        if let Some(group) = &self.group {
            parts.push(group.clone());
        }
        parts.join(" • ")
    }
}

impl fmt::Debug for VodItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VodItem")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("name", &self.name)
            .field("group", &self.group)
            .field("poster_url", &self.poster_url.as_deref().map(redact_url_host))
            .field("url", &self.url.as_deref().map(redact_url_host))
            .field("resolve_cmd", &self.resolve_cmd.as_ref().map(|_| mask("")))
            .finish()
    }
}

/// One episode of a series (Xtream `get_series_info` /
/// Stalker ordered-list behind a series item).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Episode {
    pub id: String,
    pub title: String,
    pub season: u32,
    pub number: u32,
    pub plot: Option<String>,
    pub duration_label: Option<String>,
    pub container_ext: Option<String>,
    #[serde(skip)]
    pub url: Option<String>,
    #[serde(skip)]
    pub resolve_cmd: Option<String>,
    /// Stalker create_link `series` parameter (episode number
    /// the portal expects), when it differs from `number`.
    #[serde(skip)]
    pub series_param: Option<String>,
}

impl Episode {
    pub fn label(&self) -> String {
        if self.title.trim().is_empty() {
            format!("الموسم {} • الحلقة {}", self.season, self.number)
        } else {
            format!(
                "الموسم {} • الحلقة {} — {}",
                self.season, self.number, self.title
            )
        }
    }
}

impl fmt::Debug for Episode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Episode")
            .field("id", &self.id)
            .field("season", &self.season)
            .field("number", &self.number)
            .field("url", &self.url.as_deref().map(redact_url_host))
            .field("resolve_cmd", &self.resolve_cmd.as_ref().map(|_| mask("")))
            .finish()
    }
}

/// Hard ceiling for one VOD section (a panel can list tens of
/// thousands of movies; the model is windowed regardless).
pub const MAX_VOD_ITEMS: usize = 100_000;

fn clean_ext(raw: Option<String>) -> Option<String> {
    raw.map(|e| {
        e.trim()
            .trim_start_matches('.')
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase()
    })
    .filter(|e| !e.is_empty() && e.len() <= 8)
}

fn rating_label(row: &serde_json::Value) -> Option<String> {
    for key in ["rating", "rating_imdb", "rating_kinopoisk", "rating_5based"] {
        if let Some(raw) = jstr(row, key) {
            if let Ok(value) = raw.parse::<f64>() {
                if value > 0.0 {
                    // Panels mix 5-based and 10-based; show as-is
                    // with one decimal, never invent a scale.
                    return Some(format!("{value:.1}"));
                }
            }
        }
    }
    None
}

fn year_label(row: &serde_json::Value) -> Option<String> {
    for key in ["year", "release_date", "releasedate", "releaseDate"] {
        if let Some(raw) = jstr(row, key) {
            let year: String = raw.chars().take(4).collect();
            if year.len() == 4 && year.chars().all(|c| c.is_ascii_digit()) {
                return Some(year);
            }
        }
    }
    None
}

impl XtreamConfig {
    pub fn vod_categories_url(&self) -> String {
        self.player_api_url(Some("get_vod_categories"), &[])
    }
    pub fn vod_streams_url(&self, category_id: Option<&str>) -> String {
        match category_id {
            Some(id) if !id.is_empty() => {
                self.player_api_url(Some("get_vod_streams"), &[("category_id", id)])
            }
            _ => self.player_api_url(Some("get_vod_streams"), &[]),
        }
    }
    pub fn vod_info_url(&self, vod_id: &str) -> String {
        self.player_api_url(Some("get_vod_info"), &[("vod_id", vod_id)])
    }
    pub fn series_categories_url(&self) -> String {
        self.player_api_url(Some("get_series_categories"), &[])
    }
    pub fn series_list_url(&self, category_id: Option<&str>) -> String {
        match category_id {
            Some(id) if !id.is_empty() => {
                self.player_api_url(Some("get_series"), &[("category_id", id)])
            }
            _ => self.player_api_url(Some("get_series"), &[]),
        }
    }
    pub fn series_info_url(&self, series_id: &str) -> String {
        self.player_api_url(Some("get_series_info"), &[("series_id", series_id)])
    }
    /// `{base}/movie/{user}/{pass}/{id}.{ext}` — CONTAINS THE
    /// PASSWORD: hand to the player, never log or persist.
    pub fn movie_url(&self, stream_id: &str, ext: &str) -> String {
        let ext = clean_ext(Some(ext.to_string())).unwrap_or_else(|| "mp4".into());
        format!(
            "{}/movie/{}/{}/{}.{}",
            self.base_url,
            percent_encode(&self.username),
            percent_encode(&self.password),
            percent_encode(stream_id),
            ext
        )
    }
    /// `{base}/series/{user}/{pass}/{episode_id}.{ext}` — secret.
    pub fn episode_url(&self, episode_id: &str, ext: &str) -> String {
        let ext = clean_ext(Some(ext.to_string())).unwrap_or_else(|| "mp4".into());
        format!(
            "{}/series/{}/{}/{}.{}",
            self.base_url,
            percent_encode(&self.username),
            percent_encode(&self.password),
            percent_encode(episode_id),
            ext
        )
    }
}

/// `get_vod_streams` → movies (poster `stream_icon`, extension
/// `container_extension`). With `config` each item gets its
/// playable URL; without, metadata only (safe to snapshot).
pub fn parse_xtream_vod_streams(
    v: &serde_json::Value,
    config: Option<&XtreamConfig>,
    categories: &[Group],
) -> Vec<VodItem> {
    let rows = jrows(v, &["streams", "data"], &["stream_id", "id", "vod_id"]);
    let name_by_id = category_name_map(categories);
    let mut items = Vec::with_capacity(rows.len().min(MAX_VOD_ITEMS));
    for row in rows.into_iter().take(MAX_VOD_ITEMS) {
        let Some(stream_id) = jid(row, "stream_id").or_else(|| jid(row, "id")).or_else(|| jid(row, "vod_id")) else {
            continue;
        };
        let mut item = VodItem::new(
            format!("xtream-vod:{stream_id}"),
            VodKind::Movie,
            jstr(row, "name").unwrap_or_else(|| format!("فيلم {stream_id}")),
        );
        item.group_id = jid(row, "category_id");
        item.group = item
            .group_id
            .as_deref()
            .and_then(|gid| name_by_id.get(gid).map(|n| (*n).to_string()))
            .or_else(|| jstr(row, "category_name"));
        item.poster_url = jstr(row, "stream_icon").or_else(|| jstr(row, "cover"));
        item.rating = rating_label(row);
        item.year = year_label(row);
        item.plot = jstr(row, "plot").or_else(|| jstr(row, "description"));
        item.container_ext = clean_ext(jstr(row, "container_extension"));
        if let Some(config) = config {
            item.url = Some(match jstr(row, "direct_source") {
                Some(direct) if direct.starts_with("http") => direct,
                _ => config.movie_url(
                    &stream_id,
                    item.container_ext.as_deref().unwrap_or("mp4"),
                ),
            });
        }
        items.push(item);
    }
    items
}

/// `get_series` → series items (poster `cover`).
pub fn parse_xtream_series_list(
    v: &serde_json::Value,
    categories: &[Group],
) -> Vec<VodItem> {
    let rows = jrows(v, &["series", "data"], &["series_id", "id"]);
    let name_by_id = category_name_map(categories);
    let mut items = Vec::with_capacity(rows.len().min(MAX_VOD_ITEMS));
    for row in rows.into_iter().take(MAX_VOD_ITEMS) {
        let Some(series_id) = jid(row, "series_id").or_else(|| jid(row, "id")) else {
            continue;
        };
        let mut item = VodItem::new(
            format!("xtream-series:{series_id}"),
            VodKind::Series,
            jstr(row, "name").unwrap_or_else(|| format!("مسلسل {series_id}")),
        );
        item.group_id = jid(row, "category_id");
        item.group = item
            .group_id
            .as_deref()
            .and_then(|gid| name_by_id.get(gid).map(|n| (*n).to_string()))
            .or_else(|| jstr(row, "category_name"));
        item.poster_url = jstr(row, "cover").or_else(|| jstr(row, "stream_icon"));
        item.rating = rating_label(row);
        item.year = year_label(row);
        item.plot = jstr(row, "plot").or_else(|| jstr(row, "description"));
        items.push(item);
    }
    items
}


/// Typed VOD/series row: unknown fields (plot/cast/backdrops on
/// fat series rows) are skipped without allocating, so a huge
/// section never builds a whole-document Value tree.
#[derive(Deserialize)]
struct VodRow {
    #[serde(default)] stream_id: Option<serde_json::Value>,
    #[serde(default)] series_id: Option<serde_json::Value>,
    #[serde(default)] id: Option<serde_json::Value>,
    #[serde(default)] vod_id: Option<serde_json::Value>,
    #[serde(default)] name: Option<serde_json::Value>,
    #[serde(default)] category_id: Option<serde_json::Value>,
    #[serde(default)] category_name: Option<serde_json::Value>,
    #[serde(default)] stream_icon: Option<serde_json::Value>,
    #[serde(default)] cover: Option<serde_json::Value>,
    #[serde(default)] rating: Option<serde_json::Value>,
    #[serde(default)] rating_imdb: Option<serde_json::Value>,
    #[serde(default)] year: Option<serde_json::Value>,
    #[serde(default)] release_date: Option<serde_json::Value>,
    #[serde(default)] plot: Option<serde_json::Value>,
    #[serde(default)] container_extension: Option<serde_json::Value>,
    #[serde(default)] direct_source: Option<serde_json::Value>,
}

/// Bytes-first VOD/series parse. `None` = exotic shape, caller
/// falls back to the Value parsers above.
pub fn parse_xtream_vod_bytes(
    bytes: &[u8],
    kind: VodKind,
    config: Option<&XtreamConfig>,
    categories: &[Group],
) -> Option<Vec<VodItem>> {
    #[derive(Deserialize)]
    struct Wrapper {
        #[serde(default)] streams: Option<Vec<VodRow>>,
        #[serde(default)] series: Option<Vec<VodRow>>,
        #[serde(default)] data: Option<Vec<VodRow>>,
        #[serde(default)] result: Option<Vec<VodRow>>,
        #[serde(default)] items: Option<Vec<VodRow>>,
    }
    let rows: Vec<VodRow> = match serde_json::from_slice::<Vec<VodRow>>(bytes) {
        Ok(rows) => rows,
        Err(_) => {
            let w: Wrapper = serde_json::from_slice(bytes).ok()?;
            w.streams.or(w.series).or(w.data).or(w.result).or(w.items)?
        }
    };
    let name_by_id = category_name_map(categories);
    let mut items = Vec::with_capacity(rows.len().min(MAX_VOD_ITEMS));
    for row in rows.into_iter().take(MAX_VOD_ITEMS) {
        let raw_id = match kind {
            VodKind::Movie => row.stream_id.as_ref().or(row.id.as_ref()).or(row.vod_id.as_ref()),
            VodKind::Series => row.series_id.as_ref().or(row.id.as_ref()),
        };
        let Some(provider_id) = raw_id.and_then(value_to_id) else { continue };
        let prefix = match kind { VodKind::Movie => "xtream-vod", VodKind::Series => "xtream-series" };
        let fallback = match kind {
            VodKind::Movie => format!("فيلم {provider_id}"),
            VodKind::Series => format!("مسلسل {provider_id}"),
        };
        let mut item = VodItem::new(
            format!("{prefix}:{provider_id}"), kind,
            value_string(row.name).unwrap_or(fallback),
        );
        item.group_id = row.category_id.as_ref().and_then(value_to_id);
        item.group = item.group_id.as_deref()
            .and_then(|gid| name_by_id.get(gid).map(|n| (*n).to_string()))
            .or_else(|| value_string(row.category_name));
        item.poster_url = value_string(row.stream_icon).or_else(|| value_string(row.cover));
        item.rating = value_string(row.rating).or_else(|| value_string(row.rating_imdb))
            .and_then(|r| r.parse::<f64>().ok()).filter(|v| *v > 0.0)
            .map(|v| format!("{v:.1}"));
        item.year = value_string(row.year).or_else(|| value_string(row.release_date))
            .map(|y| y.chars().take(4).collect::<String>())
            .filter(|y| y.len() == 4 && y.chars().all(|c| c.is_ascii_digit()));
        item.plot = value_string(row.plot);
        item.container_ext = clean_ext(value_string(row.container_extension));
        if kind == VodKind::Movie {
            if let Some(config) = config {
                item.url = Some(match value_string(row.direct_source) {
                    Some(direct) if direct.starts_with("http") => direct,
                    _ => config.movie_url(&provider_id, item.container_ext.as_deref().unwrap_or("mp4")),
                });
            }
        }
        items.push(item);
    }
    Some(items)
}

/// `get_vod_info` detail merged onto a list item: plot, poster,
/// year, rating and the authoritative container extension from
/// `movie_data`. Returns the enriched item (URL rebuilt when
/// `config` is given and the extension changed).
pub fn parse_xtream_vod_info(
    v: &serde_json::Value,
    mut item: VodItem,
    config: Option<&XtreamConfig>,
) -> VodItem {
    let info = v.get("info").unwrap_or(v);
    let movie_data = v.get("movie_data").unwrap_or(info);
    if let Some(plot) = jstr(info, "plot")
        .or_else(|| jstr(info, "description"))
        .or_else(|| jstr(movie_data, "plot"))
    {
        item.plot = Some(plot);
    }
    if item.poster_url.is_none() {
        item.poster_url = jstr(info, "movie_image")
            .or_else(|| jstr(info, "cover_big"))
            .or_else(|| jstr(info, "cover"));
    }
    if item.year.is_none() {
        item.year = year_label(info);
    }
    if item.rating.is_none() {
        item.rating = rating_label(info);
    }
    if let Some(ext) = clean_ext(
        jstr(movie_data, "container_extension")
            .or_else(|| jstr(info, "container_extension")),
    ) {
        item.container_ext = Some(ext);
    }
    if let (Some(config), Some(provider_id)) = (config, item.provider_id().map(str::to_string)) {
        item.url = Some(config.movie_url(
            &provider_id,
            item.container_ext.as_deref().unwrap_or("mp4"),
        ));
    }
    item
}

/// `get_series_info` → (enriched item, episodes sorted by
/// season/number). Episodes arrive as a season-keyed map
/// (`episodes: {"1": [...]}`) on most panels, a flat array on
/// some; both are read. With `config`, episode URLs are built.
pub fn parse_xtream_series_info(
    v: &serde_json::Value,
    mut item: VodItem,
    config: Option<&XtreamConfig>,
) -> (VodItem, Vec<Episode>) {
    let info = v.get("info").unwrap_or(v);
    if let Some(plot) = jstr(info, "plot").or_else(|| jstr(info, "description")) {
        item.plot = Some(plot);
    }
    if item.poster_url.is_none() {
        item.poster_url = jstr(info, "cover").or_else(|| jstr(info, "cover_big"));
    }
    if item.year.is_none() {
        item.year = year_label(info);
    }
    if item.rating.is_none() {
        item.rating = rating_label(info);
    }
    let mut episodes: Vec<Episode> = Vec::new();
    let push_row = |row: &serde_json::Value, season_hint: Option<u32>, episodes: &mut Vec<Episode>| {
        let Some(episode_id) = jid(row, "id") else {
            return;
        };
        let season = ju32(row, "season").or(season_hint).unwrap_or(1);
        let number = ju32(row, "episode_num")
            .or_else(|| ju32(row, "episode"))
            .unwrap_or((episodes.len() + 1) as u32);
        let ep_info = row.get("info").unwrap_or(row);
        let ext = clean_ext(jstr(row, "container_extension"));
        episodes.push(Episode {
            id: format!("xtream-episode:{episode_id}"),
            title: jstr(row, "title").unwrap_or_default(),
            season,
            number,
            plot: jstr(ep_info, "plot").or_else(|| jstr(row, "plot")),
            duration_label: jstr(ep_info, "duration"),
            container_ext: ext.clone(),
            url: config.map(|c| {
                c.episode_url(&episode_id, ext.as_deref().unwrap_or("mp4"))
            }),
            resolve_cmd: None,
            series_param: None,
        });
    };
    match v.get("episodes") {
        Some(serde_json::Value::Object(seasons)) => {
            for (season_key, rows) in seasons {
                let season_hint = season_key.trim().parse::<u32>().ok();
                if let Some(rows) = rows.as_array() {
                    for row in rows {
                        push_row(row, season_hint, &mut episodes);
                    }
                }
            }
        }
        Some(serde_json::Value::Array(rows)) => {
            for row in rows {
                push_row(row, None, &mut episodes);
            }
        }
        _ => {}
    }
    episodes.sort_by_key(|e| (e.season, e.number));
    episodes.truncate(MAX_VOD_ITEMS);
    (item, episodes)
}

impl StalkerConfig {
    /// VOD categories: `type=vod&action=get_categories`.
    pub fn vod_categories_request(&self, session: &StalkerSession) -> StalkerRequest {
        self.request(
            &[
                ("type", "vod"),
                ("action", "get_categories"),
                ("JsHttpRequest", "1-xml"),
            ],
            Some(&session.token),
        )
    }
    /// Paged VOD list: `type=vod&action=get_ordered_list`.
    /// `category_id` `"*"` = all; `movie_id` opens one series
    /// item's seasons/episodes behind it.
    pub fn vod_ordered_list_request(
        &self,
        session: &StalkerSession,
        category_id: Option<&str>,
        movie_id: Option<&str>,
        page: u32,
    ) -> StalkerRequest {
        let mut owned: Vec<(String, String)> = vec![
            ("type".into(), "vod".into()),
            ("action".into(), "get_ordered_list".into()),
            ("category".into(), category_id.unwrap_or("*").to_string()),
            ("fav".into(), "0".into()),
            ("sortby".into(), "added".into()),
            ("hd".into(), "0".into()),
            ("not_ended".into(), "0".into()),
            ("p".into(), page.to_string()),
            ("JsHttpRequest".into(), "1-xml".into()),
        ];
        if let Some(movie_id) = movie_id {
            owned.push(("movie_id".into(), movie_id.to_string()));
        }
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        self.request(&refs, Some(&session.token))
    }
    /// Typed create_link: `type=itv|vod`, `series` carries the
    /// episode number for series items (`0` otherwise). Fresh
    /// link every play — never stored.
    pub fn create_link_typed_request(
        &self,
        session: &StalkerSession,
        kind: &str,
        cmd: &str,
        series: &str,
    ) -> StalkerRequest {
        self.request(
            &[
                ("type", kind),
                ("action", "create_link"),
                ("cmd", cmd),
                ("series", series),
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

/// Stalker `get_categories` (vod) → groups. Same shapes as
/// genres; the `"*"` pseudo-category is a filter, dropped.
pub fn parse_stalker_vod_categories(v: &serde_json::Value) -> Vec<Group> {
    parse_stalker_genres(v)
}

fn stalker_poster(row: &serde_json::Value, config: Option<&StalkerConfig>) -> Option<String> {
    let raw = jstr(row, "screenshot_uri")
        .or_else(|| jstr(row, "pic"))
        .or_else(|| jstr(row, "cover"))
        .or_else(|| jstr(row, "logo"))?;
    if raw.starts_with("http://") || raw.starts_with("https://") {
        Some(raw)
    } else if let Some(config) = config {
        Some(format!(
            "{}/{}",
            config.origin(),
            raw.trim_start_matches('/')
        ))
    } else {
        Some(raw)
    }
}

/// One page of Stalker VOD rows. `is_series` splits movies from
/// series; the caller keeps the section it asked for. Cmds stay
/// as `resolve_cmd` (fresh create_link at play), except a cmd
/// that already carries a non-temporary URL.
pub fn parse_stalker_vod_items(
    v: &serde_json::Value,
    config: Option<&StalkerConfig>,
    categories: &[Group],
) -> Vec<VodItem> {
    let Some(rows) = jarray(v, &["data"]) else {
        return Vec::new();
    };
    let name_by_id = category_name_map(categories);
    let mut items = Vec::with_capacity(rows.len().min(MAX_VOD_ITEMS));
    for row in rows.iter().take(MAX_VOD_ITEMS) {
        let Some(id) = jid(row, "id") else {
            continue;
        };
        let is_series = jbool(row, "is_series");
        let kind = if is_series {
            VodKind::Series
        } else {
            VodKind::Movie
        };
        let mut item = VodItem::new(
            format!(
                "{}:{id}",
                if is_series {
                    "stalker-series"
                } else {
                    "stalker-vod"
                }
            ),
            kind,
            jstr(row, "name")
                .or_else(|| jstr(row, "o_name"))
                .unwrap_or_else(|| format!("عمل {id}")),
        );
        item.is_series = is_series;
        item.group_id = jid(row, "category_id").filter(|g| g != "*");
        item.group = item
            .group_id
            .as_deref()
            .and_then(|gid| name_by_id.get(gid).map(|n| (*n).to_string()))
            .or_else(|| jstr(row, "category_name"));
        item.poster_url = stalker_poster(row, config);
        item.rating = rating_label(row);
        item.year = year_label(row);
        item.plot = jstr(row, "description").or_else(|| jstr(row, "descr"));
        if let Some(cmd) = jstr(row, "cmd") {
            let tmp_link =
                jbool(row, "use_http_tmp_link") || jbool(row, "use_load_balancing");
            match stalker_cmd_url(&cmd) {
                Some(url) if !tmp_link && !is_series => item.url = Some(url),
                _ => item.resolve_cmd = Some(cmd),
            }
        }
        items.push(item);
    }
    items
}

/// Episodes behind one Stalker series item. Portal shapes:
/// rows with a `series` array of episode numbers sharing one
/// cmd (create_link `series=<n>` picks the episode), season
/// rows, or plain episode rows with their own cmd. All become
/// flat episodes sorted by season/number.
pub fn parse_stalker_episodes(
    v: &serde_json::Value,
    parent: &VodItem,
) -> Vec<Episode> {
    let Some(rows) = jarray(v, &["data"]) else {
        return Vec::new();
    };
    let mut episodes: Vec<Episode> = Vec::new();
    for row in rows.iter().take(MAX_VOD_ITEMS) {
        let cmd = jstr(row, "cmd").or_else(|| parent.resolve_cmd.clone());
        let season = ju32(row, "season_id")
            .or_else(|| ju32(row, "season"))
            .unwrap_or(1);
        let name = jstr(row, "name").unwrap_or_default();
        // `series: [1,2,3]` — one row expands to its episodes.
        let series_numbers: Vec<u32> = match row.get("series") {
            Some(serde_json::Value::Array(values)) => values
                .iter()
                .filter_map(|value| value_to_id(value).and_then(|s| s.parse().ok()))
                .collect(),
            _ => Vec::new(),
        };
        if !series_numbers.is_empty() {
            for number in series_numbers {
                episodes.push(Episode {
                    id: format!("{}:s{season}e{number}", parent.id),
                    title: String::new(),
                    season,
                    number,
                    plot: None,
                    duration_label: None,
                    container_ext: None,
                    url: None,
                    resolve_cmd: cmd.clone(),
                    series_param: Some(number.to_string()),
                });
            }
            continue;
        }
        // Plain episode row (own cmd). Season-only rows without a
        // cmd and without episodes are containers, not playable.
        let Some(cmd) = cmd else { continue };
        let number = ju32(row, "series_number")
            .or_else(|| ju32(row, "episode"))
            .or_else(|| ju32(row, "number"))
            .unwrap_or((episodes.len() + 1) as u32);
        episodes.push(Episode {
            id: format!(
                "{}:s{season}e{number}",
                parent.id
            ),
            title: name,
            season,
            number,
            plot: jstr(row, "description").or_else(|| jstr(row, "descr")),
            duration_label: jstr(row, "duration"),
            container_ext: None,
            url: None,
            resolve_cmd: Some(cmd),
            series_param: Some(number.to_string()),
        });
    }
    episodes.sort_by_key(|e| (e.season, e.number));
    episodes.dedup_by(|a, b| a.season == b.season && a.number == b.number);
    episodes
}

/// Groups with counts derived from VOD items (provider order
/// preserved by seeding, like channels).
pub fn vod_groups(items: &[VodItem], seeded: &[Group]) -> Vec<Group> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for item in items {
        if let Some(gid) = &item.group_id {
            *counts.entry(gid.clone()).or_insert(0) += 1;
        }
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    for group in seeded {
        if let Some(&count) = counts.get(&group.id) {
            if count > 0 && seen.insert(group.id.clone(), ()).is_none() {
                groups.push(Group {
                    channel_count: count,
                    ..group.clone()
                });
            }
        }
    }
    for item in items {
        if let (Some(gid), Some(name)) = (&item.group_id, &item.group) {
            if seen.insert(gid.clone(), ()).is_none() {
                groups.push(Group {
                    id: gid.clone(),
                    name: name.clone(),
                    channel_count: counts.get(gid).copied().unwrap_or(0),
                });
            }
        }
    }
    groups
}

/// Search/filter VOD items by group, favourites and query
/// (same Arabic normalization as channels). Returns indices so
/// the UI windows the model instead of cloning 50k items.
pub fn filter_vod_indices(
    items: &[VodItem],
    group_id: Option<&str>,
    favorites: Option<&Favorites>,
    playlist_id: &str,
    query: &str,
) -> Vec<usize> {
    let q = normalize_search(query);
    let mut scored: Vec<(u8, usize)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if let Some(gid) = group_id.filter(|g| !g.is_empty()) {
            if item.group_id.as_deref() != Some(gid) {
                continue;
            }
        }
        if let Some(favorites) = favorites {
            if !favorites.contains(playlist_id, &item.id) {
                continue;
            }
        }
        if q.is_empty() {
            scored.push((0, index));
            continue;
        }
        let name = normalize_search(&item.name);
        let rank = if name == q {
            0
        } else if name.starts_with(&q) {
            1
        } else if name.split(' ').any(|w| w.starts_with(&q)) {
            2
        } else if name.contains(&q) {
            3
        } else if item
            .group
            .as_deref()
            .is_some_and(|g| normalize_search(g).contains(&q))
        {
            4
        } else {
            continue;
        };
        scored.push((rank, index));
    }
    if !q.is_empty() {
        scored.sort_by_key(|(rank, index)| (*rank, *index));
    }
    scored.into_iter().map(|(_, index)| index).collect()
}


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
        assert!(XtreamConfig::new("h.example", "u", "p").is_ok()); // scheme-less paste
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
        let filtered = filter_channels(&playlist, Some(&sports), None, "الاولي", false);
        assert_eq!(filtered.len(), 1);
        let none = filter_channels(&playlist, Some(&sports), Some(&favorites), "", false);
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
    // ------------------------------------------------------ smart paste

    #[test]
    fn paste_xtream_variants() {
        // get.php, query order swapped, percent-encoded creds, prefix.
        let p = parse_pasted_source(
            "http://h.example:8080/panel/get.php?password=p%40ss%2B1&type=m3u_plus&username=u%20ser",
        )
        .unwrap();
        assert_eq!(p.kind, PlaylistKind::Xtream);
        assert_eq!(p.base_url, "http://h.example:8080/panel");
        assert_eq!(p.protocol, "http");
        assert_eq!(p.host, "h.example");
        assert_eq!(p.port, Some(8080));
        assert_eq!(p.path_prefix, "/panel");
        assert_eq!(p.username.as_deref(), Some("u ser"));
        assert_eq!(p.password.as_deref(), Some("p@ss+1"));
        assert!(p.is_xtream_m3u_link());
        assert!(is_xtream_m3u_link(
            "h.example:8080/get.php?username=u&password=p&type=m3u_plus"
        ));

        for endpoint in ["player_api.php", "xmltv.php", "enigma2.php"] {
            let p = parse_pasted_source(&format!(
                "https://h.example/{endpoint}?username=u&password=p"
            ))
            .unwrap();
            assert_eq!(p.kind, PlaylistKind::Xtream, "{endpoint}");
            assert_eq!(p.base_url, "https://h.example");
            assert_eq!(p.port, None);
        }
        // enigma2 without .php, action param present.
        let p = parse_pasted_source(
            "http://h.example:25461/enigma2?username=u&password=p",
        )
        .unwrap();
        assert_eq!(p.kind, PlaylistKind::Xtream);
        assert_eq!(p.base_url, "http://h.example:25461");

        // Bare host:port, missing scheme.
        let p = parse_pasted_source("h.example:8080").unwrap();
        assert_eq!(p.kind, PlaylistKind::Xtream);
        assert_eq!(p.base_url, "http://h.example:8080");
        assert!(p.username.is_none() && p.password.is_none());
        // Port 443 implies https when scheme is missing.
        assert_eq!(
            parse_pasted_source("h.example:443").unwrap().protocol,
            "https"
        );
        // user:pass@host, with and without scheme, encoded creds.
        for raw in [
            "alice:s3cret@h.example:8080",
            "http://alice:s3cret@h.example:8080/",
            "http://alice%40x:p%3Ass@h.example:8080/panel/player_api.php",
        ] {
            let p = parse_pasted_source(raw).unwrap();
            assert_eq!(p.kind, PlaylistKind::Xtream, "{raw}");
            assert!(p.username.is_some() && p.password.is_some(), "{raw}");
            assert!(!p.base_url.contains('@'), "{raw}");
        }
        let p = parse_pasted_source("http://alice%40x:p%3Ass@h.example:8080").unwrap();
        assert_eq!(p.username.as_deref(), Some("alice@x"));
        assert_eq!(p.password.as_deref(), Some("p:ss"));

        // Stream link carries the account in its path.
        let p = parse_pasted_source("http://h.example:8080/live/alice/s3cret/12345.ts").unwrap();
        assert_eq!(p.kind, PlaylistKind::Xtream);
        assert_eq!(p.username.as_deref(), Some("alice"));
        assert_eq!(p.base_url, "http://h.example:8080");

        // Labelled welcome message.
        let p = parse_pasted_source(
            "مرحبًا بك\nServer: h.example:8080\nUsername: alice\nPassword: s3cret\n",
        )
        .unwrap();
        assert_eq!(p.base_url, "http://h.example:8080");
        assert_eq!(p.username.as_deref(), Some("alice"));
        assert_eq!(p.password.as_deref(), Some("s3cret"));

        // Messy surrounding text around a link.
        let p = parse_pasted_source(
            "رابطك هو: http://h.example:8080/get.php?username=u&password=p بالتوفيق",
        )
        .unwrap();
        assert_eq!(p.username.as_deref(), Some("u"));

        // IPv6 host with port and prefix.
        let p = parse_pasted_source("http://[2001:db8::1]:8080/panel/get.php?username=u&password=p")
            .unwrap();
        assert_eq!(p.host, "2001:db8::1");
        assert_eq!(p.port, Some(8080));
        assert_eq!(p.base_url, "http://[2001:db8::1]:8080/panel");

        // UI shapes: bare host -> Some with empty creds.
        let link = parse_xtream_link("h.example:8080").unwrap();
        assert_eq!(link.base_url, "http://h.example:8080");
        assert!(link.username.is_empty() && link.password.is_empty());
        assert_eq!(link.host_label, "http://h.example:8080");
        // Generic M3U / stalker are not Xtream links.
        assert!(parse_xtream_link("http://h.example/list.m3u8?token=t").is_none());
        assert!(parse_xtream_link("http://h.example/portal.php?mac=00:1A:79:00:00:01").is_none());
        assert!(parse_pasted_source("").is_none());
        assert!(parse_pasted_source("just some words").is_none());
        assert!(parse_pasted_source("ftp://h.example/x").is_none());
    }

    #[test]
    fn paste_m3u_and_stalker_variants() {
        let p = parse_pasted_source("http://h.example/lists/main.m3u8?token=abc").unwrap();
        assert_eq!(p.kind, PlaylistKind::M3u);
        assert_eq!(
            p.url.as_deref(),
            Some("http://h.example/lists/main.m3u8?token=abc")
        );
        // Scheme-less M3U gets http filled in.
        let p = parse_pasted_source("h.example:8080/list.m3u").unwrap();
        assert_eq!(p.kind, PlaylistKind::M3u);
        assert_eq!(p.url.as_deref(), Some("http://h.example:8080/list.m3u"));

        // Portal + MAC in query.
        let p = parse_pasted_source("http://p.example:8080/portal.php?mac=00:1a:79:aa:bb:cc")
            .unwrap();
        assert_eq!(p.kind, PlaylistKind::Stalker);
        assert_eq!(p.mac.as_deref(), Some("00:1A:79:AA:BB:CC"));
        assert_eq!(p.url.as_deref(), Some("http://p.example:8080/portal.php"));
        // Portal + MAC elsewhere in the text.
        let p = parse_pasted_source(
            "البوابة http://p.example/stalker_portal/server/load.php والجهاز 00:1A:79:11:22:33",
        )
        .unwrap();
        assert_eq!(p.kind, PlaylistKind::Stalker);
        assert_eq!(p.mac.as_deref(), Some("00:1A:79:11:22:33"));
        assert_eq!(
            p.url.as_deref(),
            Some("http://p.example/stalker_portal/server/load.php")
        );
        // Bare portal host + labelled MAC.
        let link = parse_stalker_link("p.example:8080\nMAC: 001a79aabbcc").unwrap();
        assert_eq!(link.mac, "00:1A:79:AA:BB:CC");
        assert_eq!(link.portal_url, "http://p.example:8080");
        // Bare host alone: Some, empty MAC (UI asks next).
        let link = parse_stalker_link("p.example:8080").unwrap();
        assert!(link.mac.is_empty());
        // Xtream link is not a stalker link.
        assert!(parse_stalker_link("http://h.example/get.php?username=u&password=p").is_none());

        assert_eq!(
            extract_mac_address("device 00-1a-79-aa-bb-cc ok").as_deref(),
            Some("00:1A:79:AA:BB:CC")
        );
        assert_eq!(
            extract_mac_address("mac=00%3A1A%3A79%3AAA%3ABB%3ACC").as_deref(),
            Some("00:1A:79:AA:BB:CC")
        );
        assert!(extract_mac_address("no mac here 12345").is_none());
        assert!(extract_mac_address("time 12:34:56").is_none());
    }

    #[test]
    fn paste_debug_never_shows_secrets() {
        let p = parse_pasted_source(
            "http://h.example:8080/get.php?username=alice&password=s3cret-pw",
        )
        .unwrap();
        let dbg = format!("{p:?} {:?}", parse_xtream_link("alice:s3cret-pw@h.example").unwrap());
        assert!(!dbg.contains("s3cret-pw") && !dbg.contains("alice"), "{dbg}");
        let s = parse_stalker_link("http://p.example/portal.php?mac=00:1A:79:AA:BB:CC").unwrap();
        assert!(!format!("{s:?}").contains("00:1A:79"));
    }

    #[test]
    fn config_constructors_accept_pastes() {
        // Missing scheme + explicit creds.
        let cfg = XtreamConfig::new("h.example:8080", "u", "p").unwrap();
        assert_eq!(cfg.base_url, "http://h.example:8080");
        // user:pass@host.
        let cfg = XtreamConfig::new("alice:s3cret@h.example:8080", "", "").unwrap();
        assert_eq!(cfg.username, "alice");
        assert_eq!(cfg.base_url, "http://h.example:8080");
        // Explicit creds win over the paste.
        let cfg = XtreamConfig::new(
            "http://h.example/get.php?username=old&password=old",
            "new",
            "newpw",
        )
        .unwrap();
        assert_eq!(cfg.username, "new");
        // Stalker: scheme-less + MAC from the paste.
        let sc = StalkerConfig::new("p.example:8080/portal.php?mac=00:1A:79:AA:BB:CC", "")
            .unwrap();
        assert_eq!(sc.portal_url, "http://p.example:8080/portal.php");
        assert_eq!(sc.mac, "00:1A:79:AA:BB:CC");
        let sc = StalkerConfig::new("p.example/stalker_portal", "00:1A:79:AA:BB:CC").unwrap();
        assert_eq!(sc.portal_url, "http://p.example/stalker_portal/server/load.php");
        let sc = StalkerConfig::new("http://p.example/c/", "00:1A:79:AA:BB:CC").unwrap();
        assert_eq!(sc.portal_url, "http://p.example/c");
    }

    // ------------------------------------------------- category shapes

    #[test]
    fn categories_shape_variants() {
        // Object map, null names, parent prefix, float/string ids.
        let v = json!({
            "7": "رياضة",
            "8": {"category_name": null, "name": "أخبار"},
            "9": {"category_name": "كرة قدم", "parent_id": "7"},
            "10": {"category_name": null},
            "11": {"category_name": "أفلام", "parent_id": 0}
        });
        let parsed = parse_xtream_categories_detailed(&v);
        assert_eq!(parsed.groups.len(), 5);
        assert_eq!(parsed.named_count, 4);
        assert_eq!(parsed.unnamed_count, 1);
        assert!(!parsed.needs_retry());
        let by_id = |id: &str| parsed.groups.iter().find(|g| g.id == id).unwrap();
        assert_eq!(by_id("8").name, "أخبار");
        assert_eq!(by_id("9").name, "رياضة / كرة قدم");
        assert_eq!(by_id("10").name, "10"); // numeric fallback, counted
        assert_eq!(by_id("11").name, "أفلام");

        // Wrapped array + duplicate upgrade.
        let v = json!({"categories": [
            {"category_id": 7.0, "category_name": null},
            {"category_id": "7", "category_name": "رياضة"},
            {"category_id": "8", "category_name": "أخبار", "parent_id": "7"}
        ]});
        let parsed = parse_xtream_categories_detailed(&v);
        assert_eq!(parsed.groups.len(), 2);
        assert_eq!(parsed.groups[0].id, "7");
        assert_eq!(parsed.groups[0].name, "رياضة");
        assert_eq!(parsed.groups[1].name, "رياضة / أخبار");

        // Error/account objects are not categories; retry signal.
        let parsed = parse_xtream_categories_detailed(&json!({"user_info": {"auth": 0}}));
        assert!(parsed.groups.is_empty() && parsed.needs_retry());
        let parsed = parse_xtream_categories_detailed(&json!([
            {"category_id": "1", "category_name": null},
            {"category_id": "2"}
        ]));
        assert_eq!(parsed.unnamed_count, 2);
        assert!(parsed.needs_retry());
    }

    #[test]
    fn streams_id_canonicalization_and_row_category_name() {
        let cfg = XtreamConfig::new("http://h.example:8080", "u", "p").unwrap();
        let cats = parse_xtream_categories(&json!([
            {"category_id": "7", "category_name": "رياضة"}
        ]));
        // Float id, array id, comma id, row-carried name.
        let streams = json!([
            {"stream_id": 1, "name": "A", "category_id": 7.0},
            {"stream_id": 2, "name": "B", "category_id": [7, 8]},
            {"stream_id": 3, "name": "C", "category_id": "7,8"},
            {"stream_id": 4, "name": "D", "category_id": "99", "category_name": "من الصف"}
        ]);
        let channels = parse_xtream_live_streams(&streams, Some(&cfg), "ts", &cats);
        assert_eq!(channels[0].group.as_deref(), Some("رياضة"));
        assert_eq!(channels[1].group.as_deref(), Some("رياضة"));
        assert_eq!(channels[2].group.as_deref(), Some("رياضة"));
        assert_eq!(channels[3].group.as_deref(), Some("من الصف"));
        assert_eq!(channels[3].group_id.as_deref(), Some("99"));

        // Typed-bytes parse agrees, unknown fields skipped.
        let bytes = serde_json::to_vec(&streams).unwrap();
        let typed = parse_xtream_live_streams_bytes(&bytes, Some(&cfg), "ts", &cats).unwrap();
        assert_eq!(typed.len(), 4);
        assert_eq!(typed[0].group.as_deref(), Some("رياضة"));
        assert_eq!(typed[3].group.as_deref(), Some("من الصف"));
        assert!(parse_xtream_live_streams_bytes(b"not json", None, "ts", &[]).is_none());
        assert!(parse_xtream_live_streams_bytes(b"{\"error\":1}", None, "ts", &[]).is_none());

        // Late categories fill numeric-only channels.
        let mut bare = parse_xtream_live_streams(&streams, None, "ts", &[]);
        assert!(bare[0].group.is_none());
        let filled = apply_category_names(&mut bare, &cats);
        assert_eq!(filled, 3);
        assert_eq!(bare[0].group.as_deref(), Some("رياضة"));
    }

    #[test]
    fn xmltv_pruned_skips_out_of_window() {
        // now = 2026-12-13 15:00 UTC.
        let now = 1797174000;
        let guide = parse_xmltv_pruned(
            r#"<tv>
              <programme start="20261201000000" stop="20261201010000" channel="a">
                <title>قديم جدًا</title></programme>
              <programme start="20261213140000" stop="20261213160000" channel="a">
                <title>الآن</title></programme>
              <programme start="20270101000000" stop="20270101010000" channel="a">
                <title>بعيد</title></programme>
            </tv>"#,
            now,
        );
        assert_eq!(guide.programmes.len(), 1);
        assert_eq!(guide.programmes[0].title, "الآن");
    }

    /// Owner-scale fixture: 25k channels / 300 categories through
    /// the typed-bytes parse + group derivation, with a timing
    /// ceiling that the old O(channels x groups) path would blow
    /// past in a debug build.
    #[test]
    fn large_xtream_fixture_25k_channels_300_categories() {
        let cfg = XtreamConfig::new("http://h.example:8080", "u", "p").unwrap();
        let mut cats_json = String::from("[");
        for c in 0..300 {
            if c > 0 {
                cats_json.push(',');
            }
            cats_json.push_str(&format!(
                "{{\"category_id\":\"{c}\",\"category_name\":\"مجموعة {c}\",\"parent_id\":0}}"
            ));
        }
        cats_json.push(']');
        let categories =
            parse_xtream_categories(&serde_json::from_str::<serde_json::Value>(&cats_json).unwrap());
        assert_eq!(categories.len(), 300);

        let mut streams_json = String::with_capacity(4_000_000);
        streams_json.push('[');
        for i in 0..25_000usize {
            if i > 0 {
                streams_json.push(',');
            }
            // Extra unknown fields like real panels send: the typed
            // parser must skip them without a Value tree.
            streams_json.push_str(&format!(
                "{{\"stream_id\":{},\"name\":\"قناة {i}\",\"stream_icon\":\"http://i.example/{i}.png\",\
                 \"epg_channel_id\":\"ch{i}\",\"category_id\":\"{}\",\"num\":{},\
                 \"tv_archive\":0,\"direct_source\":\"\",\"stream_type\":\"live\",\
                 \"added\":\"1700000000\",\"custom_sid\":\"\",\"is_adult\":\"0\"}}",
                100_000 + i,
                i % 300,
                i + 1
            ));
        }
        streams_json.push(']');

        let t0 = std::time::Instant::now();
        let channels = parse_xtream_live_streams_bytes(
            streams_json.as_bytes(),
            Some(&cfg),
            "ts",
            &categories,
        )
        .unwrap();
        let playlist =
            xtream_playlist_from_channels("pl", "كبيرة", &cfg, categories, channels);
        let elapsed = t0.elapsed();
        eprintln!("25k/300 parse+groups: {elapsed:?}");
        assert_eq!(playlist.channels.len(), 25_000);
        assert_eq!(playlist.groups.len(), 300);
        assert!(playlist.groups.iter().all(|g| g.name != g.id));
        assert_eq!(
            playlist.groups.iter().map(|g| g.channel_count).sum::<usize>(),
            25_000
        );
        assert_eq!(playlist.channels[0].group.as_deref(), Some("مجموعة 0"));
        assert_eq!(playlist.channels[299].group.as_deref(), Some("مجموعة 299"));
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "25k/300 parse+groups took {elapsed:?}"
        );
    }

    #[test]
    fn gunzip_xmltv_body_and_cap() {
        // Real gzip (dynamic Huffman) of an XMLTV guide, generated
        // offline; Arabic titles inside.
        let blob = base64_decode(
            "H4sIAAAAAAACA9XZ0UrDMBTG8VcJvRVpcxLnBlnfJbiihbYrXRh4O1TE1/BiCiIUQV8lfRs7N2Xei/DvVXsOSb6r/kjiwjp3F1e+aYpKlYt54pPcLcpVW/nr08bXRT5shru4jc8u/VV26WFU7tpuedn5ui7UKvguzBPJZKJFGz3NxkedZCbLkrG5bI96s+PeYa798qEMVZHHp9jvVh5u44vK1PhyEx/j61jexl4N91+Fj2ET374/+uFh7L3vou6ncOlPtH9JqREpBZHSIFJaRMozRMoJIuU5IuUUkXLG+KtD8GHooxn8aIY/mgGQZgikGQRphkGagZBmKCQMhQSyB2IoJAyFhKGQMBQShkLCUEgYCglDIcNQyDAUMpCjOIZChqGQYShkGAoZhkKGoZBhKGQZClmGQpahkIXcCDEUsgyFLEMhy1DIMhSyf6BQGtb5Jxse1P/cIAAA",
        )
        .unwrap();
        let out = gunzip_capped(&blob, 1024 * 1024).unwrap();
        assert_eq!(out.len(), 8412);
        let text = String::from_utf8_lossy(&out);
        let guide = parse_xmltv_pruned(&text, 1797174000);
        assert_eq!(guide.programmes.len(), 50);
        // Output cap refuses a bomb; corruption refuses cleanly.
        assert!(gunzip_capped(&blob, 1024).is_none());
        assert!(gunzip_capped(b"not gzip at all........", 1024).is_none());
        assert!(gunzip_capped(&blob[..40], 1024 * 1024).is_none());
        // Stored-block gzip.
        let stored = base64_decode(
            "H4sIAAAAAAAEAwG+AEH/aGVsbG8gc3RvcmVkIHdvcmxkIGhlbGxvIHN0b3JlZCB3b3JsZCBoZWxsbyBzdG9yZWQgd29ybGQgaGVsbG8gc3RvcmVkIHdvcmxkIGhlbGxvIHN0b3JlZCB3b3JsZCBoZWxsbyBzdG9yZWQgd29ybGQgaGVsbG8gc3RvcmVkIHdvcmxkIGhlbGxvIHN0b3JlZCB3b3JsZCBoZWxsbyBzdG9yZWQgd29ybGQgaGVsbG8gc3RvcmVkIHdvcmxkIMFOX6++AAAA",
        )
        .unwrap();
        assert_eq!(
            gunzip_capped(&stored, 4096).unwrap(),
            b"hello stored world ".repeat(10)
        );
    }

    #[test]
    fn epg_window_is_rolling_48h() {
        let now = 1797174000; // 2026-12-13 15:00 UTC
        let guide = parse_xmltv_pruned(
            r#"<tv>
              <programme start="20261213140000" stop="20261213160000" channel="a">
                <title>الآن</title></programme>
              <programme start="20261215140000" stop="20261215150000" channel="a">
                <title>بعد 47 ساعة</title></programme>
              <programme start="20261216160000" stop="20261216170000" channel="a">
                <title>بعد 73 ساعة</title></programme>
            </tv>"#,
            now,
        );
        let titles: Vec<&str> = guide.programmes.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["الآن", "بعد 47 ساعة"]);
    }

    /// Owner regression (2026-12-13): 20,464 channels, 263 groups
    /// showing numeric ids because the categories answer failed /
    /// was nameless, then a crash after reading. The fetch must
    /// keep the channels, signal the retry, and accept late names.
    #[test]
    fn owner_regression_numeric_categories_20k() {
        let cfg = XtreamConfig::new("http://h.example:8080", "alice", "s3cret-pw").unwrap();
        let mut streams_json = String::with_capacity(3_000_000);
        streams_json.push('[');
        for i in 0..20_464usize {
            if i > 0 {
                streams_json.push(',');
            }
            streams_json.push_str(&format!(
                "{{\"stream_id\":{},\"name\":\"قناة {i}\",\"category_id\":\"{}\"}}",
                50_000 + i,
                i % 263
            ));
        }
        streams_json.push(']');

        // Categories answer failed outright: retry signal, numeric
        // groups, channels intact.
        let failed = parse_xtream_categories_detailed(&json!([]));
        assert!(failed.needs_retry());
        let channels =
            parse_xtream_live_streams_bytes(streams_json.as_bytes(), Some(&cfg), "ts", &[])
                .unwrap();
        assert_eq!(channels.len(), 20_464);
        let mut playlist =
            xtream_playlist_from_channels("pl", "المالك", &cfg, Vec::new(), channels);
        assert_eq!(playlist.groups.len(), 263);
        assert!(playlist.groups.iter().all(|g| g.name == g.id));

        // Snapshot of that playlist carries no secrets.
        let snapshot = serde_json::to_string(&playlist).unwrap();
        assert!(!snapshot.contains("s3cret-pw"));
        assert!(!snapshot.contains("alice"));
        assert!(!snapshot.contains("/live/"));
        assert!(!snapshot.contains("xmltv.php"));

        // Retry lands with names (object-map shape): late apply
        // renames every channel, groups follow.
        let mut map = serde_json::Map::new();
        for c in 0..263 {
            map.insert(c.to_string(), json!(format!("مجموعة {c}")));
        }
        let categories = parse_xtream_categories(&serde_json::Value::Object(map));
        assert_eq!(categories.len(), 263);
        let filled = apply_category_names(&mut playlist.channels, &categories);
        assert_eq!(filled, 20_464);
        playlist.groups = categories;
        playlist.refresh_groups();
        assert_eq!(playlist.groups.len(), 263);
        assert!(playlist.groups.iter().all(|g| g.name != g.id));
        assert_eq!(
            playlist.groups.iter().map(|g| g.channel_count).sum::<usize>(),
            20_464
        );
    }


    #[test]
    fn m3u_catchup_attrs_header_defaults_and_secrecy() {
        let pl = parse_m3u(
            "#EXTM3U catchup=\"shift\" catchup-days=\"3\" x-tvg-url=\"http://e.example/g.xml\"\n\
             #EXTINF:-1 tvg-id=\"a\" catchup-type=\"default\" catchup-source=\"http://cdn.example/a/{utc}/{duration}.ts?token=sekrit\" catchup-days=\"7\",قناة أ\n\
             http://cdn.example/live/a.m3u8\n\
             #EXTINF:-1 tvg-id=\"b\",قناة ب\n\
             http://cdn.example/live/b.m3u8\n",
        );
        let a = &pl.channels[0];
        assert_eq!(a.catchup_days, Some(7));
        assert_eq!(a.catchup_type.as_deref(), Some("default"));
        assert!(a.catchup_source.as_deref().unwrap().contains("{utc}"));
        // Header defaults reach channels without their own attrs.
        let b = &pl.channels[1];
        assert_eq!(b.catchup_days, Some(3));
        assert_eq!(b.catchup_type.as_deref(), Some("shift"));
        // The source template may carry a token: never serialized,
        // never in Debug.
        let json = serde_json::to_string(&pl).unwrap();
        assert!(!json.contains("sekrit"), "{json}");
        assert!(!json.contains("catchup-source"));
        assert!(!format!("{a:?}").contains("sekrit"));
        assert!(a.has_catchup() && b.has_catchup());
    }

    #[test]
    fn m3u_catchup_url_schemes() {
        let (start, end, now) = (1_700_000_000, 1_700_003_600, 1_700_100_000);
        let mut ch = Channel::new("m3u:1", "قناة");
        ch.url = Some("http://cdn.example/live/index.m3u8?tok=x".into());
        // No declaration -> no invented URL.
        assert_eq!(m3u_catchup_url(&ch, start, end, now), None);
        // Template (default).
        ch.catchup_source =
            Some("http://cdn.example/arch/{utc}-{end}-{duration}.ts".into());
        assert_eq!(
            m3u_catchup_url(&ch, start, end, now).unwrap(),
            "http://cdn.example/arch/1700000000-1700003600-3600.ts"
        );
        // Append.
        ch.catchup_type = Some("append".into());
        ch.catchup_source = Some("?utc={start}&lutc={now}".into());
        assert_eq!(
            m3u_catchup_url(&ch, start, end, now).unwrap(),
            "http://cdn.example/live/index.m3u8?tok=x?utc=1700000000&lutc=1700100000"
        );
        // Shift.
        ch.catchup_type = Some("shift".into());
        ch.catchup_source = None;
        ch.url = Some("http://cdn.example/live/a.ts".into());
        assert_eq!(
            m3u_catchup_url(&ch, start, end, now).unwrap(),
            "http://cdn.example/live/a.ts?utc=1700000000&lutc=1700100000"
        );
        // Flussonic.
        ch.catchup_type = Some("flussonic".into());
        ch.url = Some("http://cdn.example/ch/index.m3u8".into());
        assert_eq!(
            m3u_catchup_url(&ch, start, end, now).unwrap(),
            "http://cdn.example/ch/archive-1700000000-3600.m3u8"
        );
        // XC derived from the live path.
        ch.catchup_type = Some("xc".into());
        ch.url = Some("http://h.example:8080/live/u/p/42.ts".into());
        let url = m3u_catchup_url(&ch, start, end, now).unwrap();
        assert!(url.starts_with("http://h.example:8080/timeshift/u/p/60/"), "{url}");
        assert!(url.ends_with("/42.ts"), "{url}");
        // Future programme -> None.
        assert_eq!(m3u_catchup_url(&ch, now + 60, now + 3600, now), None);
    }

    #[test]
    fn xtream_timeshift_ladder_and_panel_offset() {
        let cfg = XtreamConfig::new("http://h.example:8080", "u", "p").unwrap();
        // 2023-11-14 22:13:20 UTC; panel at +03:00.
        let start = 1_700_000_000;
        let urls = cfg.timeshift_urls(42, start, start + 3600, "ts", 3 * 3600);
        assert_eq!(
            urls[0],
            "http://h.example:8080/timeshift/u/p/60/2023-11-15:01-13/42.ts"
        );
        assert!(urls[1].ends_with("/42.m3u8"), "{}", urls[1]);
        assert!(urls[2].contains("/2023-11-14:22-13/"), "{}", urls[2]);
        assert!(urls[3].contains("streaming/timeshift.php"), "{}", urls[3]);
        // Simple-table URL carries the action, never logged.
        assert!(cfg.simple_epg_url(42).contains("get_simple_data_table"));
        // Panel offset: naive wall clock 3h ahead of UTC, rounded
        // to the quarter hour and clamped.
        assert_eq!(
            panel_clock_offset_secs(Some(start + 3 * 3600 + 120), start),
            3 * 3600
        );
        assert_eq!(panel_clock_offset_secs(None, start), 0);
        assert_eq!(
            panel_clock_offset_secs(Some(start + 99 * 3600), start),
            14 * 3600
        );
        // Civil round-trip.
        assert_eq!(unix_to_civil_utc(start), (2023, 11, 14, 22, 13, 20));
        assert_eq!(format_timeshift_stamp(start), "2023-11-14:22-13");
    }

    #[test]
    fn xtream_simple_epg_has_archive_and_account_server_clock() {
        let v = json!({"epg_listings": [
            {"title": "T2xk", "description": "RGVzYw==", "start_timestamp": 1700000000,
             "stop_timestamp": 1700003600, "has_archive": 1},
            {"title": "T2xk", "description": "RGVzYw==", "start_timestamp": 1700000000,
             "stop_timestamp": 1700003600, "has_archive": 1},
            {"title": "TmV3", "start_timestamp": 1700003600,
             "stop_timestamp": 1700007200, "has_archive": 0}
        ]});
        let programs = parse_xtream_simple_epg(&v, "ch1");
        assert_eq!(programs.len(), 2); // deduped
        assert_eq!(programs[0].title, "Old");
        assert!(programs[0].has_archive);
        assert!(!programs[1].has_archive);

        let account = parse_xtream_account(&json!({
            "user_info": {"auth": 1, "status": "Active", "exp_date": "1893456000",
                          "max_connections": "2", "active_cons": 1},
            "server_info": {"time_now": "2026-12-14 15:00:00",
                            "timestamp_now": 1797253200, "timezone": "Asia/Riyadh"}
        }))
        .unwrap();
        assert_eq!(account.server_timezone.as_deref(), Some("Asia/Riyadh"));
        assert_eq!(account.server_time_unix, Some(1797253200));
        // Naive 15:00 read as UTC minus local noon UTC = +3h.
        let noon_utc = naive_datetime_to_unix("2026-12-14 12:00:00").unwrap();
        assert_eq!(account.panel_offset_secs(noon_utc), 3 * 3600);
    }

    #[test]
    fn stalker_epg_requests_and_parsers() {
        let sc = StalkerConfig::new("http://portal.example", "00:1A:79:00:00:01").unwrap();
        let session = StalkerSession { token: "tok".into(), random: None };
        let info = sc.epg_info_request(&session, 48);
        assert!(info.url.contains("action=get_epg_info"), "{}", info.url);
        assert!(info.url.contains("period=48"));
        let short = sc.short_epg_request(&session, "123", 50);
        assert!(short.url.contains("action=get_short_epg"));
        assert!(short.url.contains("ch_id=123"));
        // Token/MAC never in Debug.
        assert!(!format!("{info:?}").contains("tok"));

        let v = json!({"js": {"data": {"123": [
            {"name": "قديم", "descr": "وصف", "start_timestamp": 1700000000,
             "stop_timestamp": 1700003600, "tv_archive": 1},
            {"name": "تالف", "start": "bad", "end": "bad"}
        ], "124": [
            {"name": "آخر", "start": "2023-11-14 23:13:20", "end": "2023-11-15 00:13:20"}
        ]}}});
        let programs = parse_stalker_epg_info(&v);
        assert_eq!(programs.len(), 2);
        let old = programs.iter().find(|p| p.channel_id == "123").unwrap();
        assert!(old.has_archive);
        assert_eq!(old.description.as_deref(), Some("وصف"));

        let short_v = json!({"js": {"data": [
            {"name": "الآن", "start_timestamp": 1700003600, "stop_timestamp": 1700007200}
        ]}});
        let programs = parse_stalker_short_epg(&short_v, "123");
        assert_eq!(programs.len(), 1);
        assert_eq!(programs[0].channel_id, "123");
    }

    #[test]
    fn channel_sort_indices_stable() {
        let mut channels = vec![
            Channel::new("a", "ب قناة"),
            Channel::new("b", "أ قناة"),
            Channel::new("c", "ج قناة"),
        ];
        channels[0].number = Some(30);
        channels[1].number = None;
        channels[2].number = Some(10);
        let mut idx = vec![0, 1, 2];
        sort_channel_indices(&channels, &mut idx, ChannelSort::Provider);
        assert_eq!(idx, [0, 1, 2]);
        sort_channel_indices(&channels, &mut idx, ChannelSort::Number);
        assert_eq!(idx, [2, 0, 1]); // unnumbered last
        let mut idx = vec![0, 1, 2];
        sort_channel_indices(&channels, &mut idx, ChannelSort::Name);
        assert_eq!(idx, [1, 0, 2]);
        assert_eq!(ChannelSort::from_key("name"), ChannelSort::Name);
        assert_eq!(ChannelSort::Provider.next(), ChannelSort::Number);
    }
    #[test]
    fn xtream_archive_flag_without_declared_days_still_offers_catchup() {
        let cfg = XtreamConfig::new("http://h.example:8080", "u", "p").unwrap();
        let v = json!([
            {"stream_id": 1, "name": "أرشيف بلا أيام", "tv_archive": 1},
            {"stream_id": 2, "name": "بلا أرشيف", "tv_archive": 0},
            {"stream_id": 3, "name": "أرشيف بأيام", "tv_archive": 1, "tv_archive_duration": 7}
        ]);
        let channels = parse_xtream_live_streams(&v, Some(&cfg), "ts", &[]);
        assert!(channels[0].has_catchup());
        assert_eq!(channels[0].catchup_days, None);
        assert!(!channels[1].has_catchup());
        assert_eq!(channels[2].catchup_days, Some(7));
        // Typed-bytes path agrees.
        let bytes = serde_json::to_vec(&v).unwrap();
        let typed = parse_xtream_live_streams_bytes(&bytes, Some(&cfg), "ts", &[]).unwrap();
        assert!(typed[0].has_catchup());
        assert!(!typed[1].has_catchup());
        // Archive-only filter keeps exactly the archive channels.
        let playlist = Playlist::new("p", "p", PlaylistKind::Xtream, channels);
        let filtered = filter_channels(&playlist, None, None, "", true);
        assert_eq!(filtered.len(), 2);
    }

    #[test]
    fn m3u_keeps_every_epg_source() {
        let text = "#EXTM3U url-tvg=\"http://a.example/g.xml,http://b.example/g.xml.gz\" x-tvg-url=\"http://c.example/g.xml\"\n\
                    #EXTINF:-1 tvg-id=\"ch1\",قناة\nhttp://h.example/1.ts\n";
        let playlist = parse_m3u(text);
        assert_eq!(playlist.epg_urls.len(), 3);
        assert_eq!(
            playlist.epg_url.as_deref(),
            Some("http://a.example/g.xml")
        );
        // URLs are secret-bearing: never in Debug, never serialized.
        assert!(!format!("{playlist:?}").contains("a.example/g.xml"));
        let saved = serde_json::to_string(&playlist).unwrap();
        assert!(!saved.contains("g.xml"));
    }

    #[test]
    fn xtream_vod_and_series_parse_and_urls() {
        let cfg = XtreamConfig::new("http://h.example:8080", "u", "p").unwrap();
        assert!(cfg.vod_streams_url(None).contains("action=get_vod_streams"));
        assert!(cfg.series_info_url("9").contains("action=get_series_info"));
        let categories = parse_xtream_categories(&json!([
            {"category_id": "5", "category_name": "أكشن"}
        ]));
        let movies = parse_xtream_vod_streams(
            &json!([{
                "stream_id": 42, "name": "فيلم", "category_id": "5",
                "stream_icon": "http://img.example/p.jpg",
                "container_extension": "mkv", "rating": "8.25",
                "release_date": "2024-05-01"
            }]),
            Some(&cfg),
            &categories,
        );
        assert_eq!(movies.len(), 1);
        assert_eq!(movies[0].group.as_deref(), Some("أكشن"));
        assert_eq!(movies[0].year.as_deref(), Some("2024"));
        assert_eq!(movies[0].rating.as_deref(), Some("8.2"));
        assert!(movies[0].url.as_deref().unwrap().ends_with("/42.mkv"));
        // Secret URL never serializes or debugs.
        assert!(!serde_json::to_string(&movies[0]).unwrap().contains("/movie/"));
        assert!(!format!("{:?}", movies[0]).contains("/movie/"));

        let enriched = parse_xtream_vod_info(
            &json!({
                "info": {"plot": "نبذة", "movie_image": "http://img.example/big.jpg"},
                "movie_data": {"container_extension": "mp4"}
            }),
            movies[0].clone(),
            Some(&cfg),
        );
        assert_eq!(enriched.plot.as_deref(), Some("نبذة"));
        assert!(enriched.url.as_deref().unwrap().ends_with("/42.mp4"));

        let series = parse_xtream_series_list(
            &json!([{"series_id": 9, "name": "مسلسل", "category_id": "5", "cover": "http://img.example/s.jpg"}]),
            &categories,
        );
        assert_eq!(series[0].kind, VodKind::Series);
        let (item, episodes) = parse_xtream_series_info(
            &json!({
                "info": {"plot": "قصة"},
                "episodes": {
                    "2": [{"id": "202", "episode_num": 1, "title": "عودة", "container_extension": "mp4"}],
                    "1": [
                        {"id": "101", "episode_num": 1, "title": "بداية", "container_extension": "mkv"},
                        {"id": "102", "episode_num": 2, "title": "ثانية"}
                    ]
                }
            }),
            series[0].clone(),
            Some(&cfg),
        );
        assert_eq!(item.plot.as_deref(), Some("قصة"));
        assert_eq!(episodes.len(), 3);
        assert_eq!((episodes[0].season, episodes[0].number), (1, 1));
        assert!(episodes[0].url.as_deref().unwrap().contains("/series/"));
        assert!(!serde_json::to_string(&episodes[0]).unwrap().contains("/series/"));
    }


    #[test]
    fn xtream_vod_shape_variants_and_typed_bytes() {
        let cfg = XtreamConfig::new("http://h.example:8080", "u", "p").unwrap();
        // Object-map + id fallback (silent-empty before).
        let movies = parse_xtream_vod_streams(
            &json!({"42": {"id": 42, "name": "فيلم", "container_extension": "mkv"}}),
            Some(&cfg), &[],
        );
        assert_eq!(movies.len(), 1);
        let series = parse_xtream_series_list(
            &json!({"result": [{"id": 9, "name": "مسلسل"}]}), &[],
        );
        assert_eq!(series.len(), 1);
        // Typed bytes: wrapper + fat unknown fields skipped.
        let body = br#"{"data":[{"stream_id":"7","name":"M","category_id":5,"cast":"x","backdrop_path":["a"],"container_extension":"mp4"}]}"#;
        let items = parse_xtream_vod_bytes(body, VodKind::Movie, Some(&cfg), &[]).unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].url.as_deref().unwrap().ends_with("/7.mp4"));
        let body = br#"[{"series_id":3,"name":"S","cover":"http://i/s.jpg","plot":"p"}]"#;
        let items = parse_xtream_vod_bytes(body, VodKind::Series, Some(&cfg), &[]).unwrap();
        assert_eq!(items[0].kind, VodKind::Series);
        // Auth wrapper is not a typed section.
        assert!(parse_xtream_vod_bytes(br#"{"user_info":{"auth":0}}"#, VodKind::Movie, Some(&cfg), &[]).is_none());
    }

    #[test]
    fn stalker_vod_series_and_episodes_parse() {
        let sc = StalkerConfig::new("http://portal.example/c/", "00:1A:79:00:00:01").unwrap();
        let session = StalkerSession {
            token: "tok".into(),
            random: None,
        };
        let req = sc.vod_ordered_list_request(&session, Some("*"), None, 2);
        assert!(req.url.contains("type=vod"));
        assert!(req.url.contains("p=2"));
        let link = sc.create_link_typed_request(&session, "vod", "ffmpeg http://x/y", "3");
        assert!(link.url.contains("series=3"));
        assert!(!format!("{link:?}").contains("tok"));

        let items = parse_stalker_vod_items(
            &json!({"js": {"data": [
                {"id": "10", "name": "فيلم بوابة", "is_series": 0,
                 "cmd": "ffmpeg http://cdn.example/m.mp4", "use_http_tmp_link": 1,
                 "screenshot_uri": "/shots/m.jpg", "category_id": "3"},
                {"id": "11", "name": "مسلسل بوابة", "is_series": 1,
                 "cmd": "ffmpeg http://cdn.example/s", "category_id": "3"}
            ], "total_items": 2, "max_page_items": 14}}),
            Some(&sc),
            &[],
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, VodKind::Movie);
        // Temporary link: cmd kept for fresh create_link, no URL.
        assert!(items[0].url.is_none());
        assert!(items[0].resolve_cmd.is_some());
        assert!(items[0]
            .poster_url
            .as_deref()
            .unwrap()
            .starts_with("http://portal.example/"));
        assert_eq!(items[1].kind, VodKind::Series);

        let episodes = parse_stalker_episodes(
            &json!({"js": {"data": [
                {"id": "11", "name": "الموسم الأول", "season_id": 1,
                 "cmd": "ffmpeg http://cdn.example/s", "series": [1, 2, 3]}
            ]}}),
            &items[1],
        );
        assert_eq!(episodes.len(), 3);
        assert_eq!(episodes[1].series_param.as_deref(), Some("2"));
        assert!(episodes[1].resolve_cmd.is_some());
        assert!(!serde_json::to_string(&episodes[1]).unwrap().contains("cdn.example"));
    }

    #[test]
    fn vod_filter_search_group_favorites() {
        let mut a = VodItem::new("xtream-vod:1", VodKind::Movie, "ليلة الأكشن");
        a.group_id = Some("5".into());
        a.group = Some("أكشن".into());
        let mut b = VodItem::new("xtream-vod:2", VodKind::Movie, "دراما هادئة");
        b.group_id = Some("6".into());
        let items = vec![a, b];
        assert_eq!(filter_vod_indices(&items, Some("5"), None, "p", ""), vec![0]);
        assert_eq!(filter_vod_indices(&items, None, None, "p", "اكشن"), vec![0]);
        let mut favorites = Favorites::default();
        favorites.toggle("p", "xtream-vod:2");
        assert_eq!(
            filter_vod_indices(&items, None, Some(&favorites), "p", ""),
            vec![1]
        );
        let groups = vod_groups(
            &items,
            &[Group {
                id: "5".into(),
                name: "أكشن".into(),
                channel_count: 0,
            }],
        );
        assert_eq!(groups[0].channel_count, 1);
    }

    /// Regression fixture at the owner's real scale: 20,464
    /// channels in 263 groups. Parse + group + filter + search
    /// must stay correct and bounded (the 20k crash class).
    #[test]
    fn fixture_20464_channels_263_groups() {
        let cfg = XtreamConfig::new("http://h.example:8080", "u", "p").unwrap();
        let categories_json: Vec<serde_json::Value> = (0..263)
            .map(|g| json!({"category_id": g.to_string(), "category_name": format!("مجموعة {g}")}))
            .collect();
        let categories = parse_xtream_categories(&json!(categories_json));
        assert_eq!(categories.len(), 263);
        let mut body = String::from("[");
        for i in 0..20_464usize {
            if i > 0 {
                body.push(',');
            }
            body.push_str(&format!(
                "{{\"stream_id\":{},\"name\":\"قناة {}\",\"category_id\":\"{}\",\"num\":{},\"tv_archive\":{},\"tv_archive_duration\":{}}}",
                i + 1,
                i,
                i % 263,
                i + 1,
                if i % 3 == 0 { 1 } else { 0 },
                if i % 9 == 0 { 7 } else { 0 }
            ));
        }
        body.push(']');
        let started = std::time::Instant::now();
        let channels =
            parse_xtream_live_streams_bytes(body.as_bytes(), Some(&cfg), "ts", &categories)
                .expect("typed parse");
        let parse_ms = started.elapsed().as_millis();
        assert_eq!(channels.len(), 20_464);
        let playlist = xtream_playlist_from_channels("p", "p", &cfg, categories, channels);
        assert_eq!(playlist.groups.len(), 263);
        assert_eq!(
            playlist.groups.iter().map(|g| g.channel_count).sum::<usize>(),
            20_464
        );
        // Archive flag without declared days (i%3==0, i%9!=0) counts.
        let archive = filter_channels(&playlist, None, None, "", true);
        assert_eq!(archive.len(), (0..20_464usize).filter(|i| i % 3 == 0).count());
        let found = filter_channels(&playlist, None, None, "قناة 20463", false);
        assert_eq!(found.len(), 1);
        // Generous bound: catches quadratic regressions, not CI noise.
        assert!(parse_ms < 10_000, "parse took {parse_ms}ms");
    }
}
