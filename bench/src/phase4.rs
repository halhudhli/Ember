//! EMBER Phase 4 integration logic: network fetching on top of the
//! pure `crate::iptv` (M3U / Xtream / Stalker / XMLTV / health
//! policy) and `crate::upcoming` (countdown items, AniList) modules.
//!
//! Everything here is blocking and must run on a worker thread,
//! never the UI thread. Secrets (playlist passwords, MAC, stream
//! URLs, EPG URLs, TMDB key) are never logged and never appear in
//! errors or `Debug` output; errors are Arabic strings for the UI.
//!
//! HTTP plumbing: `core::get_json_timeout` covers Xtream/Stalker
//! JSON and `core::tmdb_get` / `core::tmdb_resolve` cover TMDB.
//! `core` has no text GET, no POST and no raw-status probe
//! (`get_bytes` is an 8s image fetch), so those three live here on
//! a private pooled `ureq` agent mirroring core's configuration.
//! Caps: M3U 32 MiB, Xtream live-streams JSON 32 MiB, XMLTV
//! 64 MiB, other JSON 4 MiB, AniList 4 MiB, health probe body
//! discarded after 1 KiB. [`fetch_playlist_fast`] returns channels
//! without waiting for the guide (parallel thread, pruned/capped);
//! [`fetch_playlist`] is the waiting compatibility wrapper.
//! A `.gz` XMLTV *file* body is inflated by `iptv::gunzip_capped`
//! (output-capped, no flate2 dependency); `Content-Encoding: gzip`
//! is handled by ureq. M3U/XMLTV text is decoded lossy UTF-8 (legacy cp1256
//! playlists will show replacement characters in names).
//!
//! The caller owns persistence: [`PlaylistConfig`] is serde for
//! the encrypted store only — never write it to plain disk.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::core::{now_unix, tmdb_get, tmdb_resolve, CoreError, Secret};
use crate::policy::{self, LoadStage, StageOutcome, StageTimings};
use crate::iptv::{self, Channel, EpgProgram, Playlist, PlaylistKind};
use crate::upcoming::{
    self, anime_season_for_date, civil_date_at, episode_type_is_finale, is_season_finale,
    parse_anilist_seasonal, AnilistTitle, AnimeSeason, CivilDate, CountdownItem,
};

/// EPG guide keyed by guide channel id (`tvg-id` /
/// `epg_channel_id` / XMLTV channel id). Each list is sorted by
/// start and pruned to the rolling [now-6h, now+48h] window.
pub type EpgGuide = HashMap<String, Vec<EpgProgram>>;

/// One library entry for [`fetch_upcoming`]:
/// `(kind, id, name, poster)` where kind is `"movie"`/`"series"`
/// ( `"tv"` tolerated) and id is `"tt…"` or `"tmdb:<id>"`.
pub type UpcomingLibraryItem = (String, String, String, Option<String>);

pub const M3U_CAP: usize = 32 * 1024 * 1024;
pub const XTREAM_STREAMS_CAP: usize = 32 * 1024 * 1024;
/// VOD/series sections are far fatter than live (icons, plots,
/// cast): a big panel's movies JSON easily exceeds the live cap.
/// Typed parsing keeps the bigger cap memory-safe.
pub const XTREAM_VOD_CAP: usize = 128 * 1024 * 1024;
/// Xtream panels commonly whitelist player user-agents on /live/
/// and 403 browsers; catalog APIs accept anyone. Default stream
/// requests to a player UA unless the owner set one per playlist.
pub const IPTV_PLAYER_UA: &str = "VLC/3.0.20 LibVLC/3.0.20";
pub const XMLTV_CAP: usize = 64 * 1024 * 1024;
pub const JSON_CAP: usize = 4 * 1024 * 1024;
/// Saudi Arabia fixed offset; EMBER's home timezone for labels.
pub const SA_TZ_OFFSET_SECS: i64 = 3 * 3600;
/// Ceiling on library titles checked per `fetch_upcoming` call so
/// a huge library cannot hammer TMDB; first entries win.
pub const MAX_UPCOMING_TITLES: usize = 1000;

// ------------------------------------------------------------ config

/// One user-added playlist. Stored encrypted by the caller.
/// `url` is the M3U link / Xtream base / Stalker portal URL;
/// `username`+`password` are Xtream-only, `mac` Stalker-only.
/// `health_opt_in` defaults off (PLAN.md: health checks opt-in
/// per playlist; see `iptv::HealthPolicy` / `HealthChecker`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistConfig {
    pub id: String,
    pub name: String,
    pub kind: PlaylistKind,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub mac: String,
    #[serde(default)]
    pub health_opt_in: bool,
    /// Per-playlist User-Agent ("" = EMBER default). Applied to
    /// fetches and to playback headers.
    #[serde(default)]
    pub user_agent: String,
    /// Per-playlist DNS choice key ("" system, else server IP;
    /// see `policy::DnsChoice`). Applied to Rust fetches via a
    /// custom ureq resolver; mpv playback keeps system DNS.
    #[serde(default)]
    pub dns: String,
    /// Extra XMLTV guide URL tried alongside the advertised
    /// sources. May embed credentials: encrypted store only,
    /// host-only in Debug.
    #[serde(default)]
    pub extra_epg_url: String,
    /// Manual EPG offset, minutes (30-min steps, ±12h).
    #[serde(default)]
    pub epg_offset_min: i32,
    /// Guide regions kept (`"SA,EG"`; "" = all).
    #[serde(default)]
    pub epg_regions: String,
    /// Manual EPG mapping: channel id -> guide channel key.
    /// Non-secret (ids/names only), persisted with the config.
    #[serde(default)]
    pub epg_mapping: HashMap<String, String>,
    /// Catch-up time correction, minutes (30-min steps, ±4h).
    #[serde(default)]
    pub catchup_correction_min: i32,
    /// Prefer m3u8 for catch-up (seekable), TS fallback ladder.
    #[serde(default = "default_true")]
    pub prefer_m3u8_catchup: bool,
    /// Background auto-refresh interval, hours (0 = manual).
    #[serde(default)]
    pub auto_refresh_hours: u32,
}

fn default_true() -> bool {
    true
}

impl PlaylistConfig {
    fn base(
        id: impl Into<String>,
        name: impl Into<String>,
        kind: PlaylistKind,
        url: impl Into<String>,
    ) -> Self {
        PlaylistConfig {
            id: id.into(),
            name: name.into(),
            kind,
            url: url.into(),
            username: String::new(),
            password: String::new(),
            mac: String::new(),
            health_opt_in: false,
            user_agent: String::new(),
            dns: String::new(),
            extra_epg_url: String::new(),
            epg_offset_min: 0,
            epg_regions: String::new(),
            epg_mapping: HashMap::new(),
            catchup_correction_min: 0,
            prefer_m3u8_catchup: true,
            auto_refresh_hours: 0,
        }
    }
    pub fn new_m3u(id: impl Into<String>, name: impl Into<String>, url: impl Into<String>) -> Self {
        PlaylistConfig::base(id, name, PlaylistKind::M3u, url)
    }
    pub fn new_xtream(
        id: impl Into<String>,
        name: impl Into<String>,
        url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        let mut config = PlaylistConfig::base(id, name, PlaylistKind::Xtream, url);
        config.username = username.into();
        config.password = password.into();
        config
    }
    pub fn new_stalker(
        id: impl Into<String>,
        name: impl Into<String>,
        url: impl Into<String>,
        mac: impl Into<String>,
    ) -> Self {
        let mut config = PlaylistConfig::base(id, name, PlaylistKind::Stalker, url);
        config.mac = mac.into();
        config
    }

    /// Smart-paste normalization: whatever was pasted into `url`
    /// (Xtream `get.php` link in the M3U field, portal+MAC in one
    /// string, bare `host:port`, `user:pass@host`, scheme-less
    /// link) is split into kind/url/username/password/mac, filling
    /// only fields that are empty. Call before saving so the stored
    /// config is canonical; fetching normalizes again regardless.
    pub fn normalized(&self) -> PlaylistConfig {
        let mut out = self.clone();
        let Some(parsed) = iptv::parse_pasted_source(&self.url) else {
            return out;
        };
        // Adopt a detected kind only on positive evidence, so a
        // bare host typed into the Stalker field stays Stalker.
        let adopt = match parsed.kind {
            PlaylistKind::Xtream => {
                self.kind == PlaylistKind::Xtream || parsed.has_credentials()
            }
            PlaylistKind::Stalker => {
                self.kind == PlaylistKind::Stalker || parsed.mac.is_some()
            }
            PlaylistKind::M3u => self.kind == PlaylistKind::M3u,
        };
        if !adopt && parsed.endpoint.is_none() && parsed.path_prefix.is_empty() {
            // Bare host typed into another kind's field: keep the
            // chosen kind, still canonicalize the URL.
            out.url = parsed.base_url.clone();
        }
        if adopt {
            out.kind = parsed.kind;
            out.url = match parsed.kind {
                PlaylistKind::Xtream => parsed.base_url.clone(),
                PlaylistKind::Stalker | PlaylistKind::M3u => {
                    parsed.url.clone().unwrap_or_else(|| parsed.base_url.clone())
                }
            };
            if out.username.trim().is_empty() {
                if let Some(u) = parsed.username {
                    out.username = u;
                }
            }
            if out.password.is_empty() {
                if let Some(pw) = parsed.password {
                    out.password = pw;
                }
            }
            if out.mac.trim().is_empty() {
                if let Some(mac) = parsed.mac {
                    out.mac = mac;
                }
            }
        }
        out
    }

    /// Validate shape before saving/fetching. Arabic error, no
    /// secret echoed. Runs on the smart-paste-normalized config,
    /// so scheme-less hosts and credential-bearing links validate.
    pub fn validate(&self) -> Result<(), String> {
        if self.url.trim().is_empty() {
            return Err("أدخل رابط الخادم أولًا".into());
        }
        let cfg = self.normalized();
        match cfg.kind {
            PlaylistKind::M3u => {
                if iptv::parse_pasted_source(&cfg.url)
                    .is_some_and(|p| p.kind == PlaylistKind::M3u)
                {
                    Ok(())
                } else {
                    Err(iptv::IptvError::InvalidUrl.arabic())
                }
            }
            PlaylistKind::Xtream => iptv::XtreamConfig::new(&cfg.url, &cfg.username, &cfg.password)
                .map(|_| ())
                .map_err(|e| e.arabic()),
            PlaylistKind::Stalker => iptv::StalkerConfig::new(&cfg.url, &cfg.mac)
                .map(|_| ())
                .map_err(|e| e.arabic()),
        }
    }
}

impl fmt::Debug for PlaylistConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let present = |s: &str| if s.is_empty() { "" } else { "\u{2022}\u{2022}\u{2022}" };
        f.debug_struct("PlaylistConfig")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("url", &iptv::redact_url_host(&self.url))
            .field("username", &present(&self.username))
            .field("password", &present(&self.password))
            .field("mac", &present(&self.mac))
            .field("health_opt_in", &self.health_opt_in)
            .field("user_agent_len", &self.user_agent.len())
            .field("dns", &self.dns)
            .field(
                "extra_epg_url",
                &iptv::redact_url_host(&self.extra_epg_url),
            )
            .field("epg_offset_min", &self.epg_offset_min)
            .field("epg_regions", &self.epg_regions)
            .field("epg_mapping", &self.epg_mapping.len())
            .field("catchup_correction_min", &self.catchup_correction_min)
            .field("prefer_m3u8_catchup", &self.prefer_m3u8_catchup)
            .field("auto_refresh_hours", &self.auto_refresh_hours)
            .finish()
    }
}

// ------------------------------------------------------- HTTP helpers

fn is_http_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && url.split("://").nth(1).is_some_and(|rest| {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            !host.is_empty() && !host.chars().any(|c| c.is_whitespace())
        })
}

fn arabic_http_error(status: u16) -> String {
    match status {
        401 | 403 => "رفض المزود بيانات الدخول أو الوصول".into(),
        404 => "لم يُعثر على الرابط لدى المزود (404)".into(),
        429 => "طلبات كثيرة الآن. انتظر قليلًا ثم حاول مجددًا".into(),
        451 => "المحتوى غير متاح في منطقتك لدى هذا المزود".into(),
        s => format!("خطأ من الخادم ({s}). حاول مجددًا"),
    }
}

fn arabic_network_error() -> String {
    "تعذّر الاتصال بالمزود. تحقق من الاتصال والرابط ثم حاول مجددًا".into()
}

/// Map a core error in an IPTV context (core's own Arabic for 401
/// talks about the Nuvio session, which is wrong here).
fn map_core_error(e: CoreError) -> String {
    match e {
        CoreError::Network => arabic_network_error(),
        CoreError::RateLimited { retry_after_secs } => {
            format!("طلبات كثيرة الآن. حاول بعد {retry_after_secs} ثانية")
        }
        CoreError::SessionInvalid | CoreError::InvalidCredentials => {
            "رفض المزود بيانات الدخول. تحقق منها وحاول مجددًا".into()
        }
        CoreError::Server { status } => arabic_http_error(status),
        CoreError::Contract("response-too-large") => {
            "رد المزود أكبر من الحد المسموح. لا يمكن تحميل هذه القائمة".into()
        }
        _ => "رد غير متوقع من مزود القنوات. حاول مجددًا".into(),
    }
}

/// Per-playlist fetch options carried on the worker thread
/// (thread-local, set by [`with_fetch_options`] at every public
/// entry point and inside spawned guide threads). This is how a
/// playlist's User-Agent / DNS / EPG offset / regions reach the
/// shared HTTP helpers without threading a config through every
/// call — the helpers below are only ever called under it or
/// with defaults.
#[derive(Clone, Default)]
pub struct FetchOptions {
    pub user_agent: String,
    pub dns: policy::DnsChoice,
    pub epg_offset_min: i32,
    pub epg_regions: String,
}

impl FetchOptions {
    pub fn from_config(config: &PlaylistConfig) -> Self {
        FetchOptions {
            user_agent: config.user_agent.trim().to_string(),
            dns: policy::DnsChoice::from_key(&config.dns),
            epg_offset_min: policy::clamp_epg_offset(config.epg_offset_min),
            epg_regions: config.epg_regions.clone(),
        }
    }
}

thread_local! {
    static FETCH_OPTIONS: std::cell::RefCell<FetchOptions> =
        const { std::cell::RefCell::new(FetchOptions {
            user_agent: String::new(),
            dns: policy::DnsChoice::System,
            epg_offset_min: 0,
            epg_regions: String::new(),
        }) };
}

pub fn with_fetch_options<T>(config: &PlaylistConfig, f: impl FnOnce() -> T) -> T {
    let options = FetchOptions::from_config(config);
    FETCH_OPTIONS.with(|cell| {
        let previous = cell.replace(options);
        let out = f();
        cell.replace(previous);
        out
    })
}

fn current_options() -> FetchOptions {
    FETCH_OPTIONS.with(|cell| cell.borrow().clone())
}

/// Plain-DNS resolver for a chosen DNS server (UDP/53, A+AAAA).
/// Falls back to the system resolver on any failure so a bad
/// choice degrades to normal behaviour instead of no network.
/// Used only for Rust fetches; mpv keeps the system resolver.
#[derive(Debug)]
struct CustomDnsResolver {
    server: std::net::IpAddr,
}

impl CustomDnsResolver {
    fn query(&self, host: &str, qtype: u16) -> Vec<std::net::IpAddr> {
        use std::net::UdpSocket;
        let Some(packet) = policy::dns_query_packet(0x4542, host, qtype) else {
            return Vec::new();
        };
        let bind: std::net::SocketAddr = if self.server.is_ipv6() {
            "[::]:0".parse().unwrap()
        } else {
            "0.0.0.0:0".parse().unwrap()
        };
        let Ok(socket) = UdpSocket::bind(bind) else {
            return Vec::new();
        };
        let _ = socket.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = socket.set_write_timeout(Some(Duration::from_secs(3)));
        if socket
            .send_to(&packet, std::net::SocketAddr::new(self.server, 53))
            .is_err()
        {
            return Vec::new();
        }
        let mut buf = [0u8; 2048];
        match socket.recv(&mut buf) {
            Ok(n) => policy::dns_response_addrs(&buf[..n]),
            Err(_) => Vec::new(),
        }
    }
}

impl ureq::unversioned::resolver::Resolver for CustomDnsResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let authority = uri
            .authority()
            .ok_or(ureq::Error::HostNotFound)?;
        let host = authority.host();
        let port = authority
            .port_u16()
            .or_else(|| match uri.scheme_str() {
                Some("https") => Some(443),
                Some("http") => Some(80),
                _ => None,
            })
            .ok_or(ureq::Error::HostNotFound)?;
        // IP literals need no DNS at all.
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            let mut result = self.empty();
            result.push(std::net::SocketAddr::new(ip, port));
            return Ok(result);
        }
        let mut addrs = self.query(host, 1);
        addrs.extend(self.query(host, 28));
        if addrs.is_empty() {
            // Honest fallback: system resolver, same as default.
            return ureq::unversioned::resolver::DefaultResolver::default()
                .resolve(uri, config, timeout);
        }
        let mut result = self.empty();
        for ip in addrs.into_iter().take(16) {
            result.push(std::net::SocketAddr::new(ip, port));
        }
        Ok(result)
    }
}

/// Pooled agent for the current thread's fetch options, cached
/// per (user-agent, DNS) pair. Text/POST/probe/VOD/guide all go
/// through here so per-playlist options apply everywhere.
fn agent() -> ureq::Agent {
    use std::sync::OnceLock;
    static AGENTS: OnceLock<Mutex<HashMap<(String, &'static str), ureq::Agent>>> =
        OnceLock::new();
    let options = current_options();
    let key = (options.user_agent.clone(), options.dns.key());
    let agents = AGENTS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = agents.lock() {
        if let Some(agent) = map.get(&key) {
            return agent.clone();
        }
    }
    let ua = if options.user_agent.is_empty() {
        crate::core::USER_AGENT.to_string()
    } else {
        options.user_agent.clone()
    };
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_resolve(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(20)))
        .max_idle_connections(16)
        .max_idle_connections_per_host(4)
        .user_agent(&ua)
        .http_status_as_error(false)
        .build();
    let agent = match options.dns.server() {
        Some(server) => ureq::Agent::with_parts(
            config,
            ureq::unversioned::transport::DefaultConnector::default(),
            CustomDnsResolver { server },
        ),
        None => ureq::Agent::new_with_config(config),
    };
    if let Ok(mut map) = agents.lock() {
        // Bounded cache: a handful of playlists, not a leak.
        if map.len() >= 16 {
            map.clear();
        }
        map.insert(key, agent.clone());
    }
    agent
}

/// Time a separate DNS lookup for the perf lab (ureq does not
/// expose its own resolve/connect/TTFB split; this measures
/// the resolver honestly and labels it as such).
fn measure_dns_ms(url: &str) -> Option<u64> {
    use std::net::ToSocketAddrs;
    let host_port = url.split("://").nth(1)?.split(['/', '?', '#']).next()?;
    let host = host_port.rsplit('@').next().unwrap_or(host_port);
    let host = host.split(':').next().unwrap_or(host);
    if host.is_empty() || host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    let options = current_options();
    let started = Instant::now();
    let resolved = match options.dns.server() {
        Some(server) => {
            let resolver = CustomDnsResolver { server };
            !resolver.query(host, 1).is_empty()
        }
        None => format!("{host}:443")
            .to_socket_addrs()
            .map(|mut iter| iter.next().is_some())
            .unwrap_or(false),
    };
    resolved.then(|| started.elapsed().as_millis() as u64)
}

fn read_capped(resp: ureq::http::Response<ureq::Body>, cap: usize) -> Result<Vec<u8>, String> {
    // Pre-size from Content-Length: a 10 MiB streams body otherwise
    // doubles through several full copies while reading.
    let hint = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(cap);
    let mut body = Vec::with_capacity(hint);
    resp.into_body()
        .into_reader()
        .take((cap + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| arabic_network_error())?;
    if body.len() > cap {
        return Err("رد المزود أكبر من الحد المسموح. لا يمكن تحميل هذه القائمة".into());
    }
    Ok(body)
}

/// GET raw bytes with cap + explicit timeout, returning the HTTP
/// status instead of collapsing it into an error, so callers can
/// decide (retry categories, account-vs-streams precedence).
/// `Err` is network/invalid-URL only, Arabic, URL never logged.
fn get_bytes_status(
    url: &str,
    cap: usize,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<(u16, Vec<u8>), String> {
    let (status, body, _, _) = get_bytes_status_timed(url, cap, headers, timeout_secs)?;
    Ok((status, body))
}

/// Timed variant for the perf lab: `(status, body, headers_ms,
/// body_ms)` where headers_ms is connect+TLS+first-response
/// combined (ureq exposes no finer split — labelled honestly).
fn get_bytes_status_timed(
    url: &str,
    cap: usize,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<(u16, Vec<u8>, u64, u64), String> {
    if !is_http_url(url) {
        return Err(iptv::IptvError::InvalidUrl.arabic());
    }
    let mut req = agent().get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let started = Instant::now();
    let resp = req
        .config()
        .timeout_global(Some(Duration::from_secs(timeout_secs.max(1))))
        .build()
        .call()
        .map_err(|_| arabic_network_error())?;
    let headers_ms = started.elapsed().as_millis() as u64;
    let status = resp.status().as_u16();
    let body_started = Instant::now();
    let body = read_capped(resp, cap)?;
    Ok((
        status,
        body,
        headers_ms,
        body_started.elapsed().as_millis() as u64,
    ))
}

/// GET raw bytes with cap + explicit timeout. URL never logged.
fn get_bytes_capped(
    url: &str,
    cap: usize,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<Vec<u8>, String> {
    let (status, body) = get_bytes_status(url, cap, headers, timeout_secs)?;
    if !(200..=299).contains(&status) {
        return Err(arabic_http_error(status));
    }
    Ok(body)
}

/// JSON GET as raw bytes (typed parse downstream, no `Value`
/// tree for the big streams answer). Status preserved.
fn get_json_bytes_status(
    url: &str,
    cap: usize,
    timeout_secs: u64,
) -> Result<(u16, Vec<u8>), String> {
    get_bytes_status(url, cap, &[("Accept", "application/json")], timeout_secs)
}

/// GET text (lossy UTF-8) with cap + explicit timeout.
/// `pub(crate)` so the UI layer can reuse it for other text
/// endpoints core does not cover.
pub(crate) fn get_text(
    url: &str,
    cap: usize,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<String, String> {
    let bytes = get_bytes_capped(url, cap, headers, timeout_secs)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// POST a JSON body, parse a JSON answer (AniList GraphQL).
fn post_json(
    url: &str,
    body: &serde_json::Value,
    cap: usize,
    timeout_secs: u64,
) -> Result<serde_json::Value, String> {
    let payload = serde_json::to_vec(body)
        .map_err(|_| "رد غير متوقع من الخادم. حاول مجددًا".to_string())?;
    let resp = agent()
        .post(url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .config()
        .timeout_global(Some(Duration::from_secs(timeout_secs.max(1))))
        .build()
        .send(payload)
        .map_err(|_| arabic_network_error())?;
    let status = resp.status().as_u16();
    if !(200..=299).contains(&status) {
        return Err(arabic_http_error(status));
    }
    let bytes = read_capped(resp, cap)?;
    serde_json::from_slice(&bytes)
        .map_err(|_| "رد غير متوقع من الخادم. حاول مجددًا".to_string())
}

/// Resolve a possibly-relative EPG URL against the playlist URL.
fn resolve_relative(base: &str, rel: &str) -> String {
    let rel = rel.trim();
    if is_http_url(rel) {
        return rel.to_string();
    }
    let Some((scheme, rest)) = base.split_once("://") else {
        return rel.to_string();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if let Some(path) = rel.strip_prefix("//") {
        return format!("{scheme}://{path}");
    }
    if rel.starts_with('/') {
        return format!("{scheme}://{authority}{rel}");
    }
    // Relative to the base's directory.
    let base_path = rest[authority.len()..]
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    let dir = match base_path.rfind('/') {
        Some(i) => &base_path[..=i],
        None => "/",
    };
    format!("{scheme}://{authority}{dir}{rel}")
}

// ---------------------------------------------------------------- EPG

/// Retained programmes per guide channel after pruning/dedupe.
/// The [now-6h, now+48h] window at half-hour granularity is ~108;
/// 192 is generous and stops a broken guide eating the tablet.
pub const MAX_PROGRAMMES_PER_CHANNEL: usize = 192;

/// Group programmes into a guide: pruned to [now-6h, now+48h],
/// deduped, each channel sorted by start. Dedupe is sort+adjacent
/// per channel — the old `HashSet` cloned every channel id and
/// title of every programme (the memory peak on big panels).
fn guide_from_programmes(programmes: Vec<EpgProgram>, now: i64) -> EpgGuide {
    let mut guide: EpgGuide = HashMap::new();
    let mut kept = 0usize;
    for p in programmes {
        if kept >= iptv::MAX_EPG_PROGRAMMES {
            break;
        }
        if p.end_unix <= now - iptv::EPG_WINDOW_PAST_SECS
            || p.start_unix >= now + iptv::EPG_WINDOW_FUTURE_SECS
        {
            continue;
        }
        kept += 1;
        guide.entry(p.channel_id.clone()).or_default().push(p);
    }
    for list in guide.values_mut() {
        list.sort_by(|a, b| {
            a.start_unix
                .cmp(&b.start_unix)
                .then_with(|| a.end_unix.cmp(&b.end_unix))
                .then_with(|| a.title.cmp(&b.title))
        });
        list.dedup_by(|a, b| {
            a.start_unix == b.start_unix && a.end_unix == b.end_unix && a.title == b.title
        });
        if list.len() > MAX_PROGRAMMES_PER_CHANNEL {
            // Drop oldest past first; truncating the tail would
            // throw away tonight's programmes instead.
            let excess = list.len() - MAX_PROGRAMMES_PER_CHANNEL;
            let past = list.iter().take_while(|p| p.end_unix <= now).count();
            let drop = excess.min(past);
            list.drain(..drop);
            list.truncate(MAX_PROGRAMMES_PER_CHANNEL);
        }
    }
    guide.retain(|_, list| !list.is_empty());
    guide
}

/// Drop guide entries no channel in `playlist` can match (by
/// epg id, channel id, or name, case-insensitive). A 20k-channel
/// panel's guide covers far more than one playlist shows; handing
/// the UI only the matchable slice cuts retained memory hard.
pub fn prune_guide_to_playlist(guide: &mut EpgGuide, playlist: &Playlist) {
    prune_guide_to_playlist_extra(guide, playlist, &[]);
}

/// Prune, additionally keeping manually-mapped guide keys so a
/// mapping survives the memory cut.
pub fn prune_guide_to_playlist_extra(
    guide: &mut EpgGuide,
    playlist: &Playlist,
    extra_keys: &[String],
) {
    let mut keys: HashSet<String> = HashSet::with_capacity(playlist.channels.len() * 2);
    for c in &playlist.channels {
        if let Some(epg_id) = c.epg_id.as_deref().filter(|s| !s.is_empty()) {
            keys.insert(epg_id.to_ascii_lowercase());
        }
        keys.insert(c.id.to_ascii_lowercase());
        keys.insert(c.name.to_ascii_lowercase());
    }
    for key in extra_keys {
        keys.insert(key.to_ascii_lowercase());
    }
    guide.retain(|k, _| keys.contains(&k.to_ascii_lowercase()));
}

/// Shift programme times by the playlist's manual EPG offset.
pub fn shift_programmes(programmes: &mut [EpgProgram], offset_min: i32) {
    let shift = policy::clamp_epg_offset(offset_min) as i64 * 60;
    if shift != 0 {
        for programme in programmes.iter_mut() {
            programme.start_unix += shift;
            programme.end_unix += shift;
        }
    }
}

/// A fetched guide plus its channel display names (for the
/// manual EPG mapping picker). Names are non-secret.
#[derive(Debug, Clone, Default)]
pub struct GuideData {
    pub guide: EpgGuide,
    pub names: HashMap<String, String>,
}

impl GuideData {
    pub fn programme_count(&self) -> usize {
        self.guide.values().map(|rows| rows.len()).sum()
    }
}

/// Best-effort XMLTV download+parse of ONE source. Failure
/// yields `None` so other sources / the cached guide stand.
/// Region retention and the manual offset apply here, at
/// ingest, so retained memory is only what the owner kept.
fn fetch_xmltv_guide(url: &str) -> Option<GuideData> {
    let bytes = get_bytes_capped(
        url,
        XMLTV_CAP,
        &[("Accept", "application/xml,text/xml,*/*")],
        45,
    )
    .ok()?;
    let bytes = if bytes.starts_with(&[0x1f, 0x8b]) {
        iptv::gunzip_capped(&bytes, XMLTV_CAP)?
    } else {
        bytes
    };
    let parsed = {
        let text = String::from_utf8_lossy(&bytes);
        iptv::parse_xmltv_pruned(&text, now_unix())
    };
    drop(bytes);
    let options = current_options();
    let regions = policy::parse_regions(&options.epg_regions);
    let mut names: HashMap<String, String> = HashMap::new();
    for channel in &parsed.channels {
        if policy::region_matches(&channel.id, &channel.name, &regions) {
            names.entry(channel.id.clone()).or_insert_with(|| {
                if channel.name.trim().is_empty() {
                    channel.id.clone()
                } else {
                    channel.name.clone()
                }
            });
        }
    }
    let mut programmes: Vec<EpgProgram> = parsed
        .programmes
        .into_iter()
        .filter(|p| {
            regions.is_empty()
                || names.contains_key(&p.channel_id)
                || policy::region_matches(&p.channel_id, "", &regions)
        })
        .collect();
    shift_programmes(&mut programmes, options.epg_offset_min);
    let guide = guide_from_programmes(programmes, now_unix());
    if guide.is_empty() {
        None
    } else {
        // Names only for retained guide channels (bounded).
        names.retain(|key, _| guide.contains_key(key));
        Some(GuideData { guide, names })
    }
}

/// Try EVERY advertised guide source (plus the owner's extra
/// URL, appended by the caller) and merge what answers.
/// Sources are tried in order, each bounded; one broken source
/// never blanks the others.
fn fetch_guides(urls: &[String]) -> Option<GuideData> {
    let mut merged: Option<GuideData> = None;
    for url in urls.iter().take(8) {
        let Some(data) = fetch_xmltv_guide(url) else {
            continue;
        };
        match &mut merged {
            None => merged = Some(data),
            Some(existing) => {
                for (key, rows) in data.guide {
                    existing.guide.entry(key).or_default().extend(rows);
                }
                for (key, name) in data.names {
                    existing.names.entry(key).or_insert(name);
                }
            }
        }
    }
    let mut data = merged?;
    if urls.len() > 1 {
        // Re-prune/dedupe the merged programmes once.
        let programmes: Vec<EpgProgram> =
            data.guide.into_values().flatten().collect();
        data.guide = guide_from_programmes(programmes, now_unix());
        data.names.retain(|key, _| data.guide.contains_key(key));
    }
    if data.guide.is_empty() {
        None
    } else {
        Some(data)
    }
}

/// A guide download running on its own thread. The channel list
/// never waits for it; the caller waits with a deadline
/// ([`GuideFetch::wait_deadline`]) so the guide stage always
/// terminates loaded/empty/failed — never an eternal spinner.
pub struct GuideFetch {
    rx: mpsc::Receiver<Option<GuideData>>,
}

impl GuideFetch {
    /// Block until the guide lands (compatibility path).
    pub fn wait(self) -> Option<GuideData> {
        self.rx.recv().ok().flatten()
    }
    /// Wait at most `deadline`: `None` = deadline hit (stage
    /// failed with the timeout reason, cached guide stands),
    /// `Some(None)` = fetch failed/empty, `Some(Some(data))` =
    /// loaded.
    pub fn wait_deadline(self, deadline: Duration) -> Option<Option<GuideData>> {
        match self.rx.recv_timeout(deadline) {
            Ok(data) => Some(data),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(None),
        }
    }
}

impl fmt::Debug for GuideFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuideFetch").finish_non_exhaustive()
    }
}

fn spawn_guide(urls: Vec<String>, config: PlaylistConfig) -> GuideFetch {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let data = with_fetch_options(&config, || fetch_guides(&urls));
        let _ = tx.send(data);
    });
    GuideFetch { rx }
}

/// Guide URLs for a playlist: advertised sources plus the
/// owner's extra EPG URL when set (deduped, bounded).
fn guide_urls(config: &PlaylistConfig, advertised: &[String]) -> Vec<String> {
    let mut urls: Vec<String> = advertised.to_vec();
    let extra = config.extra_epg_url.trim();
    if is_http_url(extra) && !urls.iter().any(|u| u == extra) {
        urls.push(extra.to_string());
    }
    urls.truncate(8);
    urls
}

/// Stalker whole-portal guide on its own thread (fresh handshake;
/// tokens are never stored). An extra XMLTV URL, when set, is
/// merged in as a second source.
fn spawn_stalker_guide(config: PlaylistConfig) -> GuideFetch {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let data = with_fetch_options(&config, || {
            let portal = (|| -> Option<GuideData> {
                let sc = iptv::StalkerConfig::new(&config.url, &config.mac).ok()?;
                let handshake = stalker_get(&sc.handshake_request(), JSON_CAP).ok()?;
                let session = iptv::parse_stalker_handshake(&handshake).ok()?;
                let answer =
                    stalker_get(&sc.epg_info_request(&session, 48), 16 * 1024 * 1024).ok()?;
                let mut programmes = iptv::parse_stalker_epg_info(&answer);
                shift_programmes(&mut programmes, current_options().epg_offset_min);
                let guide = guide_from_programmes(programmes, now_unix());
                if guide.is_empty() {
                    None
                } else {
                    Some(GuideData {
                        guide,
                        names: HashMap::new(),
                    })
                }
            })();
            let extra = guide_urls(&config, &[]);
            if extra.is_empty() {
                portal
            } else {
                match (portal, fetch_guides(&extra)) {
                    (Some(mut a), Some(b)) => {
                        for (key, rows) in b.guide {
                            a.guide.entry(key).or_default().extend(rows);
                        }
                        for (key, name) in b.names {
                            a.names.entry(key).or_insert(name);
                        }
                        Some(a)
                    }
                    (Some(a), None) => Some(a),
                    (None, b) => b,
                }
            }
        });
        let _ = tx.send(data);
    });
    GuideFetch { rx }
}

/// Result of [`fetch_playlist_fast`]: channels ready to paint,
/// guide still in flight, plus honest Arabic warnings for
/// degraded-but-usable outcomes (category names missing, account
/// check failed while streams worked, …).
pub struct FastFetch {
    pub playlist: Playlist,
    pub guide: Option<GuideFetch>,
    pub warnings: Vec<String>,
    /// Xtream account block when it was fetched successfully
    /// (expiry / connection limits for the UI and health policy).
    pub account: Option<iptv::XtreamAccount>,
    /// Wall time until channels were ready (guide excluded).
    pub elapsed_ms: u128,
    /// Bounded-load stage outcomes (account/categories/channels;
    /// guide/logos complete in the UI layer).
    pub stages: Vec<(LoadStage, StageOutcome)>,
    /// Perf-lab stage timings for this fetch.
    pub timings: StageTimings,
}

impl fmt::Debug for FastFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FastFetch")
            .field("playlist", &self.playlist)
            .field("guide_pending", &self.guide.is_some())
            .field("warnings", &self.warnings.len())
            .field("elapsed_ms", &self.elapsed_ms)
            .field("stages", &self.stages.len())
            .finish()
    }
}

// ------------------------------------------------------- fetch playlist

/// Fetch one playlist, returning as soon as the **channels** are
/// ready. The EPG guide downloads in parallel on its own thread
/// ([`FastFetch::guide`]) and never gates the channel list — on
/// the owner's 20k-channel Xtream account the old sequential
/// account→categories/streams→XMLTV chain took ~47s, most of it
/// waiting on things the first paint does not need.
///
/// * M3U: download + parse; guide (from the `#EXTM3U` hint) spawns
///   right after parsing.
/// * Xtream: account + categories + live streams + XMLTV all in
///   parallel; the account check no longer gates the streams.
///   Categories that fail or come back nameless are retried once
///   (panels with a 1-connection account often refuse one of the
///   parallel calls); if they still fail, channels keep their
///   numeric group ids and `warnings` says so.
/// * Stalker: handshake, then profile + genres + all-channels in
///   parallel (ordered-list paging fallback). No guide.
///
/// The config is smart-paste-normalized first, so an Xtream
/// `get.php` link stored as M3U, a portal+MAC string, or a bare
/// `host:port` all fetch correctly. Arabic error on failure;
/// never contains secrets.
pub fn fetch_playlist_fast(config: &PlaylistConfig) -> Result<FastFetch, String> {
    let config = config.normalized();
    with_fetch_options(&config, || {
        let t0 = Instant::now();
        let mut fetched = match config.kind {
            PlaylistKind::M3u => fetch_m3u_fast(&config),
            PlaylistKind::Xtream => fetch_xtream_fast(&config),
            PlaylistKind::Stalker => fetch_stalker_fast(&config),
        }?;
        fetched.elapsed_ms = t0.elapsed().as_millis();
        fetched.timings.first_channel_ms = Some(fetched.elapsed_ms as u64);
        Ok(fetched)
    })
}

/// Compatibility wrapper: channels **and** guide, waiting for the
/// guide like the old fetch did. Prefer [`fetch_playlist_fast`]
/// and paint channels first; this stays for callers that have not
/// split the two yet. The guide is pruned to the playlist.
pub fn fetch_playlist(config: &PlaylistConfig) -> Result<(Playlist, EpgGuide), String> {
    let fetched = fetch_playlist_fast(config)?;
    let mut guide = fetched
        .guide
        .and_then(|g| g.wait())
        .map(|data| data.guide)
        .unwrap_or_default();
    prune_guide_to_playlist(&mut guide, &fetched.playlist);
    Ok((fetched.playlist, guide))
}

fn finish_playlist(
    config: &PlaylistConfig,
    mut playlist: Playlist,
) -> Result<Playlist, String> {
    if playlist.channels.is_empty() {
        return Err("لم تُوجد قنوات في هذه القائمة. تحقق من الرابط وبيانات الدخول".into());
    }
    playlist.id = config.id.clone();
    playlist.name = config.name.clone();
    playlist.kind = config.kind;
    playlist.fetched_at_unix = now_unix();
    Ok(playlist)
}

fn fetch_m3u_fast(config: &PlaylistConfig) -> Result<FastFetch, String> {
    let url = config.url.trim();
    let mut timings = StageTimings {
        dns_ms: measure_dns_ms(url),
        ..Default::default()
    };
    let (status, bytes, headers_ms, body_ms) = get_bytes_status_timed(
        url,
        M3U_CAP,
        &[("Accept", "application/x-mpegurl,text/plain,*/*")],
        30,
    )?;
    if !(200..=299).contains(&status) {
        return Err(arabic_http_error(status));
    }
    timings.headers_ms = Some(headers_ms);
    timings.body_ms = Some(body_ms);
    let parse_started = Instant::now();
    let mut playlist = iptv::parse_m3u_bytes(&bytes);
    drop(bytes);
    timings.parse_ms = Some(parse_started.elapsed().as_millis() as u64);
    let index_started = Instant::now();
    playlist.epg_urls = playlist
        .epg_urls
        .iter()
        .map(|epg| resolve_relative(url, epg))
        .collect();
    playlist.epg_url = playlist.epg_urls.first().cloned();
    timings.index_ms = Some(index_started.elapsed().as_millis() as u64);
    let urls = guide_urls(config, &playlist.epg_urls);
    let guide = if urls.is_empty() {
        None
    } else {
        Some(spawn_guide(urls, config.clone()))
    };
    let channel_count = playlist.channels.len();
    let group_count = playlist.groups.len();
    Ok(FastFetch {
        playlist: finish_playlist(config, playlist)?,
        guide,
        warnings: Vec::new(),
        account: None,
        elapsed_ms: 0,
        stages: vec![
            (LoadStage::Channels, StageOutcome::from_count(channel_count)),
            (LoadStage::Categories, StageOutcome::from_count(group_count)),
        ],
        timings,
    })
}

/// One categories attempt: parsed detail on a 2xx JSON answer,
/// `None` on any failure (network, status, shape).
fn fetch_xtream_categories_once(
    xc: &iptv::XtreamConfig,
    timeout_secs: u64,
) -> Option<iptv::CategoryParse> {
    let (status, bytes) =
        get_json_bytes_status(&xc.live_categories_url(), JSON_CAP, timeout_secs).ok()?;
    if !(200..=299).contains(&status) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(iptv::parse_xtream_categories_detailed(&value))
}

fn fetch_xtream_fast(config: &PlaylistConfig) -> Result<FastFetch, String> {
    let xc = iptv::XtreamConfig::new(&config.url, &config.username, &config.password)
        .map_err(|e| e.arabic())?;
    // Guide first: it is the slowest leg and nothing waits on it.
    // Advertised XMLTV plus the owner's extra source, all tried.
    let guide = spawn_guide(guide_urls(config, &[xc.xmltv_url()]), config.clone());
    let mut timings = StageTimings {
        dns_ms: measure_dns_ms(&xc.base_url),
        ..Default::default()
    };
    // Account, categories and streams in parallel — the account
    // answer (auth/expiry/ext) is checked when it lands, it does
    // not gate the payload. Raw bytes throughout: streams parse
    // typed, no Value tree.
    // No join-all barrier (skill ref 08): streams are the payload
    // and are awaited; categories/account get a short grace window
    // after streams land, then channels paint without them (names
    // numeric + warning, ext defaults to ts) instead of a hung
    // side-call holding 20k channels hostage. Late threads finish
    // into a dropped channel and are discarded.
    let (account_tx, account_rx) = mpsc::channel();
    let (categories_tx, categories_rx) = mpsc::channel();
    let (streams_tx, streams_rx) = mpsc::channel();
    {
        let (xc, config) = (xc.clone(), config.clone());
        std::thread::spawn(move || {
            let result = with_fetch_options(&config, || {
                get_json_bytes_status(&xc.account_url(), JSON_CAP, 15)
            });
            let _ = account_tx.send(result);
        });
    }
    {
        let (xc, config) = (xc.clone(), config.clone());
        std::thread::spawn(move || {
            let result = with_fetch_options(&config, || {
                fetch_xtream_categories_once(&xc, 20)
            });
            let _ = categories_tx.send(result);
        });
    }
    {
        let (xc, config) = (xc.clone(), config.clone());
        std::thread::spawn(move || {
            let result = with_fetch_options(&config, || {
                get_bytes_status_timed(
                    &xc.live_streams_url(None),
                    XTREAM_STREAMS_CAP,
                    &[("Accept", "application/json")],
                    45,
                )
            });
            let _ = streams_tx.send(result);
        });
    }
    // Bounded: the channels stage ends by its deadline even if
    // the worker thread itself wedges.
    let streams_res = match streams_rx
        .recv_timeout(Duration::from_secs(LoadStage::Channels.deadline_secs()))
    {
        Ok(result) => result.map(|(status, bytes, headers_ms, body_ms)| {
            timings.headers_ms = Some(headers_ms);
            timings.body_ms = Some(body_ms);
            (status, bytes)
        }),
        Err(_) => Err(format!(
            "انتهت مهلة تحميل القنوات ({} ثانية) — تُعاد المحاولة من زر التحديث",
            LoadStage::Channels.deadline_secs()
        )),
    };
    // A failed attempt (Ok(None)) still earns the retry below;
    // only a merely-late attempt (timeout) skips it.
    let (categories_res, categories_timed_out) =
        match categories_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => (result, false),
            Err(mpsc::RecvTimeoutError::Timeout) => (None, true),
            Err(mpsc::RecvTimeoutError::Disconnected) => (None, false),
        };
    let account_res = account_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_else(|_| Err(arabic_network_error()));

    // Account interpretation (never fatal while streams work).
    let mut warnings: Vec<String> = Vec::new();
    let mut account: Option<iptv::XtreamAccount> = None;
    let mut account_error: Option<String> = None;
    match account_res {
        Ok((status, bytes)) if (200..=299).contains(&status) => {
            match serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|v| iptv::parse_xtream_account(&v).ok())
            {
                Some(parsed) => {
                    if parsed.is_active() {
                        account = Some(parsed);
                    } else {
                        account_error = Some(match parsed.status.to_ascii_lowercase().as_str() {
                            "expired" => "انتهى اشتراكك لدى هذا المزود".into(),
                            "banned" | "disabled" => iptv::IptvError::Blocked.arabic(),
                            _ => "حسابك لدى هذا المزود غير مفعّل حاليًا".into(),
                        });
                        account = Some(parsed);
                    }
                }
                None => {
                    account_error =
                        Some(iptv::IptvError::AuthRejected.arabic());
                }
            }
        }
        Ok((status, _)) => account_error = Some(arabic_http_error(status)),
        Err(e) => account_error = Some(e),
    }
    let ext = account
        .as_ref()
        .map(|a| a.preferred_ext())
        .unwrap_or("ts");

    // Streams are the payload: their failure is the fetch failure,
    // unless the account answer explains it better (auth/expiry).
    let streams_bytes = match streams_res {
        Ok((status, bytes)) if (200..=299).contains(&status) => bytes,
        Ok((status, _)) => {
            return Err(account_error.unwrap_or_else(|| arabic_http_error(status)));
        }
        Err(e) => return Err(account_error.unwrap_or(e)),
    };

    // Categories: retry once when the parallel attempt failed or
    // came back nameless. By now the streams leg is done, so a
    // 1-connection panel has a free slot again. Short timeout —
    // names are decoration, channels must not wait long for them.
    let mut categories = categories_res.unwrap_or(iptv::CategoryParse {
        groups: Vec::new(),
        named_count: 0,
        unnamed_count: 0,
    });
    if categories.needs_retry() && !categories_timed_out {
        if let Some(retry) = fetch_xtream_categories_once(&xc, 10) {
            if retry.named_count > categories.named_count
                || (categories.groups.is_empty() && !retry.groups.is_empty())
            {
                categories = retry;
            }
        }
    }
    if categories.groups.is_empty() {
        warnings.push(
            "تعذّر جلب أسماء المجموعات من المزود؛ تظهر المجموعات بأرقامها مؤقتًا".into(),
        );
    } else if categories.unnamed_count > 0 {
        warnings.push(format!(
            "بعض المجموعات بلا اسم لدى المزود ({})؛ تظهر بأرقامها",
            categories.unnamed_count
        ));
    }
    if let Some(error) = &account_error {
        warnings.push(format!("تنبيه الحساب: {error}"));
    }

    let parse_started = Instant::now();
    // Typed parse; exotic shapes fall back to the Value parser.
    // Either way the raw bytes / Value tree drop before return —
    // only channels + the parallel guide remain.
    let channels = match iptv::parse_xtream_live_streams_bytes(
        &streams_bytes,
        Some(&xc),
        ext,
        &categories.groups,
    ) {
        Some(channels) => channels,
        None => {
            let value: serde_json::Value = serde_json::from_slice(&streams_bytes)
                .map_err(|_| "رد غير متوقع من مزود القنوات. حاول مجددًا".to_string())?;
            iptv::parse_xtream_live_streams(&value, Some(&xc), ext, &categories.groups)
        }
    };
    drop(streams_bytes);
    timings.parse_ms = Some(parse_started.elapsed().as_millis() as u64);
    if channels.is_empty() {
        if let Some(error) = account_error {
            return Err(error);
        }
    }
    let channel_count = channels.len();
    let group_count = categories.groups.len();
    let index_started = Instant::now();
    let playlist = iptv::xtream_playlist_from_channels(
        &config.id,
        &config.name,
        &xc,
        categories.groups,
        channels,
    );
    timings.index_ms = Some(index_started.elapsed().as_millis() as u64);
    let stages = vec![
        (
            LoadStage::Account,
            match &account_error {
                None => StageOutcome::Loaded(1),
                Some(error) => StageOutcome::Failed(error.clone()),
            },
        ),
        (
            LoadStage::Categories,
            if group_count == 0 {
                StageOutcome::Failed(
                    "تعذّر جلب المجموعات — تظهر بأرقامها مؤقتًا".into(),
                )
            } else {
                StageOutcome::Loaded(group_count)
            },
        ),
        (
            LoadStage::Channels,
            StageOutcome::from_count(channel_count),
        ),
    ];
    Ok(FastFetch {
        playlist: finish_playlist(config, playlist)?,
        guide: Some(guide),
        warnings,
        account,
        elapsed_ms: 0,
        stages,
        timings,
    })
}

/// `(total_items, max_page_items)` from an ordered-list answer.
fn stalker_page_info(v: &serde_json::Value) -> (usize, usize) {
    let js = v.get("js").unwrap_or(v);
    let num = |key: &str| match js.get(key) {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0) as usize,
        Some(serde_json::Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    };
    (num("total_items"), num("max_page_items"))
}

fn stalker_get(req: &iptv::StalkerRequest, cap: usize) -> Result<serde_json::Value, String> {
    // Through the per-playlist agent (UA/DNS apply); a playlist
    // User-Agent replaces the MAG default when the owner set one.
    let options = current_options();
    let headers: Vec<(&str, &str)> = req
        .headers
        .iter()
        .map(|(k, v)| {
            if k.eq_ignore_ascii_case("user-agent") && !options.user_agent.is_empty() {
                (k.as_str(), options.user_agent.as_str())
            } else {
                (k.as_str(), v.as_str())
            }
        })
        .collect();
    let (status, bytes) = get_bytes_status(&req.url, cap, &headers, 20)?;
    if !(200..=299).contains(&status) {
        return Err(arabic_http_error(status));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| "رد غير متوقع من بوابة القنوات. حاول مجددًا".to_string())
}

fn fetch_stalker_fast(config: &PlaylistConfig) -> Result<FastFetch, String> {
    let fetch_started = Instant::now();
    let mut timings = StageTimings {
        dns_ms: measure_dns_ms(&config.url),
        ..Default::default()
    };
    let sc = iptv::StalkerConfig::new(&config.url, &config.mac).map_err(|e| e.arabic())?;
    let handshake = stalker_get(&sc.handshake_request(), JSON_CAP)?;
    let session = iptv::parse_stalker_handshake(&handshake).map_err(|e| e.arabic())?;

    // Profile, genres and all-channels in parallel once the token
    // exists; the profile verdict only decides the error message
    // when no channels arrive.
    // No join-all barrier: all-channels is awaited, genres get a
    // grace window, profile a shorter one (its verdict only picks
    // the error message when no channels arrive).
    let (profile_tx, profile_rx) = mpsc::channel();
    let (genres_tx, genres_rx) = mpsc::channel();
    let (all_tx, all_rx) = mpsc::channel();
    {
        let (sc, session, config) = (sc.clone(), session.clone(), config.clone());
        std::thread::spawn(move || {
            let result = with_fetch_options(&config, || stalker_get(&sc.profile_request(&session), JSON_CAP));
            let _ = profile_tx.send(result);
        });
    }
    {
        let (sc, session, config) = (sc.clone(), session.clone(), config.clone());
        std::thread::spawn(move || {
            let result = with_fetch_options(&config, || stalker_get(&sc.genres_request(&session), JSON_CAP));
            let _ = genres_tx.send(result);
        });
    }
    {
        let (sc, session, config) = (sc.clone(), session.clone(), config.clone());
        std::thread::spawn(move || {
            let result = with_fetch_options(&config, || {
                stalker_get(&sc.all_channels_request(&session), XTREAM_STREAMS_CAP)
            });
            let _ = all_tx.send(result);
        });
    }
    // Bounded channels stage (deadline, not hope).
    let all_res = all_rx
        .recv_timeout(Duration::from_secs(LoadStage::Channels.deadline_secs()))
        .unwrap_or_else(|_| {
            Err(format!(
                "انتهت مهلة تحميل القنوات ({} ثانية) — تُعاد المحاولة من زر التحديث",
                LoadStage::Channels.deadline_secs()
            ))
        });
    let genres_res = genres_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| Err(arabic_network_error()));
    let profile_res = profile_rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap_or_else(|_| Err(arabic_network_error()));
    let mut warnings: Vec<String> = Vec::new();
    let profile_error = match &profile_res {
        Ok(v) => iptv::parse_stalker_profile(v).err().map(|e| e.arabic()),
        Err(e) => Some(e.clone()),
    };
    let mut genres = genres_res
        .as_ref()
        .map(|v| iptv::parse_stalker_genres(v))
        .unwrap_or_default();
    if genres.is_empty() || genres.iter().all(|g| g.name == g.id) {
        // One retry, same rationale as Xtream categories.
        if let Ok(v) = stalker_get(&sc.genres_request(&session), JSON_CAP) {
            let retry = iptv::parse_stalker_genres(&v);
            if retry.iter().filter(|g| g.name != g.id).count()
                > genres.iter().filter(|g| g.name != g.id).count()
                || (genres.is_empty() && !retry.is_empty())
            {
                genres = retry;
            }
        }
    }
    if genres.is_empty() {
        warnings.push(
            "تعذّر جلب أسماء المجموعات من البوابة؛ تظهر المجموعات بأرقامها مؤقتًا".into(),
        );
    }

    let mut channels: Vec<Channel> = Vec::new();
    if let Ok(v) = &all_res {
        channels = iptv::parse_stalker_channels(v, Some(&sc), &genres);
    }
    if channels.is_empty() {
        // Paged fallback: some portals cap or refuse all-channels.
        let mut seen: HashSet<String> = HashSet::new();
        let mut page = 0u32;
        loop {
            if fetch_started.elapsed()
                >= Duration::from_secs(LoadStage::Channels.deadline_secs())
            {
                if channels.is_empty() {
                    return Err(format!(
                        "انتهت مهلة تحميل القنوات ({} ثانية) — تُعاد المحاولة من زر التحديث",
                        LoadStage::Channels.deadline_secs()
                    ));
                }
                warnings.push(
                    "انتهت مهلة التحميل — تُعرض القنوات التي وصلت".into(),
                );
                break;
            }
            let v = match stalker_get(
                &sc.ordered_list_request(&session, None, page),
                XTREAM_STREAMS_CAP,
            ) {
                Ok(v) => v,
                Err(e) => {
                    if channels.is_empty() {
                        return Err(profile_error.unwrap_or(match all_res {
                            Err(first) => first,
                            Ok(_) => e,
                        }));
                    }
                    break;
                }
            };
            let (total, _per_page) = stalker_page_info(&v);
            let mut fresh = 0usize;
            for c in iptv::parse_stalker_channels(&v, Some(&sc), &genres) {
                if seen.insert(c.id.clone()) {
                    channels.push(c);
                    fresh += 1;
                }
            }
            page += 1;
            if fresh == 0
                || (total > 0 && channels.len() >= total)
                || channels.len() >= iptv::MAX_CHANNELS
                || page >= 500
            {
                break;
            }
        }
    }
    if channels.is_empty() {
        if let Some(error) = profile_error {
            return Err(error);
        }
    } else if let Some(error) = &profile_error {
        warnings.push(format!("تنبيه الحساب: {error}"));
    }

    let channel_count = channels.len();
    let group_count = genres.len();
    timings.parse_ms = Some(fetch_started.elapsed().as_millis() as u64);
    let index_started = Instant::now();
    let mut playlist = Playlist::new(&config.id, &config.name, PlaylistKind::Stalker, channels);
    if !genres.is_empty() {
        playlist.groups = genres;
        playlist.refresh_groups();
    }
    timings.index_ms = Some(index_started.elapsed().as_millis() as u64);
    let stages = vec![
        (
            LoadStage::Account,
            match &profile_error {
                None => StageOutcome::Loaded(1),
                Some(error) => StageOutcome::Failed(error.clone()),
            },
        ),
        (
            LoadStage::Categories,
            StageOutcome::from_count(group_count),
        ),
        (
            LoadStage::Channels,
            StageOutcome::from_count(channel_count),
        ),
    ];
    // Guide behind the channel list, like the other kinds: a
    // fresh handshake + one capped get_epg_info. Failure lands as
    // None and the caller keeps its cached guide.
    let guide = Some(spawn_stalker_guide(config.clone()));
    Ok(FastFetch {
        playlist: finish_playlist(config, playlist)?,
        guide,
        warnings,
        account: None,
        elapsed_ms: 0,
        stages,
        timings,
    })
}

// ---------------------------------------------------- resolve + health

const MAG_USER_AGENT: &str = "Mozilla/5.0 (QtEmbedded; U; Linux; C) AppleWebKit/533.3 \
     (KHTML, like Gecko) MAG200 stbapp ver: 2 rev: 250 Safari/533.3";

/// Playable `(url, headers)` for a channel. Direct URLs pass
/// through with the channel's own headers; Xtream channels whose
/// URL was not cached are rebuilt from the account; Stalker
/// `cmd`s are exchanged via a fresh handshake + `create_link`
/// (the portal cookie/MAC is NOT forwarded to the stream host,
/// only the MAG user-agent some CDNs check for).
/// Playlist User-Agent wins over channel/default headers when
/// the owner set one (playback + recording + probes).
pub fn apply_playlist_ua(
    config: &PlaylistConfig,
    mut headers: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let ua = config.user_agent.trim();
    if !ua.is_empty() {
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("user-agent"));
        headers.push(("User-Agent".into(), ua.to_string()));
    } else if matches!(config.kind, PlaylistKind::Xtream | PlaylistKind::M3u)
        && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
    {
        headers.push(("User-Agent".into(), IPTV_PLAYER_UA.into()));
    }
    headers
}

pub fn resolve_channel_url(
    config: &PlaylistConfig,
    channel: &Channel,
) -> Result<(String, Vec<(String, String)>), String> {
    let normalized = config.normalized();
    with_fetch_options(&normalized, || {
        resolve_channel_url_inner(&normalized, channel)
    })
    .map(|(url, headers)| (url, apply_playlist_ua(&normalized, headers)))
}

fn resolve_channel_url_inner(
    config: &PlaylistConfig,
    channel: &Channel,
) -> Result<(String, Vec<(String, String)>), String> {
    if let Some(url) = channel.url.as_deref().filter(|u| !u.is_empty()) {
        return Ok((url.to_string(), channel.headers.clone()));
    }
    let normalized = config.normalized();
    let config = &normalized;
    match config.kind {
        PlaylistKind::Xtream => {
            let stream_id = channel
                .id
                .strip_prefix("xtream:")
                .and_then(|s| s.parse::<i64>().ok())
                .ok_or_else(|| "لا يوجد رابط تشغيل لهذه القناة".to_string())?;
            let xc = iptv::XtreamConfig::new(&config.url, &config.username, &config.password)
                .map_err(|e| e.arabic())?;
            Ok((xc.stream_url(stream_id, "ts"), channel.headers.clone()))
        }
        PlaylistKind::Stalker => {
            let cmd = channel
                .resolve_cmd
                .as_deref()
                .ok_or_else(|| "لا يوجد رابط تشغيل لهذه القناة".to_string())?;
            let sc = iptv::StalkerConfig::new(&config.url, &config.mac)
                .map_err(|e| e.arabic())?;
            let handshake = stalker_get(&sc.handshake_request(), JSON_CAP)?;
            let session = iptv::parse_stalker_handshake(&handshake).map_err(|e| e.arabic())?;
            let answer = stalker_get(&sc.create_link_request(&session, cmd), JSON_CAP)?;
            let url = iptv::parse_stalker_create_link(&answer)
                .ok_or_else(|| "رفض المزود إصدار رابط لهذه القناة الآن".to_string())?;
            let mut headers = channel.headers.clone();
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            {
                headers.push(("User-Agent".into(), MAG_USER_AGENT.into()));
            }
            Ok((url, headers))
        }
        PlaylistKind::M3u => Err("لا يوجد رابط تشغيل لهذه القناة".into()),
    }
}

/// One health probe: `Some(status)` for any HTTP answer, `None`
/// for network failure / invalid URL. HEAD first (5s); only a
/// 405/501 (method refused) falls back to a ranged GET
/// (`Range: bytes=0-0`, body discarded after 1 KiB) so a refusal
/// status (403/429/451 — see `iptv::health_status_is_refusal`)
/// is reported as-is and the caller's policy can stop the run.
/// Concurrency/delay/playback rules are the caller's
/// `iptv::HealthChecker` job, not this function's.
pub fn health_probe(url: &str, headers: &[(String, String)]) -> Option<u16> {
    if !is_http_url(url) {
        return None;
    }
    let timeout = Some(Duration::from_secs(5));
    let mut req = agent().head(url);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.config().timeout_global(timeout).build().call().ok()?;
    let status = resp.status().as_u16();
    if status != 405 && status != 501 {
        return Some(status);
    }
    let mut req = agent().get(url).header("Range", "bytes=0-0");
    for (k, v) in headers {
        if !k.eq_ignore_ascii_case("range") {
            req = req.header(k.as_str(), v.as_str());
        }
    }
    let resp = req.config().timeout_global(timeout).build().call().ok()?;
    let status = resp.status().as_u16();
    // Discard a bounded slice so the connection can be reused;
    // never download the stream itself.
    let _ = read_capped(resp, 1024);
    Some(status)
}

// --------------------------------------------------------- now / next

fn guide_lookup<'a>(guide: &'a EpgGuide, channel: &Channel) -> Option<&'a [EpgProgram]> {
    let mut keys: Vec<&str> = Vec::new();
    if let Some(epg_id) = channel.epg_id.as_deref().filter(|s| !s.is_empty()) {
        keys.push(epg_id);
    }
    keys.push(channel.id.as_str());
    keys.push(channel.name.as_str());
    for key in &keys {
        if let Some(list) = guide.get(*key) {
            return Some(list);
        }
    }
    // Case-insensitive fallback (panels disagree on tvg-id case).
    for key in &keys {
        if let Some((_, list)) = guide
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
        {
            return Some(list);
        }
    }
    None
}

fn hhmm_sa(unix: i64) -> String {
    let secs = (unix + SA_TZ_OFFSET_SECS).rem_euclid(86_400);
    format!("{:02}:{:02}", secs / 3600, (secs % 3600) / 60)
}

/// Case-insensitive guide index built once per guide: lowercase
/// key -> guide key. `now_next_label`'s fallback scan is
/// O(guide) per row — with a 20k-entry guide and a page of rows
/// that is the kind of quadratic that froze the live screen.
/// Build this when a guide lands, then label rows in O(1).
pub struct EpgGuideIndex {
    lower_to_key: HashMap<String, String>,
}

impl EpgGuideIndex {
    pub fn new(guide: &EpgGuide) -> Self {
        EpgGuideIndex {
            lower_to_key: guide
                .keys()
                .map(|k| (k.to_ascii_lowercase(), k.clone()))
                .collect(),
        }
    }
    fn lookup<'a>(&self, guide: &'a EpgGuide, channel: &Channel) -> Option<&'a [EpgProgram]> {
        let mut keys: Vec<&str> = Vec::new();
        if let Some(epg_id) = channel.epg_id.as_deref().filter(|s| !s.is_empty()) {
            keys.push(epg_id);
        }
        keys.push(channel.id.as_str());
        keys.push(channel.name.as_str());
        for key in &keys {
            if let Some(list) = guide.get(*key) {
                return Some(list);
            }
        }
        for key in &keys {
            if let Some(real) = self.lower_to_key.get(&key.to_ascii_lowercase()) {
                if let Some(list) = guide.get(real) {
                    return Some(list);
                }
            }
        }
        None
    }
    /// [`now_next_label`] through the index.
    pub fn now_next_label(&self, guide: &EpgGuide, channel: &Channel, now_unix: i64) -> String {
        match self.lookup(guide, channel) {
            Some(programs) => now_next_label_for(programs, now_unix),
            None => String::new(),
        }
    }
}

fn now_next_label_for(programs: &[EpgProgram], now_unix: i64) -> String {
    let (now, next) = iptv::now_next(programs, now_unix);
    let mut parts: Vec<String> = Vec::new();
    if let Some(p) = now.filter(|p| !p.title.is_empty()) {
        parts.push(format!("الآن: {}", p.title));
    }
    if let Some(p) = next.filter(|p| !p.title.is_empty()) {
        parts.push(format!("التالي: {} {}", p.title, hhmm_sa(p.start_unix)));
    }
    parts.join(" • ")
}

/// Arabic now/next line for a channel row, e.g.
/// `"الآن: نشرة الأخبار • التالي: فيلم السهرة 21:00"` (Saudi
/// time). Empty string when the guide has nothing for this
/// channel — the UI hides the line instead of showing a stub.
/// Now/next honouring a manual EPG mapping first.
pub fn now_next_label_mapped(
    guide: &EpgGuide,
    channel: &Channel,
    mapped_key: Option<&str>,
    now_unix: i64,
) -> String {
    if let Some(key) = mapped_key.filter(|k| !k.is_empty()) {
        if let Some(rows) = guide
            .get(key)
            .or_else(|| {
                guide
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                    .map(|(_, rows)| rows)
            })
        {
            return now_next_label_for(rows, now_unix);
        }
    }
    now_next_label(guide, channel, now_unix)
}

pub fn now_next_label(guide: &EpgGuide, channel: &Channel, now_unix: i64) -> String {
    // Exact-key fast path; the case-insensitive fallback inside
    // guide_lookup scans the guide, so row-heavy callers should
    // prefer EpgGuideIndex::now_next_label.
    match guide_lookup(guide, channel) {
        Some(programs) => now_next_label_for(programs, now_unix),
        None => String::new(),
    }
}

// ------------------------------------------- guide cache / catch-up

/// Disk-cached guide lifetime. Inside it the cached guide paints
/// instantly; past it the cache still paints but a refresh is due
/// (stale-while-revalidate, failure keeps the old guide).
pub const EPG_CACHE_TTL_SECS: i64 = 12 * 3600;
/// Catch-up guide depth: past programmes are kept this far back
/// for the per-channel guide (bounded by the channel's own
/// advertised archive depth when smaller).
pub const CATCHUP_GUIDE_PAST_SECS: i64 = 7 * 86_400;

#[derive(Serialize, Deserialize)]
struct EpgCacheFile {
    v: u32,
    playlist_id: String,
    saved_at_unix: i64,
    guide: EpgGuide,
    #[serde(default)]
    names: HashMap<String, String>,
}

/// Persist a guide (programmes only — titles/times/descriptions,
/// no URLs or credentials) via the plain atomic store.
pub fn save_epg_cache(
    path: &std::path::Path,
    playlist_id: &str,
    guide: &EpgGuide,
    now: i64,
) -> bool {
    save_epg_cache_named(path, playlist_id, guide, &HashMap::new(), now)
}

pub fn save_epg_cache_named(
    path: &std::path::Path,
    playlist_id: &str,
    guide: &EpgGuide,
    names: &HashMap<String, String>,
    now: i64,
) -> bool {
    if guide.is_empty() {
        return false;
    }
    crate::store::save_json_atomic(
        path,
        &EpgCacheFile {
            v: 1,
            playlist_id: playlist_id.to_string(),
            saved_at_unix: now,
            guide: guide.clone(),
            names: names.clone(),
        },
    )
}

/// Load a cached guide for `playlist_id`, pruned to the rolling
/// window at load time. Returns `(guide, fresh)` where `fresh`
/// means inside [`EPG_CACHE_TTL_SECS`]; a stale cache is still
/// returned (paint it, refresh behind it).
pub fn load_epg_cache(
    path: &std::path::Path,
    playlist_id: &str,
    now: i64,
) -> Option<(EpgGuide, bool)> {
    load_epg_cache_named(path, playlist_id, now)
        .map(|(data, fresh)| (data.guide, fresh))
}

pub fn load_epg_cache_named(
    path: &std::path::Path,
    playlist_id: &str,
    now: i64,
) -> Option<(GuideData, bool)> {
    let file = crate::store::load_json::<EpgCacheFile>(path)?;
    if file.v != 1 || file.playlist_id != playlist_id {
        return None;
    }
    let programmes: Vec<EpgProgram> = file.guide.into_values().flatten().collect();
    let guide = guide_from_programmes(programmes, now);
    if guide.is_empty() {
        return None;
    }
    let mut names = file.names;
    names.retain(|key, _| guide.contains_key(key));
    Some((
        GuideData { guide, names },
        now - file.saved_at_unix <= EPG_CACHE_TTL_SECS,
    ))
}

/// Programmes for one channel from a guide, sorted by start
/// (guide-panel source when no on-demand fetch applies).
pub fn guide_programmes_for(guide: &EpgGuide, channel: &Channel) -> Vec<EpgProgram> {
    guide_programmes_for_mapped(guide, channel, None)
}

/// Guide programmes honouring a manual mapping first.
pub fn guide_programmes_for_mapped(
    guide: &EpgGuide,
    channel: &Channel,
    mapped_key: Option<&str>,
) -> Vec<EpgProgram> {
    let mapped: Option<&[EpgProgram]> =
        mapped_key.filter(|k| !k.is_empty()).and_then(|key| {
            guide
                .get(key)
                .map(|rows| rows.as_slice())
                .or_else(|| {
                    guide
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(key))
                        .map(|(_, rows)| rows.as_slice())
                })
        });
    let mut list = mapped
        .or_else(|| guide_lookup(guide, channel))
        .map(|rows| rows.to_vec())
        .unwrap_or_default();
    list.sort_by_key(|p| p.start_unix);
    list
}

/// On-demand per-channel guide with catch-up depth (past week):
///
/// * Xtream: `get_simple_data_table` (past + `has_archive`);
///   an empty answer falls back once to `get_short_epg`.
/// * Stalker: fresh handshake + `get_short_epg`; empty falls
///   back once to capped `get_epg_info` filtered to the channel.
/// * M3U: no per-channel endpoint exists — `Ok(empty)` tells the
///   caller to use the bulk XMLTV guide it already holds.
///
/// No blind retries: each endpoint is asked at most once.
pub fn fetch_channel_guide(
    config: &PlaylistConfig,
    channel: &Channel,
    now: i64,
) -> Result<Vec<EpgProgram>, String> {
    let normalized = config.normalized();
    with_fetch_options(&normalized, || {
        fetch_channel_guide_inner(&normalized, channel, now)
    })
}

fn fetch_channel_guide_inner(
    config: &PlaylistConfig,
    channel: &Channel,
    now: i64,
) -> Result<Vec<EpgProgram>, String> {
    let config = config.clone();
    let past = channel
        .catchup_days
        .map(|d| (d as i64 * 86_400).min(CATCHUP_GUIDE_PAST_SECS))
        .unwrap_or(CATCHUP_GUIDE_PAST_SECS);
    let offset_min = config.epg_offset_min;
    let keep = move |mut rows: Vec<EpgProgram>| -> Vec<EpgProgram> {
        shift_programmes(&mut rows, offset_min);
        rows.retain(|p| p.end_unix > now - past && p.start_unix < now + 48 * 3600);
        rows.sort_by_key(|p| p.start_unix);
        rows
    };
    match config.kind {
        PlaylistKind::M3u => Ok(Vec::new()),
        PlaylistKind::Xtream => {
            let stream_id = channel
                .id
                .strip_prefix("xtream:")
                .and_then(|s| s.parse::<i64>().ok())
                .ok_or_else(|| "لا يوجد دليل لهذه القناة".to_string())?;
            let xc = iptv::XtreamConfig::new(&config.url, &config.username, &config.password)
                .map_err(|e| e.arabic())?;
            let (status, bytes) =
                get_json_bytes_status(&xc.simple_epg_url(stream_id), JSON_CAP, 15)?;
            if (200..=299).contains(&status) {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    let rows = keep(iptv::parse_xtream_simple_epg(&v, &channel.id));
                    if !rows.is_empty() {
                        return Ok(rows);
                    }
                }
            }
            // One fallback to the forward-looking short EPG.
            let (status, bytes) =
                get_json_bytes_status(&xc.short_epg_url(stream_id, 50), JSON_CAP, 15)?;
            if !(200..=299).contains(&status) {
                return Err(arabic_http_error(status));
            }
            let v: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|_| "رد غير متوقع من مزود القنوات. حاول مجددًا".to_string())?;
            Ok(keep(iptv::parse_xtream_short_epg(&v, &channel.id)))
        }
        PlaylistKind::Stalker => {
            let raw_id = channel
                .id
                .strip_prefix("stalker:")
                .unwrap_or(&channel.id)
                .to_string();
            let sc = iptv::StalkerConfig::new(&config.url, &config.mac)
                .map_err(|e| e.arabic())?;
            let handshake = stalker_get(&sc.handshake_request(), JSON_CAP)?;
            let session = iptv::parse_stalker_handshake(&handshake).map_err(|e| e.arabic())?;
            let answer = stalker_get(&sc.short_epg_request(&session, &raw_id, 100), JSON_CAP)?;
            let rows = keep(iptv::parse_stalker_short_epg(&answer, &raw_id));
            if !rows.is_empty() {
                return Ok(rows);
            }
            let answer = stalker_get(&sc.epg_info_request(&session, 24 * 7), 16 * 1024 * 1024)?;
            let rows: Vec<EpgProgram> = iptv::parse_stalker_epg_info(&answer)
                .into_iter()
                .filter(|p| p.channel_id == raw_id)
                .collect();
            Ok(keep(rows))
        }
    }
}

/// Archive URL ladder + headers for one past programme. Playback
/// uses the first candidate; recording walks the ladder on HTTP
/// failure. Stalker links are minted fresh via `create_link`
/// here and never stored — the archive form is derived from that
/// fresh URL (Flussonic layout, then an `archive=` query variant).
pub fn resolve_catchup_urls(
    config: &PlaylistConfig,
    channel: &Channel,
    programme: &EpgProgram,
    panel_offset_secs: i64,
    now: i64,
) -> Result<(Vec<String>, Vec<(String, String)>), String> {
    let config = config.normalized();
    // Per-playlist correction in 30-minute steps; a corrected
    // start in the future (start-over) clamps to just-now.
    let (mut start, end) = policy::corrected_window(
        programme.start_unix,
        programme.end_unix,
        config.catchup_correction_min,
    );
    if start >= now {
        start = now - 60;
    }
    let end = end.max(start + 60);
    let (urls, headers) = match config.kind {
        PlaylistKind::Xtream => {
            let stream_id = channel
                .id
                .strip_prefix("xtream:")
                .and_then(|s| s.parse::<i64>().ok())
                .ok_or_else(|| "لا يوجد أرشيف لهذه القناة".to_string())?;
            let xc = iptv::XtreamConfig::new(&config.url, &config.username, &config.password)
                .map_err(|e| e.arabic())?;
            // Prefer m3u8 (seekable) with TS next in the ladder,
            // or the reverse when the owner turned the toggle off.
            let ext = if config.prefer_m3u8_catchup {
                "m3u8"
            } else {
                "ts"
            };
            (
                xc.timeshift_urls(stream_id, start, end, ext, panel_offset_secs),
                channel.headers.clone(),
            )
        }
        PlaylistKind::M3u => {
            let url = iptv::m3u_catchup_url(channel, start, end, now)
                .ok_or_else(|| "لا يعلن مصدر هذه القناة عن أرشيف".to_string())?;
            let mut urls = vec![url.clone()];
            // Container fallback ladder: m3u8 <-> ts variant of
            // the same archive URL, preferred form first.
            let variant = if url.contains(".m3u8") {
                Some(url.replace(".m3u8", ".ts"))
            } else if url.contains(".ts") {
                Some(url.replace(".ts", ".m3u8"))
            } else {
                None
            };
            if let Some(variant) = variant {
                if config.prefer_m3u8_catchup && variant.contains(".m3u8") {
                    urls.insert(0, variant);
                } else {
                    urls.push(variant);
                }
            }
            urls.dedup();
            (urls, channel.headers.clone())
        }
        PlaylistKind::Stalker => {
            let (fresh, headers) = resolve_channel_url(&config, channel)?;
            let mut urls = Vec::new();
            if let Some(u) = iptv::flussonic_archive_url(&fresh, start, end) {
                urls.push(u);
            }
            let sep = if fresh.contains('?') { '&' } else { '?' };
            urls.push(format!(
                "{fresh}{sep}archive={}&duration={}",
                start,
                (end - start).max(1)
            ));
            if !config.prefer_m3u8_catchup {
                urls.reverse();
            }
            urls.dedup();
            (urls, headers)
        }
    };
    Ok((urls, apply_playlist_ua(&config, headers)))
}

/// One Arabic account line for the live screen: status, expiry
/// (Saudi date), connection usage. No username, no host.
pub fn account_info_line(account: &iptv::XtreamAccount, now: i64) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(if account.is_active() {
        "الحساب مفعّل".to_string()
    } else if account.status.eq_ignore_ascii_case("expired") {
        "الحساب منتهٍ".to_string()
    } else {
        "الحساب غير مفعّل".to_string()
    });
    if account.is_trial {
        parts.push("تجريبي".to_string());
    }
    if let Some(exp) = account.exp_date_unix {
        let (y, mo, d, _, _, _) = iptv::unix_to_civil_utc(exp + SA_TZ_OFFSET_SECS);
        let days = (exp - now).div_euclid(86_400);
        if days >= 0 {
            parts.push(format!("ينتهي {y:04}-{mo:02}-{d:02} (بعد {days} يوم)"));
        } else {
            parts.push(format!("انتهى {y:04}-{mo:02}-{d:02}"));
        }
    }
    if let (Some(active), Some(max)) = (account.active_cons, account.max_connections) {
        parts.push(format!("الاتصالات {active} من {max}"));
    }
    parts.join(" • ")
}

/// Guide-row time label in Saudi time, e.g. `اليوم 21:00–22:30`
/// or `قبل 3 أيام 21:00–22:30` for archive rows.
pub fn programme_time_label(programme: &EpgProgram, now: i64) -> String {
    let day = |unix: i64| (unix + SA_TZ_OFFSET_SECS).div_euclid(86_400);
    let diff = day(programme.start_unix) - day(now);
    let when = match diff {
        0 => "اليوم".to_string(),
        -1 => "أمس".to_string(),
        1 => "غدًا".to_string(),
        d if d < 0 => format!("قبل {} أيام", -d),
        d => format!("بعد {d} أيام"),
    };
    format!(
        "{when} {}–{}",
        hhmm_sa(programme.start_unix),
        hhmm_sa(programme.end_unix)
    )
}

// ---------------------------------------------------------- recording

/// Hard ceiling for one saved programme (a 2h HD TS archive is
/// roughly 4–8 GiB; beyond this something is wrong).
pub const RECORDING_CAP_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// No bytes for this long = stalled; abort instead of hanging.
pub const RECORDING_STALL_SECS: u64 = 30;

/// Saved-programme metadata. Title/channel/time only — the
/// archive URL (credentials/token) is never persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingMeta {
    pub id: String,
    pub title: String,
    pub channel_name: String,
    pub playlist_id: String,
    pub channel_id: String,
    pub start_unix: i64,
    pub end_unix: i64,
    pub saved_at_unix: i64,
    /// File name inside the recordings directory (not a path).
    pub file_name: String,
    pub size_bytes: u64,
}

/// Safe file name for a recording: sanitized title + start stamp.
pub fn recording_file_name(title: &str, start_unix: i64) -> String {
    let clean: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let clean = clean.trim().trim_matches('_');
    let stem: String = clean.chars().take(60).collect();
    let stem = if stem.trim().is_empty() { "تسجيل".to_string() } else { stem };
    format!("{stem}-{start_unix}.ts")
}

pub fn load_recordings(path: &std::path::Path) -> Vec<RecordingMeta> {
    crate::store::load_json::<Vec<RecordingMeta>>(path).unwrap_or_default()
}

pub fn save_recordings(path: &std::path::Path, recordings: &[RecordingMeta]) -> bool {
    crate::store::save_json_atomic(path, &recordings)
}

/// Why a recording attempt failed, in UI-ready Arabic. `cancelled`
/// separates an owner cancel from a provider failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordError {
    pub message: String,
    pub cancelled: bool,
}

fn record_err(message: &str) -> RecordError {
    RecordError {
        message: message.to_string(),
        cancelled: false,
    }
}

/// Download an archive programme to `dest`, walking the URL
/// ladder until one answers with a real media body. Streaming
/// with a hard cap, a stall timeout and a cancel flag; progress
/// reports `(bytes_done, content_length)`. HLS playlists are
/// refused (a `.m3u8` is a segment list, not a recording — saving
/// it would fake a file), as are HTML error pages. A partial file
/// is removed on every failure path. No blind retry: each ladder
/// URL is asked once, and once bytes flow a failure ends the job.
pub fn record_archive(
    urls: &[String],
    headers: &[(String, String)],
    dest: &std::path::Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<u64, RecordError> {
    let mut last_error = record_err("تعذّر حفظ البرنامج من المزود");
    for url in urls {
        if cancel.load(Ordering::SeqCst) {
            return Err(RecordError {
                message: "أُلغي الحفظ".to_string(),
                cancelled: true,
            });
        }
        match record_one(url, headers, dest, cancel, progress) {
            Ok(bytes) => return Ok(bytes),
            Err(e) if e.cancelled => return Err(e),
            Err(e) => last_error = e,
        }
    }
    Err(last_error)
}

fn record_one(
    url: &str,
    headers: &[(String, String)],
    dest: &std::path::Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<u64, RecordError> {
    use std::io::Write;
    if !is_http_url(url) {
        return Err(record_err("رابط الأرشيف غير صحيح"));
    }
    let mut req = agent().get(url);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req
        .config()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        // Total-body budget as a backstop; the stall watcher below
        // is the real liveness check.
        .timeout_recv_body(Some(Duration::from_secs(3 * 3600)))
        .timeout_global(None)
        .build()
        .call()
        .map_err(|_| record_err("تعذّر الاتصال بالمزود لحفظ البرنامج"))?;
    let status = resp.status().as_u16();
    if !(200..=299).contains(&status) {
        return Err(record_err(&arabic_http_error(status)));
    }
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("mpegurl") || content_type.contains("text/html") {
        return Err(record_err(
            "المزود يقدّم هذا الأرشيف كقائمة تشغيل HLS، لا كملف قابل للحفظ",
        ));
    }
    let total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if total.is_some_and(|t| t > RECORDING_CAP_BYTES) {
        return Err(record_err("حجم البرنامج أكبر من الحد المسموح للحفظ"));
    }
    // Reader thread + channel so a stalled body times out instead
    // of blocking the worker forever.
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, ()>>();
    let mut reader = resp.into_body().into_reader();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(Ok(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = tx.send(Err(()));
                    break;
                }
            }
        }
    });
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut file = std::fs::File::create(dest)
        .map_err(|_| record_err("تعذّرت الكتابة على الجهاز لحفظ البرنامج"))?;
    let mut written: u64 = 0;
    let mut first = true;
    let result = (|| -> Result<u64, RecordError> {
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(RecordError {
                    message: "أُلغي الحفظ".to_string(),
                    cancelled: true,
                });
            }
            match rx.recv_timeout(Duration::from_secs(RECORDING_STALL_SECS)) {
                Ok(Ok(chunk)) => {
                    if first {
                        first = false;
                        // HLS body despite the headers: refuse.
                        if chunk.starts_with(b"#EXTM3U") {
                            return Err(record_err(
                                "المزود يقدّم هذا الأرشيف كقائمة تشغيل HLS، لا كملف قابل للحفظ",
                            ));
                        }
                    }
                    written += chunk.len() as u64;
                    if written > RECORDING_CAP_BYTES {
                        return Err(record_err("حجم البرنامج أكبر من الحد المسموح للحفظ"));
                    }
                    file.write_all(&chunk)
                        .map_err(|_| record_err("تعذّرت الكتابة على الجهاز لحفظ البرنامج"))?;
                    progress(written, total);
                }
                Ok(Err(())) => {
                    return Err(record_err("انقطع الاتصال أثناء حفظ البرنامج"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(record_err("توقف إرسال المزود أثناء حفظ البرنامج"));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if written == 0 {
            return Err(record_err("أرسل المزود ملفًا فارغًا"));
        }
        file.flush()
            .map_err(|_| record_err("تعذّرت الكتابة على الجهاز لحفظ البرنامج"))?;
        Ok(written)
    })();
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result
}

// ------------------------------------------------------------ upcoming

fn jstr(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Pure TMDB-details → countdown item. `tmdb_kind` is the resolved
/// `"tv"`/`"movie"`; `library` supplies fallback title/poster and
/// the stable title id. Items released more than 7 days ago (the
/// notify grace window) or with no date are dropped honestly.
/// Cast ids: followed actors first (scanning the full cast), then
/// billing order, capped at 30.
fn countdown_from_tmdb_details(
    v: &serde_json::Value,
    tmdb_kind: &str,
    library: &UpcomingLibraryItem,
    followed_actors: &[i64],
    now_unix: i64,
) -> Option<CountdownItem> {
    let (_kind, item_id, lib_name, lib_poster) = library;
    let title = {
        let t = if tmdb_kind == "tv" {
            jstr(v, "name")
        } else {
            jstr(v, "title")
        };
        if t.is_empty() {
            lib_name.clone()
        } else {
            t
        }
    };
    if title.is_empty() {
        return None;
    }
    let poster = lib_poster.clone().filter(|p| !p.trim().is_empty()).or_else(|| {
        let path = jstr(v, "poster_path");
        if path.is_empty() {
            None
        } else {
            Some(format!("https://image.tmdb.org/t/p/w342{path}"))
        }
    });

    let cast_ids: Vec<i64> = v
        .get("credits")
        .and_then(|c| c.get("cast"))
        .and_then(|c| c.as_array())
        .map(|cast| {
            cast.iter()
                .filter_map(|m| m.get("id").and_then(|x| x.as_i64()))
                .filter(|id| *id > 0)
                .collect()
        })
        .unwrap_or_default();
    let mut person_ids: Vec<i64> = cast_ids
        .iter()
        .copied()
        .filter(|id| followed_actors.contains(id))
        .collect();
    for id in cast_ids {
        if person_ids.len() >= 30 {
            break;
        }
        if !person_ids.contains(&id) {
            person_ids.push(id);
        }
    }

    let today_days = civil_date_at(now_unix, SA_TZ_OFFSET_SECS).to_days();
    let recent_enough = |date: &str| {
        CivilDate::parse(date).is_some_and(|d| d.to_days() >= today_days - 7)
    };

    let item = if tmdb_kind == "tv" {
        let next = v.get("next_episode_to_air").filter(|n| !n.is_null())?;
        let air_date = jstr(next, "air_date");
        if !recent_enough(&air_date) {
            return None;
        }
        let season = next
            .get("season_number")
            .and_then(|x| x.as_i64())
            .unwrap_or(0)
            .max(0) as u32;
        let episode = next
            .get("episode_number")
            .and_then(|x| x.as_i64())
            .unwrap_or(0)
            .max(0) as u32;
        let season_episode_count = v
            .get("seasons")
            .and_then(|s| s.as_array())
            .and_then(|seasons| {
                seasons.iter().find(|s| {
                    s.get("season_number").and_then(|x| x.as_i64()) == Some(season as i64)
                })
            })
            .and_then(|s| s.get("episode_count").and_then(|x| x.as_i64()))
            .unwrap_or(0)
            .max(0) as u32;
        let finale = episode_type_is_finale(&jstr(next, "episode_type"))
            || is_season_finale(episode, season_episode_count);
        CountdownItem::episode(item_id.clone(), title, season, episode, air_date)
            .with_detail(jstr(next, "name"))
            .with_finale(finale)
    } else {
        let release_date = jstr(v, "release_date");
        if !recent_enough(&release_date) {
            return None;
        }
        CountdownItem::movie(item_id.clone(), title, release_date)
    };
    Some(
        item.with_poster(poster)
            .with_followed(true)
            .with_person_ids(person_ids),
    )
}

fn fetch_one_upcoming(
    key: &Secret,
    library: &UpcomingLibraryItem,
    followed_actors: &[i64],
    now: i64,
) -> Option<CountdownItem> {
    let (kind, item_id, _, _) = library;
    let app_kind = if kind == "series" || kind == "tv" {
        "series"
    } else {
        "movie"
    };
    // tmdb_resolve: "tmdb:<id>" direct, "tt…" via /find (imdb).
    // Other id spaces (kitsu:, …) resolve to Err and are skipped.
    let mut cache: HashMap<String, (String, i64)> = HashMap::new();
    let (tmdb_kind, tmdb_id) = tmdb_resolve(key, app_kind, item_id, &mut cache).ok()?;
    // Lighter than details::tmdb_details (credits only): upcoming
    // needs next_episode_to_air / release_date / status / cast ids.
    let v = tmdb_get(
        key,
        &format!("/3/{tmdb_kind}/{tmdb_id}?language=ar-SA&append_to_response=credits"),
    )
    .ok()?;
    countdown_from_tmdb_details(&v, &tmdb_kind, library, followed_actors, now)
}

/// Upcoming episodes/releases for library titles, soonest first.
/// Honest empty vec without a TMDB key (or with an empty key /
/// empty library) — never invented dates. At most 6 worker
/// threads; per-title failures (unresolvable id, network, ended
/// series, old release) skip that title only.
pub fn fetch_upcoming(
    tmdb_key: Option<&Secret>,
    library: &[UpcomingLibraryItem],
    followed_actors: &[i64],
) -> Vec<CountdownItem> {
    let Some(key) = tmdb_key.filter(|k| !k.is_empty()) else {
        return Vec::new();
    };
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let titles: Vec<UpcomingLibraryItem> = library
        .iter()
        .filter(|(kind, id, _, _)| seen.insert((kind.clone(), id.clone())))
        .take(MAX_UPCOMING_TITLES)
        .cloned()
        .collect();
    if titles.is_empty() {
        return Vec::new();
    }
    let now = now_unix();
    let next_index = AtomicUsize::new(0);
    let results: Mutex<Vec<CountdownItem>> = Mutex::new(Vec::new());
    let workers = titles.len().min(6);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next_index.fetch_add(1, Ordering::Relaxed);
                let Some(item) = titles.get(i) else { break };
                if let Some(found) = fetch_one_upcoming(key, item, followed_actors, now) {
                    results.lock().unwrap().push(found);
                }
            });
        }
    });
    let mut items = results.into_inner().unwrap_or_default();
    let mut seen_ids: HashSet<String> = HashSet::new();
    items.retain(|item| seen_ids.insert(item.id.clone()));
    upcoming::sort_upcoming(&mut items, SA_TZ_OFFSET_SECS);
    items
}

// -------------------------------------------------------------- AniList

/// Current AniList season at an instant (Saudi date).
fn current_anime_season(now_unix: i64) -> (AnimeSeason, i32) {
    anime_season_for_date(civil_date_at(now_unix, SA_TZ_OFFSET_SECS))
}

/// Seasonal anime for an explicit season: top 100 by popularity
/// (two GraphQL pages of 50, sequential — AniList rate limits).
pub fn fetch_anilist_season(
    season: AnimeSeason,
    season_year: i32,
) -> Result<Vec<AnilistTitle>, String> {
    let mut titles: Vec<AnilistTitle> = Vec::new();
    for page in 1..=2u32 {
        let body = upcoming::anilist_seasonal_request(season, season_year, page, 50);
        let v = post_json(upcoming::ANILIST_GRAPHQL_URL, &body, JSON_CAP, 15)?;
        let parsed = parse_anilist_seasonal(&v)
            .map_err(|_| "رد غير متوقع من AniList. حاول مجددًا".to_string())?;
        let has_next = parsed.page_info.has_next_page;
        titles.extend(parsed.titles);
        if !has_next {
            break;
        }
    }
    Ok(titles)
}

/// This season's anime (see [`fetch_anilist_season`]).
pub fn fetch_anilist_seasonal() -> Result<Vec<AnilistTitle>, String> {
    let (season, year) = current_anime_season(now_unix());
    fetch_anilist_season(season, year)
}

// ---------------------------------------------------------------- tests


// ---------------------------------------------------------- VOD / series

/// One fetched VOD section (movies or series) with its bounded
/// stage outcomes. Items are the full section; the UI windows
/// the published model (200 at a time) so 50k movies never
/// become 50k rows.
pub struct VodSection {
    pub kind: iptv::VodKind,
    pub groups: Vec<iptv::Group>,
    pub items: Vec<iptv::VodItem>,
    pub warnings: Vec<String>,
    pub stages: Vec<(LoadStage, StageOutcome)>,
    pub timings: StageTimings,
    pub elapsed_ms: u128,
}

impl fmt::Debug for VodSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VodSection")
            .field("kind", &self.kind)
            .field("groups", &self.groups.len())
            .field("items", &self.items.len())
            .field("elapsed_ms", &self.elapsed_ms)
            .finish()
    }
}

fn vod_stage(kind: iptv::VodKind) -> LoadStage {
    match kind {
        iptv::VodKind::Movie => LoadStage::Vod,
        iptv::VodKind::Series => LoadStage::Series,
    }
}

/// Fetch one VOD section lazily (only when the owner opens it).
/// M3U playlists have no VOD API: an honest empty section with
/// the reason, not a fake list. Every leg is deadline-bounded;
/// Stalker paging stops at the stage deadline and returns what
/// arrived with a warning instead of spinning forever.
pub fn fetch_vod_section(
    config: &PlaylistConfig,
    kind: iptv::VodKind,
) -> Result<VodSection, String> {
    let config = config.normalized();
    with_fetch_options(&config, || {
        let started = Instant::now();
        let mut section = match config.kind {
            PlaylistKind::M3u => VodSection {
                kind,
                groups: Vec::new(),
                items: Vec::new(),
                warnings: vec![
                    "قوائم M3U لا تحمل قسم أفلام/مسلسلات منفصلًا لدى المزود".into(),
                ],
                stages: vec![(vod_stage(kind), StageOutcome::Empty)],
                timings: StageTimings::default(),
                elapsed_ms: 0,
            },
            PlaylistKind::Xtream => fetch_xtream_vod(&config, kind)?,
            PlaylistKind::Stalker => fetch_stalker_vod(&config, kind)?,
        };
        section.elapsed_ms = started.elapsed().as_millis();
        section.timings.first_channel_ms = Some(section.elapsed_ms as u64);
        Ok(section)
    })
}

fn fetch_xtream_vod(
    config: &PlaylistConfig,
    kind: iptv::VodKind,
) -> Result<VodSection, String> {
    let xc = iptv::XtreamConfig::new(&config.url, &config.username, &config.password)
        .map_err(|e| e.arabic())?;
    let mut timings = StageTimings {
        dns_ms: measure_dns_ms(&xc.base_url),
        ..Default::default()
    };
    let mut warnings = Vec::new();
    // Categories first (names for groups), bounded and non-fatal.
    let categories_url = match kind {
        iptv::VodKind::Movie => xc.vod_categories_url(),
        iptv::VodKind::Series => xc.series_categories_url(),
    };
    let categories = match get_json_bytes_status(&categories_url, JSON_CAP, 6) {
        Ok((status, bytes)) if (200..=299).contains(&status) => {
            serde_json::from_slice::<serde_json::Value>(&bytes)
                .map(|v| iptv::parse_xtream_categories(&v))
                .unwrap_or_default()
        }
        _ => {
            warnings.push(
                "تعذّر جلب أسماء مجموعات القسم؛ تظهر المجموعات بأرقامها مؤقتًا".into(),
            );
            Vec::new()
        }
    };
    let items_url = match kind {
        iptv::VodKind::Movie => xc.vod_streams_url(None),
        iptv::VodKind::Series => xc.series_list_url(None),
    };
    let (status, bytes, headers_ms, body_ms) = get_bytes_status_timed(
        &items_url,
        XTREAM_VOD_CAP,
        &[("Accept", "application/json")],
        LoadStage::Vod.deadline_secs(),
    )?;
    timings.headers_ms = Some(headers_ms);
    timings.body_ms = Some(body_ms);
    if !(200..=299).contains(&status) {
        return Err(arabic_http_error(status));
    }
    let parse_started = Instant::now();
    let body_len = bytes.len();
    let items = match iptv::parse_xtream_vod_bytes(&bytes, kind, Some(&xc), &categories) {
        Some(items) => items,
        None => {
            let value: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|_| "رد غير متوقع من مزود القنوات. حاول مجددًا".to_string())?;
            // Auth/bouquet wrapper is an honest error, not empty.
            if value.get("user_info").is_some() {
                return Err("رفض المزود قراءة هذا القسم لهذا الحساب".into());
            }
            match kind {
                iptv::VodKind::Movie => {
                    iptv::parse_xtream_vod_streams(&value, Some(&xc), &categories)
                }
                iptv::VodKind::Series => iptv::parse_xtream_series_list(&value, &categories),
            }
        }
    };
    drop(bytes);
    if items.is_empty() && body_len > 2 {
        warnings.push(format!(
            "وصل رد القسم ({body_len} بايت) دون أعمال مقروءة — شكل غير متوقع من المزود"
        ));
    }
    timings.parse_ms = Some(parse_started.elapsed().as_millis() as u64);
    let index_started = Instant::now();
    let groups = iptv::vod_groups(&items, &categories);
    timings.index_ms = Some(index_started.elapsed().as_millis() as u64);
    let stages = vec![
        (
            LoadStage::Categories,
            StageOutcome::from_count(groups.len()),
        ),
        (vod_stage(kind), StageOutcome::from_count(items.len())),
    ];
    Ok(VodSection {
        kind,
        groups,
        items,
        warnings,
        stages,
        timings,
        elapsed_ms: 0,
    })
}

fn stalker_session(
    config: &PlaylistConfig,
) -> Result<(iptv::StalkerConfig, iptv::StalkerSession), String> {
    let sc = iptv::StalkerConfig::new(&config.url, &config.mac).map_err(|e| e.arabic())?;
    let handshake = stalker_get(&sc.handshake_request(), JSON_CAP)?;
    let session = iptv::parse_stalker_handshake(&handshake).map_err(|e| e.arabic())?;
    Ok((sc, session))
}

fn fetch_stalker_vod(
    config: &PlaylistConfig,
    kind: iptv::VodKind,
) -> Result<VodSection, String> {
    let started = Instant::now();
    let mut timings = StageTimings {
        dns_ms: measure_dns_ms(&config.url),
        ..Default::default()
    };
    let (sc, session) = stalker_session(config)?;
    let mut warnings = Vec::new();
    let categories = match stalker_get(&sc.vod_categories_request(&session), JSON_CAP) {
        Ok(v) => iptv::parse_stalker_vod_categories(&v),
        Err(_) => {
            warnings.push(
                "تعذّر جلب أسماء مجموعات القسم؛ تظهر المجموعات بأرقامها مؤقتًا".into(),
            );
            Vec::new()
        }
    };
    // Paged ordered list, deadline-bounded: partial results with
    // a warning beat an eternal spinner on a huge portal.
    let deadline = Duration::from_secs(vod_stage(kind).deadline_secs());
    let mut items: Vec<iptv::VodItem> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut page = 0u32;
    let mut total_seen = 0usize;
    loop {
        if started.elapsed() >= deadline {
            warnings.push("انتهت مهلة التحميل — يُعرض ما وصل من القسم".into());
            break;
        }
        let answer = match stalker_get(
            &sc.vod_ordered_list_request(&session, None, None, page),
            XTREAM_STREAMS_CAP,
        ) {
            Ok(v) => v,
            Err(e) => {
                if items.is_empty() && page == 0 {
                    return Err(e);
                }
                warnings.push("توقف جلب القسم عند صفحة لاحقة — يُعرض ما وصل".into());
                break;
            }
        };
        let (total, _per_page) = stalker_page_info(&answer);
        let rows = iptv::parse_stalker_vod_items(&answer, Some(&sc), &categories);
        let row_count = rows.len();
        total_seen += row_count;
        let mut fresh = 0usize;
        for item in rows {
            if item.kind == kind && seen.insert(item.id.clone()) {
                items.push(item);
                fresh += 1;
            }
        }
        page += 1;
        if row_count == 0
            || (total > 0 && total_seen >= total)
            || items.len() >= iptv::MAX_VOD_ITEMS
            || page >= 1000
        {
            break;
        }
        let _ = fresh;
    }
    timings.parse_ms = Some(started.elapsed().as_millis() as u64);
    let index_started = Instant::now();
    let groups = iptv::vod_groups(&items, &categories);
    timings.index_ms = Some(index_started.elapsed().as_millis() as u64);
    let stages = vec![
        (
            LoadStage::Categories,
            StageOutcome::from_count(groups.len()),
        ),
        (vod_stage(kind), StageOutcome::from_count(items.len())),
    ];
    Ok(VodSection {
        kind,
        groups,
        items,
        warnings,
        stages,
        timings,
        elapsed_ms: 0,
    })
}

/// Detail for one VOD item: movie info (plot/poster/ext) or
/// series episodes. Xtream: `get_vod_info` / `get_series_info`.
/// Stalker: episodes via ordered-list behind the item; movies
/// already carry everything the portal gave, so detail is the
/// item itself (honest, no invented metadata).
pub fn fetch_vod_detail(
    config: &PlaylistConfig,
    item: &iptv::VodItem,
) -> Result<(iptv::VodItem, Vec<iptv::Episode>), String> {
    let config = config.normalized();
    with_fetch_options(&config, || {
        match config.kind {
            PlaylistKind::M3u => Ok((item.clone(), Vec::new())),
            PlaylistKind::Xtream => {
                let xc = iptv::XtreamConfig::new(
                    &config.url,
                    &config.username,
                    &config.password,
                )
                .map_err(|e| e.arabic())?;
                let provider_id = item
                    .provider_id()
                    .ok_or_else(|| "لا توجد تفاصيل لهذا العمل".to_string())?
                    .to_string();
                match item.kind {
                    iptv::VodKind::Movie => {
                        let (status, bytes) = get_json_bytes_status(
                            &xc.vod_info_url(&provider_id),
                            JSON_CAP,
                            LoadStage::Detail.deadline_secs(),
                        )?;
                        if !(200..=299).contains(&status) {
                            // Detail failure never blocks playback
                            // of the already-known movie URL.
                            return Ok((item.clone(), Vec::new()));
                        }
                        let value: serde_json::Value =
                            serde_json::from_slice(&bytes).map_err(|_| {
                                "رد غير متوقع من مزود القنوات. حاول مجددًا".to_string()
                            })?;
                        Ok((
                            iptv::parse_xtream_vod_info(&value, item.clone(), Some(&xc)),
                            Vec::new(),
                        ))
                    }
                    iptv::VodKind::Series => {
                        let (status, bytes) = get_json_bytes_status(
                            &xc.series_info_url(&provider_id),
                            XTREAM_STREAMS_CAP,
                            LoadStage::Detail.deadline_secs(),
                        )?;
                        if !(200..=299).contains(&status) {
                            return Err(arabic_http_error(status));
                        }
                        let value: serde_json::Value =
                            serde_json::from_slice(&bytes).map_err(|_| {
                                "رد غير متوقع من مزود القنوات. حاول مجددًا".to_string()
                            })?;
                        Ok(iptv::parse_xtream_series_info(
                            &value,
                            item.clone(),
                            Some(&xc),
                        ))
                    }
                }
            }
            PlaylistKind::Stalker => {
                if item.kind == iptv::VodKind::Movie {
                    return Ok((item.clone(), Vec::new()));
                }
                let (sc, session) = stalker_session(&config)?;
                let provider_id = item
                    .provider_id()
                    .ok_or_else(|| "لا توجد حلقات لهذا العمل".to_string())?
                    .to_string();
                // Seasons/episodes may page; bounded like the section.
                let started = Instant::now();
                let mut episodes: Vec<iptv::Episode> = Vec::new();
                let mut page = 0u32;
                loop {
                    if started.elapsed()
                        >= Duration::from_secs(LoadStage::Detail.deadline_secs())
                    {
                        break;
                    }
                    let answer = stalker_get(
                        &sc.vod_ordered_list_request(
                            &session,
                            None,
                            Some(&provider_id),
                            page,
                        ),
                        XTREAM_STREAMS_CAP,
                    )?;
                    let (total, _per_page) = stalker_page_info(&answer);
                    let rows = iptv::parse_stalker_episodes(&answer, item);
                    let row_count = rows.len();
                    episodes.extend(rows);
                    page += 1;
                    if row_count == 0
                        || (total > 0 && episodes.len() >= total)
                        || page >= 100
                    {
                        break;
                    }
                }
                episodes.sort_by_key(|e| (e.season, e.number));
                episodes.dedup_by(|a, b| a.season == b.season && a.number == b.number);
                Ok((item.clone(), episodes))
            }
        }
    })
}

/// Playable `(url, headers)` for a movie item. Xtream URLs are
/// rebuilt from the id when missing (snapshot rows); Stalker
/// cmds are exchanged fresh via `create_link` (type=vod).
pub fn resolve_vod_url(
    config: &PlaylistConfig,
    item: &iptv::VodItem,
) -> Result<(String, Vec<(String, String)>), String> {
    let config = config.normalized();
    with_fetch_options(&config, || {
        let (url, headers) = match config.kind {
            PlaylistKind::Xtream => {
                let xc = iptv::XtreamConfig::new(
                    &config.url,
                    &config.username,
                    &config.password,
                )
                .map_err(|e| e.arabic())?;
                let provider_id = item
                    .provider_id()
                    .ok_or_else(|| "لا يوجد رابط تشغيل لهذا العمل".to_string())?;
                (
                    item.url.clone().unwrap_or_else(|| {
                        xc.movie_url(
                            provider_id,
                            item.container_ext.as_deref().unwrap_or("mp4"),
                        )
                    }),
                    Vec::new(),
                )
            }
            PlaylistKind::Stalker => {
                if let Some(url) = item.url.as_deref().filter(|u| !u.is_empty()) {
                    (url.to_string(), vec![("User-Agent".into(), MAG_USER_AGENT.into())])
                } else {
                    let cmd = item
                        .resolve_cmd
                        .as_deref()
                        .ok_or_else(|| "لا يوجد رابط تشغيل لهذا العمل".to_string())?;
                    let (sc, session) = stalker_session(&config)?;
                    let answer = stalker_get(
                        &sc.create_link_typed_request(&session, "vod", cmd, "0"),
                        JSON_CAP,
                    )?;
                    let url = iptv::parse_stalker_create_link(&answer).ok_or_else(|| {
                        "رفض المزود إصدار رابط لهذا العمل الآن".to_string()
                    })?;
                    (url, vec![("User-Agent".into(), MAG_USER_AGENT.into())])
                }
            }
            PlaylistKind::M3u => {
                return Err("لا يوجد رابط تشغيل لهذا العمل".into());
            }
        };
        Ok((url, apply_playlist_ua(&config, headers)))
    })
}

/// Playable `(url, headers)` for one episode. Stalker links are
/// minted fresh with the episode's `series` parameter.
pub fn resolve_episode_url(
    config: &PlaylistConfig,
    episode: &iptv::Episode,
) -> Result<(String, Vec<(String, String)>), String> {
    let config = config.normalized();
    with_fetch_options(&config, || {
        let (url, headers) = match config.kind {
            PlaylistKind::Xtream => {
                if let Some(url) = episode.url.as_deref().filter(|u| !u.is_empty()) {
                    (url.to_string(), Vec::new())
                } else {
                    let xc = iptv::XtreamConfig::new(
                        &config.url,
                        &config.username,
                        &config.password,
                    )
                    .map_err(|e| e.arabic())?;
                    let provider_id = episode
                        .id
                        .rsplit(':')
                        .next()
                        .ok_or_else(|| "لا يوجد رابط تشغيل لهذه الحلقة".to_string())?;
                    (
                        xc.episode_url(
                            provider_id,
                            episode.container_ext.as_deref().unwrap_or("mp4"),
                        ),
                        Vec::new(),
                    )
                }
            }
            PlaylistKind::Stalker => {
                let cmd = episode
                    .resolve_cmd
                    .as_deref()
                    .ok_or_else(|| "لا يوجد رابط تشغيل لهذه الحلقة".to_string())?;
                let (sc, session) = stalker_session(&config)?;
                let series = episode
                    .series_param
                    .clone()
                    .unwrap_or_else(|| episode.number.to_string());
                let answer = stalker_get(
                    &sc.create_link_typed_request(&session, "vod", cmd, &series),
                    JSON_CAP,
                )?;
                let url = iptv::parse_stalker_create_link(&answer).ok_or_else(|| {
                    "رفض المزود إصدار رابط لهذه الحلقة الآن".to_string()
                })?;
                (url, vec![("User-Agent".into(), MAG_USER_AGENT.into())])
            }
            PlaylistKind::M3u => {
                return Err("لا يوجد رابط تشغيل لهذه الحلقة".into());
            }
        };
        Ok((url, apply_playlist_ua(&config, headers)))
    })
}


#[cfg(test)]
mod tests {
    use super::*;

    fn channel(id: &str, epg_id: Option<&str>) -> Channel {
        let mut c = Channel::new(id, "قناة الاختبار");
        c.epg_id = epg_id.map(str::to_string);
        c
    }

    fn program(channel_id: &str, title: &str, start: i64, end: i64) -> EpgProgram {
        EpgProgram {
            channel_id: channel_id.into(),
            title: title.into(),
            description: None,
            start_unix: start,
            end_unix: end,
            has_archive: false,
        }
    }

    #[test]
    fn config_debug_redacted_and_serde_defaults() {
        let cfg = PlaylistConfig::new_xtream(
            "p1",
            "قائمتي",
            "http://host.example:8080/get.php?username=u&password=p",
            "secret-user",
            "secret-pass",
        );
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("secret"), "{dbg}");
        assert!(!dbg.contains("password=p"), "{dbg}");
        assert!(dbg.contains("host.example"), "{dbg}");
        // Old stored JSON without the newer fields still loads.
        let old: PlaylistConfig = serde_json::from_str(
            r#"{"id":"p1","name":"x","kind":"stalker","url":"http://h.example","mac":"00:1A:79:00:00:01"}"#,
        )
        .unwrap();
        assert!(!old.health_opt_in);
        assert_eq!(old.username, "");
        assert!(old.validate().is_ok());
        assert!(PlaylistConfig::new_m3u("p", "x", "ftp://h.example/x.m3u")
            .validate()
            .is_err());
        assert!(PlaylistConfig::new_xtream("p", "x", "http://h.example", "", "")
            .validate()
            .is_err());
        // Credentials recovered from a pasted get.php link validate.
        assert!(PlaylistConfig::new_xtream(
            "p",
            "x",
            "http://h.example/get.php?username=u&password=p",
            "",
            ""
        )
        .validate()
        .is_ok());
    }

    #[test]
    fn guide_prunes_sorts_dedupes() {
        let now = 1_800_000_000;
        let guide = guide_from_programmes(
            vec![
                program("a", "التالي", now + 3600, now + 7200),
                program("a", "الآن", now - 1800, now + 1800),
                program("a", "الآن", now - 1800, now + 1800), // dup
                program("a", "قديم", now - 90_000, now - 80_000),
                program("b", "بعيد", now + 30 * 86_400, now + 30 * 86_400 + 3600),
            ],
            now,
        );
        let a = &guide["a"];
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].title, "الآن");
        assert_eq!(a[1].title, "التالي");
        assert!(!guide.contains_key("b"));
    }

    #[test]
    fn now_next_label_variants() {
        // 2026-12-13 18:00 UTC = 21:00 Saudi.
        let now = 1_797_120_000 + 18 * 3600;
        let mut guide: EpgGuide = HashMap::new();
        guide.insert(
            "News.TV".into(),
            vec![
                program("News.TV", "نشرة الأخبار", now - 1800, now + 1800),
                program("News.TV", "فيلم السهرة", now + 1800, now + 7200),
            ],
        );
        // epg_id lookup is case-insensitive against guide keys.
        let label = now_next_label(&guide, &channel("m3u:1", Some("news.tv")), now);
        assert_eq!(label, "الآن: نشرة الأخبار • التالي: فيلم السهرة 21:30");
        // Nothing known -> empty (UI hides the line).
        assert_eq!(now_next_label(&guide, &channel("m3u:2", None), now), "");
        assert_eq!(now_next_label(&EpgGuide::new(), &channel("x", None), now), "");
        // Gap: only next.
        let label = now_next_label(&guide, &channel("m3u:1", Some("News.TV")), now - 7200);
        assert_eq!(label, "التالي: نشرة الأخبار 20:30");
    }

    #[test]
    fn resolve_direct_and_xtream_fallback() {
        let mut ch = channel("m3u:1", None);
        ch.url = Some("http://cdn.example/live.m3u8".into());
        ch.headers = vec![("User-Agent".into(), "X".into())];
        let cfg = PlaylistConfig::new_m3u("p", "x", "http://h.example/list.m3u");
        let (url, headers) = resolve_channel_url(&cfg, &ch).unwrap();
        assert_eq!(url, "http://cdn.example/live.m3u8");
        assert_eq!(headers.len(), 1);
        // M3U channel without a URL cannot resolve.
        assert!(resolve_channel_url(&cfg, &channel("m3u:2", None)).is_err());
        // Xtream channel id rebuilds the stream URL from account.
        let cfg = PlaylistConfig::new_xtream("p", "x", "http://h.example:8080", "u", "p");
        let (url, _) = resolve_channel_url(&cfg, &channel("xtream:42", None)).unwrap();
        assert_eq!(url, "http://h.example:8080/live/u/p/42.ts");
    }

    #[test]
    fn health_probe_rejects_non_http_without_network() {
        assert_eq!(health_probe("", &[]), None);
        assert_eq!(health_probe("ftp://h.example/x", &[]), None);
        assert_eq!(health_probe("not a url", &[]), None);
    }

    #[test]
    fn relative_epg_url_resolution() {
        assert_eq!(
            resolve_relative("http://h.example/lists/a.m3u", "epg.xml"),
            "http://h.example/lists/epg.xml"
        );
        assert_eq!(
            resolve_relative("http://h.example/lists/a.m3u?token=t", "/epg.xml"),
            "http://h.example/epg.xml"
        );
        assert_eq!(
            resolve_relative("http://h.example/a.m3u", "https://e.example/g.xml"),
            "https://e.example/g.xml"
        );
    }

    #[test]
    fn stalker_page_info_tolerant() {
        let v = serde_json::json!({"js": {"total_items": "120", "max_page_items": 14}});
        assert_eq!(stalker_page_info(&v), (120, 14));
        assert_eq!(stalker_page_info(&serde_json::json!({})), (0, 0));
    }

    #[test]
    fn upcoming_from_tmdb_tv_movie_and_stale() {
        // 2026-12-13 03:00 Saudi.
        let now = 1_797_120_000;
        let lib: UpcomingLibraryItem = (
            "series".into(),
            "tt123".into(),
            "اسم المكتبة".into(),
            None,
        );
        let v = serde_json::json!({
            "name": "مسلسل",
            "status": "Returning Series",
            "poster_path": "/p.jpg",
            "seasons": [{"season_number": 2, "episode_count": 8}],
            "next_episode_to_air": {
                "air_date": "2026-12-18", "season_number": 2,
                "episode_number": 8, "name": "الختام", "episode_type": "standard"
            },
            "credits": {"cast": [{"id": 10}, {"id": 20}, {"id": 30}]}
        });
        let item = countdown_from_tmdb_details(&v, "tv", &lib, &[30], now).unwrap();
        assert_eq!(item.title, "مسلسل");
        assert_eq!(item.date, "2026-12-18");
        assert!(item.is_finale); // ep 8 of 8 by numbering
        assert!(item.followed);
        assert_eq!(item.person_ids[0], 30); // followed actor first
        assert_eq!(
            item.poster.as_deref(),
            Some("https://image.tmdb.org/t/p/w342/p.jpg")
        );

        // Ended series: no next episode -> no item.
        let ended = serde_json::json!({
            "name": "منتهٍ", "status": "Ended", "next_episode_to_air": null
        });
        assert!(countdown_from_tmdb_details(&ended, "tv", &lib, &[], now).is_none());

        let movie_lib: UpcomingLibraryItem =
            ("movie".into(), "tmdb:9".into(), "فيلم".into(), Some("http://x/p.jpg".into()));
        let movie = serde_json::json!({
            "title": "فيلم قادم", "status": "Post Production",
            "release_date": "2027-01-01", "credits": {"cast": []}
        });
        let item = countdown_from_tmdb_details(&movie, "movie", &movie_lib, &[], now).unwrap();
        assert_eq!(item.date, "2027-01-01");
        assert_eq!(item.poster.as_deref(), Some("http://x/p.jpg"));

        // Long-released movie is not upcoming.
        let old = serde_json::json!({
            "title": "قديم", "status": "Released", "release_date": "2020-01-01"
        });
        assert!(countdown_from_tmdb_details(&old, "movie", &movie_lib, &[], now).is_none());
    }

    #[test]
    fn upcoming_without_key_is_honest_empty() {
        let lib = vec![("movie".into(), "tt1".into(), "x".into(), None)];
        assert!(fetch_upcoming(None, &lib, &[1]).is_empty());
        assert!(fetch_upcoming(Some(&Secret::new("")), &lib, &[]).is_empty());
        assert!(fetch_upcoming(Some(&Secret::new("k")), &[], &[]).is_empty());
    }

    #[test]
    fn current_season_december_is_next_winter() {
        // 2026-12-13 (Saudi) -> Winter 2027 per AniList.
        assert_eq!(
            current_anime_season(1_797_120_000),
            (AnimeSeason::Winter, 2027)
        );
    }
    #[test]
    fn normalized_config_smart_paste() {
        // Xtream get.php link stored as M3U becomes Xtream.
        let cfg = PlaylistConfig::new_m3u(
            "p",
            "x",
            "h.example:8080/panel/get.php?password=pw&username=alice&type=m3u_plus",
        )
        .normalized();
        assert_eq!(cfg.kind, PlaylistKind::Xtream);
        assert_eq!(cfg.url, "http://h.example:8080/panel");
        assert_eq!(cfg.username, "alice");
        assert_eq!(cfg.password, "pw");
        assert!(cfg.validate().is_ok());

        // Portal+MAC in one string, stored as Stalker.
        let cfg = PlaylistConfig::new_stalker(
            "p",
            "x",
            "p.example:8080/portal.php?mac=00:1A:79:AA:BB:CC",
            "",
        )
        .normalized();
        assert_eq!(cfg.kind, PlaylistKind::Stalker);
        assert_eq!(cfg.url, "http://p.example:8080/portal.php");
        assert_eq!(cfg.mac, "00:1A:79:AA:BB:CC");
        assert!(cfg.validate().is_ok());

        // Bare host in the Stalker field stays Stalker (no MAC yet).
        let cfg = PlaylistConfig::new_stalker("p", "x", "p.example:8080", "").normalized();
        assert_eq!(cfg.kind, PlaylistKind::Stalker);
        assert_eq!(cfg.url, "http://p.example:8080");

        // Scheme-less M3U validates and gains a scheme.
        let cfg = PlaylistConfig::new_m3u("p", "x", "h.example/list.m3u8?token=t").normalized();
        assert_eq!(cfg.kind, PlaylistKind::M3u);
        assert_eq!(cfg.url, "http://h.example/list.m3u8?token=t");
        assert!(cfg.validate().is_ok());

        // Explicit fields are never overwritten by the paste.
        let cfg = PlaylistConfig::new_xtream(
            "p",
            "x",
            "http://h.example/get.php?username=old&password=old",
            "kept",
            "keptpw",
        )
        .normalized();
        assert_eq!(cfg.username, "kept");
        assert_eq!(cfg.password, "keptpw");
        assert_eq!(cfg.url, "http://h.example");
    }

    #[test]
    fn guide_caps_and_prunes_to_playlist() {
        let now = 1_800_000_000;
        // 600 programmes on one channel, all in-window, with dups.
        let mut programmes: Vec<EpgProgram> = (0..600)
            .map(|i| program("a", "برنامج", now + i * 600, now + i * 600 + 300))
            .collect();
        programmes.push(program("a", "برنامج", now, now + 300)); // dup of first
        programmes.push(program("other", "غريب", now, now + 300));
        let mut guide = guide_from_programmes(programmes, now);
        assert_eq!(guide["a"].len(), MAX_PROGRAMMES_PER_CHANNEL);

        let mut ch = channel("xtream:1", Some("a"));
        ch.name = "قناة".into();
        let playlist = Playlist::new("p", "x", PlaylistKind::Xtream, vec![ch]);
        prune_guide_to_playlist(&mut guide, &playlist);
        assert!(guide.contains_key("a"));
        assert!(!guide.contains_key("other"));
    }

    #[test]
    fn guide_index_labels_like_scan() {
        let now = 1_797_120_000 + 18 * 3600;
        let mut guide: EpgGuide = HashMap::new();
        guide.insert(
            "News.TV".into(),
            vec![
                program("News.TV", "نشرة الأخبار", now - 1800, now + 1800),
                program("News.TV", "فيلم السهرة", now + 1800, now + 7200),
            ],
        );
        let index = EpgGuideIndex::new(&guide);
        let ch = channel("m3u:1", Some("news.tv"));
        assert_eq!(
            index.now_next_label(&guide, &ch, now),
            now_next_label(&guide, &ch, now)
        );
        assert_eq!(index.now_next_label(&guide, &channel("m3u:2", None), now), "");
    }


    #[test]
    fn epg_cache_roundtrip_ttl_and_prune() {
        let now = 1_800_000_000;
        let dir = std::env::temp_dir().join(format!("ember-epg-test-{}", std::process::id()));
        let path = dir.join("guide.json");
        let mut guide: EpgGuide = HashMap::new();
        guide.insert(
            "a".into(),
            vec![
                program("a", "الآن", now - 1800, now + 1800),
                program("a", "لاحقًا", now + 10 * 3600, now + 11 * 3600),
                program("a", "قديم", now - 90_000, now - 80_000),
            ],
        );
        assert!(save_epg_cache(&path, "pl1", &guide, now));
        // Wrong playlist id never loads another account's guide.
        assert!(load_epg_cache(&path, "pl2", now).is_none());
        let (loaded, fresh) = load_epg_cache(&path, "pl1", now + 3600).unwrap();
        assert!(fresh);
        assert_eq!(loaded["a"].len(), 2); // out-of-window pruned
        // Past the 12h TTL it still loads (stale-while-revalidate).
        let (_loaded, fresh) =
            load_epg_cache(&path, "pl1", now + EPG_CACHE_TTL_SECS + 60).unwrap();
        assert!(!fresh);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_line_and_programme_label() {
        let now = 1_800_000_000;
        let account = iptv::XtreamAccount {
            status: "Active".into(),
            exp_date_unix: Some(now + 30 * 86_400),
            max_connections: Some(2),
            active_cons: Some(1),
            allowed_output_formats: vec!["ts".into()],
            is_trial: false,
            server_time_unix: None,
            server_naive_unix: None,
            server_timezone: None,
        };
        let line = account_info_line(&account, now);
        assert!(line.contains("الحساب مفعّل"), "{line}");
        assert!(line.contains("الاتصالات 1 من 2"), "{line}");
        assert!(line.contains("بعد 30 يوم"), "{line}");

        let p = program("a", "نشرة", now - 3 * 86_400, now - 3 * 86_400 + 3600);
        assert!(programme_time_label(&p, now).starts_with("قبل 3 أيام"));
        let p = program("a", "الآن", now - 600, now + 600);
        assert!(programme_time_label(&p, now).starts_with("اليوم"));
    }

    #[test]
    fn recording_names_and_metadata_hold_no_url() {
        assert_eq!(
            recording_file_name("فيلم: السهرة/الأخيرة", 1700000000),
            "فيلم_ السهرة_الأخيرة-1700000000.ts"
        );
        assert_eq!(recording_file_name("///", 5), "تسجيل-5.ts");
        let meta = RecordingMeta {
            id: "abc".into(),
            title: "فيلم".into(),
            channel_name: "قناة".into(),
            playlist_id: "pl".into(),
            channel_id: "xtream:1".into(),
            start_unix: 1,
            end_unix: 2,
            saved_at_unix: 3,
            file_name: "x.ts".into(),
            size_bytes: 10,
        };
        let json = serde_json::to_string(&meta).unwrap();
        assert!(!json.contains("http"), "{json}");
    }

    /// One-shot local HTTP server for recording tests.
    fn serve_once(response: Vec<u8>) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(&response);
            }
        });
        format!("http://{addr}/archive.ts")
    }

    #[test]
    fn record_archive_streams_and_refuses_hls() {
        let dir = std::env::temp_dir().join(format!("ember-rec-test-{}", std::process::id()));
        let dest = dir.join("out.ts");
        let cancel = AtomicBool::new(false);
        // HLS playlist body: refused, no fake file left behind.
        let body = b"#EXTM3U\n#EXTINF:10,\nseg1.ts\n";
        let url = serve_once(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes()
            .into_iter()
            .chain(body.iter().copied())
            .collect(),
        );
        let err = record_archive(&[url], &[], &dest, &cancel, &mut |_, _| {}).unwrap_err();
        assert!(err.message.contains("HLS"), "{}", err.message);
        assert!(!dest.exists());
        // Real media body streams to disk with progress.
        let body = vec![0x47u8; 100_000];
        let url = serve_once(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes()
            .into_iter()
            .chain(body.iter().copied())
            .collect(),
        );
        let mut progress = 0u64;
        let written = record_archive(&[url], &[], &dest, &cancel, &mut |done, _| {
            progress = done;
        })
        .unwrap();
        assert_eq!(written, 100_000);
        assert_eq!(progress, 100_000);
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), 100_000);
        // Cancel before starting: honest cancelled error.
        let cancelled = AtomicBool::new(true);
        let err = record_archive(
            &["http://127.0.0.1:1/x.ts".to_string()],
            &[],
            &dest,
            &cancelled,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(err.cancelled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catchup_ladder_xtream_and_m3u() {
        let now = 1_800_000_000;
        let mut p = program("a", "قديم", now - 7200, now - 3600);
        p.has_archive = true;
        let cfg = PlaylistConfig::new_xtream("pl", "x", "http://h.example:8080", "u", "p");
        let ch = channel("xtream:42", None);
        let (urls, _) = resolve_catchup_urls(&cfg, &ch, &p, 3 * 3600, now).unwrap();
        assert!(urls[0].contains("/timeshift/u/p/60/"), "{}", urls[0]);
        // m3u8 preferred by default, TS next in the ladder.
        assert!(urls[0].ends_with("/42.m3u8"), "{}", urls[0]);
        assert!(urls[1].ends_with("/42.ts"), "{}", urls[1]);
        // M3U without a declared scheme: honest error, no invention.
        let cfg = PlaylistConfig::new_m3u("pl", "x", "http://h.example/list.m3u");
        let mut ch = channel("m3u:1", None);
        ch.url = Some("http://cdn.example/a.ts".into());
        assert!(resolve_catchup_urls(&cfg, &ch, &p, 0, now).is_err());
        ch.catchup_days = Some(7);
        let (urls, _) = resolve_catchup_urls(&cfg, &ch, &p, 0, now).unwrap();
        assert!(urls[0].contains("utc="), "{}", urls[0]);
    }
    #[test]
    fn playlist_config_transfer_defaults_and_old_json() {
        // Old stored configs (pre-0.5.4) deserialize with defaults.
        let old = serde_json::json!({
            "id": "pl", "name": "x", "kind": "xtream",
            "url": "http://h.example:8080", "username": "u", "password": "p"
        });
        let config: PlaylistConfig = serde_json::from_value(old).unwrap();
        assert!(config.prefer_m3u8_catchup);
        assert_eq!(config.catchup_correction_min, 0);
        assert_eq!(config.auto_refresh_hours, 0);
        assert!(config.epg_mapping.is_empty());
        // Secrets stay masked in Debug even with new fields set.
        let mut config = config;
        config.extra_epg_url = "http://h.example/xmltv.php?username=u&password=p".into();
        config.user_agent = "CustomUA/1.0".into();
        let debug = format!("{config:?}");
        assert!(!debug.contains("password=p"));
        assert!(!debug.contains("CustomUA"));
    }

    #[test]
    fn catchup_correction_and_ua_apply() {
        let now = 1_800_000_000;
        let p = program("a", "قديم", now - 7200, now - 3600);
        let mut cfg =
            PlaylistConfig::new_xtream("pl", "x", "http://h.example:8080", "u", "p");
        cfg.catchup_correction_min = 30;
        cfg.user_agent = "CustomUA/1.0".into();
        cfg.prefer_m3u8_catchup = false;
        let ch = channel("xtream:42", None);
        let (urls, headers) = resolve_catchup_urls(&cfg, &ch, &p, 0, now).unwrap();
        assert!(urls[0].ends_with("/42.ts"), "{}", urls[0]);
        // +30min correction shifts the stamp by half an hour.
        let plain = PlaylistConfig::new_xtream(
            "pl",
            "x",
            "http://h.example:8080",
            "u",
            "p",
        );
        let (plain_urls, _) = resolve_catchup_urls(&plain, &ch, &p, 0, now).unwrap();
        assert_ne!(urls[0], plain_urls[0]);
        assert!(headers
            .iter()
            .any(|(k, v)| k == "User-Agent" && v == "CustomUA/1.0"));
        // Start-over: live programme (start in past, end future).
        let live = program("a", "الآن", now - 1800, now + 1800);
        let (urls, _) = resolve_catchup_urls(&cfg, &ch, &live, 0, now).unwrap();
        assert!(!urls.is_empty());
    }

    #[test]
    fn guide_urls_include_extra_source_once() {
        let mut cfg = PlaylistConfig::new_m3u("pl", "x", "http://h.example/list.m3u");
        cfg.extra_epg_url = "http://extra.example/guide.xml".into();
        let urls = guide_urls(
            &cfg,
            &[
                "http://a.example/g.xml".to_string(),
                "http://extra.example/guide.xml".to_string(),
            ],
        );
        assert_eq!(urls.len(), 2);
        cfg.extra_epg_url = "not a url".into();
        assert_eq!(guide_urls(&cfg, &[]).len(), 0);
    }

    #[test]
    fn m3u_vod_section_is_honest_empty() {
        let cfg = PlaylistConfig::new_m3u("pl", "x", "http://h.example/list.m3u");
        let section = fetch_vod_section(&cfg, iptv::VodKind::Movie).unwrap();
        assert!(section.items.is_empty());
        assert_eq!(
            section.stages,
            vec![(LoadStage::Vod, StageOutcome::Empty)]
        );
        assert!(!section.warnings.is_empty());
    }

    #[test]
    fn mapped_guide_lookup_wins() {
        let now = 1_800_000_000;
        let mut guide: EpgGuide = HashMap::new();
        guide.insert(
            "guide.key".into(),
            vec![program("guide.key", "برنامج مطابق", now - 600, now + 600)],
        );
        let ch = channel("xtream:1", None);
        assert_eq!(now_next_label(&guide, &ch, now), "");
        let label = now_next_label_mapped(&guide, &ch, Some("guide.key"), now);
        assert!(label.contains("برنامج مطابق"), "{label}");
        let rows = guide_programmes_for_mapped(&guide, &ch, Some("GUIDE.KEY"));
        assert_eq!(rows.len(), 1);
    }
}
