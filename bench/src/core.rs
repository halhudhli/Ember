//! EMBER Phase 1 core: read-only Nuvio sync, Stremio catalog/meta,
//! optional TMDB artwork enrichment. All network shapes follow
//! ember-phase1/{nuvio,catalog}-spec.md. There are deliberately NO
//! write-back methods anywhere in this module: read-only is enforced
//! by the absence of push/delete calls, not by a flag.
//!
//! Secrets (session tokens, configured addon URLs, server key, TMDB
//! key) are held in `Secret` (redacted Debug) and never logged.

use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const VERSION: &str = "0.5.4-phase4";
pub const USER_AGENT: &str = "EMBER/0.5.4-phase4 (Android)";

// Default public client config for the hosted account service. The
// publishable (anon) key is designed to ship in clients; row-level
// security is the boundary. It is NOT a service-role/secret key.
// Self-hosted users can override both values in login advanced settings.
pub const DEFAULT_SERVER_URL: &str = "https://api.nuvio.tv";
pub const DEFAULT_PUBLISHABLE_KEY: &str = "sb_publishable_1Clq8rlTVACkdcZuqr6_AD__xUUC_EN";
pub const DEFAULT_FALLBACK_URL: &str = "https://api-two.nuvioapp.space";


pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Opaque secret string: Debug/Display are redacted, bytes are wiped
/// on drop on a best-effort basis.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Secret(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
    pub fn masked_hint(&self) -> String {
        // Short secrets are masked entirely: showing the last 4 of a
        // 4-char typo would reveal the whole value.
        if self.0.chars().count() < 9 {
            return "\u{2022}\u{2022}\u{2022}\u{2022}".to_string();
        }
        let tail: String = self.0.chars().rev().take(4).collect::<String>()
            .chars().rev().collect();
        format!("\u{2022}\u{2022}\u{2022}\u{2022}{tail}")
    }
}
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret(\u{2022}\u{2022}\u{2022})")
    }
}
impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\u{2022}\u{2022}\u{2022}")
    }
}
impl Drop for Secret {
    fn drop(&mut self) {
        // Best-effort wipe; the allocation may have been copied by
        // serde/HTTP layers, so this is hygiene, not a guarantee.
        let bytes = unsafe { self.0.as_bytes_mut() };
        for b in bytes.iter_mut() {
            *b = 0;
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CoreError {
    Network,
    RateLimited { retry_after_secs: u64 },
    SessionInvalid,
    InvalidCredentials,
    PinLocked { retry_after_secs: u32 },
    Server { status: u16 },
    Contract(&'static str),
    NotConfigured,
    HttpOnlyAddon,
}

impl CoreError {
    /// Arabic user-facing message; never contains server bodies/URLs.
    pub fn arabic(&self) -> String {
        match self {
            CoreError::Network => "تعذّر الاتصال بالخادم. تحقق من الاتصال ثم حاول مجددًا".into(),
            CoreError::RateLimited { retry_after_secs } => {
                format!("طلبات كثيرة الآن. حاول بعد {retry_after_secs} ثانية")
            }
            CoreError::SessionInvalid => "انتهت الجلسة. سجّل الدخول مجددًا".into(),
            CoreError::InvalidCredentials => {
                "البريد الإلكتروني أو كلمة المرور غير صحيحة".into()
            }
            CoreError::PinLocked { retry_after_secs } => {
                format!("الملف مقفل مؤقتًا. حاول بعد {retry_after_secs} ثانية")
            }
            CoreError::Server { status } => format!("خطأ من الخادم ({status}). حاول مجددًا"),
            CoreError::Contract(_) => "رد غير متوقع من الخادم. حاول مجددًا".into(),
            CoreError::NotConfigured => {
                "إعداد الخادم غير مكتمل. تحقق من الإعدادات المتقدمة".into()
            }
            CoreError::HttpOnlyAddon => "إضافة غير آمنة (http) لا تُستخدم".into(),
        }
    }
}

pub type CoreResult<T> = Result<T, CoreError>;

// ---------------------------------------------------------------- HTTP

/// One shared pooled agent for everything: connection + TLS reuse
/// across catalogs/posters/sources. Per-request timeouts override
/// the agent default via ureq's request-level config, so a 6s
/// manifest budget is really 6s (the old two-agent split silently
/// stretched a 15s source budget to 20s, 40s with retry).
/// No OkHttp/JNI engine (Claude diagnosis): with the poster
/// scheduler capping concurrency at 6/host, HTTP/1.1 pooled reuse
/// costs one handshake per connection, not per poster. HTTP/2 is
/// re-decided only from perf-lab measurements after this batch.
fn agent() -> ureq::Agent {
    use std::sync::OnceLock;
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT
        .get_or_init(|| {
            ureq::Agent::config_builder()
                .timeout_connect(Some(Duration::from_secs(5)))
                .timeout_global(Some(Duration::from_secs(20)))
                .max_idle_connections(32)
                .max_idle_connections_per_host(8)
                .user_agent(USER_AGENT)
                .http_status_as_error(false)
                .build()
                .into()
        })
        .clone()
}

pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub retry_after_secs: Option<u64>,
}

fn read_capped(resp: ureq::http::Response<ureq::Body>, cap: usize) -> CoreResult<HttpResponse> {
    let status = resp.status().as_u16();
    let retry_after_secs = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let mut body = Vec::new();
    resp.into_body()
        .into_reader()
        .take((cap + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| CoreError::Network)?;
    if body.len() > cap {
        return Err(CoreError::Contract("response-too-large"));
    }
    Ok(HttpResponse { status, body, retry_after_secs })
}

fn map_status(resp: &HttpResponse) -> CoreResult<()> {
    match resp.status {
        200..=299 => Ok(()),
        429 => Err(CoreError::RateLimited {
            retry_after_secs: resp.retry_after_secs.unwrap_or(30).min(300),
        }),
        401 => Err(CoreError::SessionInvalid),
        s => Err(CoreError::Server { status: s }),
    }
}

/// One raw request through pooled ureq with an exact per-request
/// global timeout. URL/headers may carry secrets: never logged.
fn http_raw(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    cap: usize,
) -> CoreResult<HttpResponse> {
    crate::perf::http_enter();
    let result = http_raw_inner(method, url, headers, body, timeout_secs, cap);
    crate::perf::http_exit();
    result
}

fn http_raw_inner(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    cap: usize,
) -> CoreResult<HttpResponse> {
    let timeout = Some(Duration::from_secs(timeout_secs.max(1)));
    let resp = if method == "POST" {
        let mut req = agent().post(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        req.config().timeout_global(timeout).build()
            .send(body.unwrap_or(&[]).to_vec())
    } else {
        let mut req = agent().get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        req.config().timeout_global(timeout).build().call()
    }
    .map_err(|_| CoreError::Network)?;
    read_capped(resp, cap)
}

/// Warm DNS+TCP+TLS for the hosts behind these URLs on a background
/// thread (hostnames only; paths/queries/secrets never requested).
pub fn preconnect_urls<'a>(urls: impl Iterator<Item = &'a str>) {
    let mut hosts: Vec<String> = Vec::new();
    for url in urls {
        if let Some(rest) = url.split("://").nth(1) {
            let host = rest.split('/').next().unwrap_or("");
            let host = host.rsplit('@').next().unwrap_or(host);
            if !host.is_empty() && !hosts.iter().any(|h| h == host) {
                hosts.push(host.to_string());
            }
        }
        if hosts.len() >= 12 {
            break;
        }
    }
    if hosts.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for host in hosts {
            let _ = http_raw("GET", &format!("https://{host}/"), &[], None, 4, 4096);
        }
    });
}

/// GET JSON with size cap. URL is never logged.
pub fn get_json(url: &str, cap: usize, headers: &[(&str, &str)]) -> CoreResult<serde_json::Value> {
    get_json_timeout(url, cap, headers, 20)
}

/// GET JSON with explicit global timeout (stream addons get a short
/// one so a dead addon never holds the source list hostage).
pub fn get_json_timeout(
    url: &str,
    cap: usize,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> CoreResult<serde_json::Value> {
    let mut all: Vec<(&str, &str)> = vec![("Accept", "application/json")];
    all.extend_from_slice(headers);
    let resp = http_raw("GET", url, &all, None, timeout_secs, cap)?;
    map_status(&resp)?;
    serde_json::from_slice(&resp.body).map_err(|_| CoreError::Contract("json"))
}

/// GET raw bytes (artwork) with size cap and a short timeout so one
/// dead image host cannot stall the poster queue. Error is a short
/// diagnostic tag (never the URL): "network", "http-404", ...
pub fn get_bytes(url: &str, cap: usize) -> Result<Vec<u8>, String> {
    let resp = http_raw(
        "GET",
        url,
        &[("Accept", "image/jpeg,image/png,image/webp")],
        None,
        8,
        cap,
    )
    .map_err(|e| match e {
        CoreError::Contract(_) => "too-large".to_string(),
        _ => "network".to_string(),
    })?;
    let status = resp.status;
    if !(200..=299).contains(&status) {
        return Err(format!("http-{status}"));
    }
    Ok(resp.body)
}

// ------------------------------------------------------------- encoding

/// RFC 3986 path-segment encoding; `keep_colon` for meta ids.
pub fn encode_segment(s: &str, keep_colon: bool) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        let ok = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~')
            || (keep_colon && b == b':');
        if ok {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Query-value encoding (space as %20).
pub fn encode_query(s: &str) -> String {
    encode_segment(s, false)
}

// ------------------------------------------------------------ Nuvio API

#[derive(Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub base_url: String,
    pub publishable_key: Secret,
    #[serde(default)]
    pub fallback_url: Option<String>,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ServerConfig(redacted)")
    }
}

impl ServerConfig {
    pub fn new(base_url: &str, key: &str) -> CoreResult<Self> {
        let base = base_url.trim().trim_end_matches('/').to_string();
        if !base.starts_with("https://") || key.trim().is_empty() {
            return Err(CoreError::NotConfigured);
        }
        Ok(ServerConfig {
            base_url: base,
            publishable_key: Secret::new(key.trim()),
            fallback_url: None,
        })
    }
    pub fn default_config() -> Self {
        ServerConfig {
            base_url: DEFAULT_SERVER_URL.to_string(),
            publishable_key: Secret::new(DEFAULT_PUBLISHABLE_KEY),
            fallback_url: Some(DEFAULT_FALLBACK_URL.to_string()),
        }
    }
    pub fn is_configured(&self) -> bool {
        self.base_url.starts_with("https://") && !self.publishable_key.is_empty()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub access_token: Secret,
    pub refresh_token: Secret,
    pub expires_at_unix: i64,
    pub user_id: String,
    #[serde(default)]
    pub email: Option<String>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Session(redacted)")
    }
}

impl Session {
    pub fn needs_refresh(&self) -> bool {
        self.expires_at_unix <= 0 || now_unix() + 60 >= self.expires_at_unix
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub profile_index: u8,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub avatar_color_hex: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub uses_primary_addons: bool,
    #[serde(default)]
    pub pin_enabled: bool,
    #[serde(default)]
    pub pin_locked_until: Option<String>,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct PinVerify {
    pub unlocked: bool,
    pub retry_after_secs: u32,
}

#[derive(Clone)]
pub struct AddonRow {
    /// Configured manifest URL: secret, never displayed/logged.
    pub manifest_url: Secret,
    pub name: Option<String>,
    pub enabled: bool,
    pub sort_order: i64,
}

impl fmt::Debug for AddonRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AddonRow(name={:?}, enabled={})", self.name, self.enabled)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryItem {
    pub content_id: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub poster: Option<String>,
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub logo: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub release_info: Option<String>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub imdb_rating: Option<f64>,
    #[serde(default, deserialize_with = "de_string_vec")]
    pub genres: Vec<String>,
    #[serde(default)]
    pub added_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProgressRecord {
    #[serde(default)]
    pub content_id: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub video_id: String,
    #[serde(default)]
    pub season: Option<i64>,
    #[serde(default)]
    pub episode: Option<i64>,
    #[serde(default)]
    pub position: i64,
    #[serde(default)]
    pub duration: i64,
    #[serde(default)]
    pub last_watched: i64,
    #[serde(default)]
    pub progress_key: String,
}

impl ProgressRecord {
    pub fn key(&self) -> String {
        if !self.progress_key.trim().is_empty() {
            return self.progress_key.clone();
        }
        match (self.season, self.episode) {
            (Some(s), Some(e)) => format!("{}_s{}e{}", self.content_id, s, e),
            _ => self.content_id.clone(),
        }
    }
    pub fn fraction(&self) -> f32 {
        if self.duration > 0 {
            (self.position as f64 / self.duration as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WatchedItem {
    #[serde(default)]
    pub content_id: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub season: Option<i64>,
    #[serde(default)]
    pub episode: Option<i64>,
    #[serde(default, deserialize_with = "de_watched_at")]
    pub watched_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DeltaOp {
    Upsert,
    Delete,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct DeltaEvent<T> {
    pub event_id: i64,
    pub op: DeltaOp,
    pub item: T,
}

// Tolerant deserializers ------------------------------------------------

pub fn de_opt_string<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) if s.trim().is_empty() => None,
        Some(serde_json::Value::String(s)) => Some(s),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        Some(_) => None,
    })
}

pub fn de_opt_f64<'de, D>(d: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        Some(serde_json::Value::Number(n)) => n.as_f64().filter(|x| *x > 0.0),
        Some(serde_json::Value::String(s)) => {
            s.trim().parse::<f64>().ok().filter(|x| *x > 0.0)
        }
        _ => None,
    })
}

pub fn de_string_vec<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        Some(serde_json::Value::Array(a)) => a
            .into_iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect(),
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => vec![s],
        _ => Vec::new(),
    })
}

/// watched_at may be epoch ms or a packed YYYYMMDDHHmmss value.
pub fn normalize_watched_at(raw: i64) -> i64 {
    // Packed form is 14 digits starting with a plausible year.
    if (20_000_101_000_000..=21_001_231_235_959).contains(&raw) {
        let s = raw.to_string();
        if s.len() == 14 {
            let (y, mo, d, h, mi, sec) = (
                s[0..4].parse::<i64>().unwrap_or(0),
                s[4..6].parse::<i64>().unwrap_or(0),
                s[6..8].parse::<i64>().unwrap_or(0),
                s[8..10].parse::<i64>().unwrap_or(0),
                s[10..12].parse::<i64>().unwrap_or(0),
                s[12..14].parse::<i64>().unwrap_or(0),
            );
            if (1..=12).contains(&mo) && (1..=31).contains(&d) {
                // Days since epoch (civil algorithm), UTC.
                let yy = if mo <= 2 { y - 1 } else { y };
                let era = yy.div_euclid(400);
                let yoe = yy - era * 400;
                let mp = (mo + 9) % 12;
                let doy = (153 * mp + 2) / 5 + d - 1;
                let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
                let days = era * 146_097 + doe - 719_468;
                return ((days * 24 + h) * 3600 + mi * 60 + sec) * 1000;
            }
        }
    }
    raw
}

pub fn de_watched_at<'de, D>(d: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<serde_json::Value>::deserialize(d)?;
    let raw = match v {
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    Ok(normalize_watched_at(raw))
}

// ------------------------------------------------------- Nuvio client

/// Read-only Nuvio client. No push/delete methods exist by design.
pub struct NuvioClient {
    pub config: ServerConfig,
}

impl NuvioClient {
    pub fn new(config: ServerConfig) -> Self {
        NuvioClient { config }
    }

    fn post_json(
        &self,
        path: &str,
        body: &serde_json::Value,
        bearer: Option<&str>,
        cap: usize,
    ) -> CoreResult<serde_json::Value> {
        if !self.config.is_configured() {
            return Err(CoreError::NotConfigured);
        }
        let url = format!("{}{}", self.config.base_url, path);
        let auth = format!(
            "Bearer {}",
            bearer.unwrap_or_else(|| self.config.publishable_key.expose())
        );
        let payload = serde_json::to_vec(body).unwrap_or_default();
        let resp = http_raw(
            "POST",
            &url,
            &[
                ("apikey", self.config.publishable_key.expose()),
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
            ],
            Some(&payload),
            30,
            cap,
        )?;
        map_status(&resp)?;
        if resp.body.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_slice(&resp.body).map_err(|_| CoreError::Contract("json"))
    }

    fn rpc(
        &self,
        name: &str,
        params: serde_json::Value,
        session: &Session,
    ) -> CoreResult<serde_json::Value> {
        self.post_json(
            &format!("/rest/v1/rpc/{name}"),
            &params,
            Some(session.access_token.expose()),
            8 * 1024 * 1024,
        )
    }

    fn parse_session(&self, v: &serde_json::Value) -> CoreResult<Session> {
        let access = v
            .get("access_token")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .ok_or(CoreError::Contract("access_token"))?;
        let refresh = v
            .get("refresh_token")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .ok_or(CoreError::Contract("refresh_token"))?;
        let expires_in = v.get("expires_in").and_then(|x| x.as_i64()).unwrap_or(3600);
        let expires_at = v
            .get("expires_at")
            .and_then(|x| x.as_i64())
            .filter(|x| *x > 0)
            .unwrap_or_else(|| now_unix().saturating_add(expires_in.clamp(60, 30 * 24 * 3600)));
        let user = v.get("user");
        Ok(Session {
            access_token: Secret::new(access),
            refresh_token: Secret::new(refresh),
            expires_at_unix: expires_at,
            user_id: user
                .and_then(|u| u.get("id"))
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            email: user
                .and_then(|u| u.get("email"))
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
        })
    }

    pub fn sign_in_email(&self, email: &str, password: &str) -> CoreResult<Session> {
        let body = serde_json::json!({"email": email.trim(), "password": password});
        match self.post_json("/auth/v1/token?grant_type=password", &body, None, 256 * 1024) {
            Ok(v) => self.parse_session(&v),
            Err(CoreError::SessionInvalid) => Err(CoreError::InvalidCredentials),
            Err(CoreError::Server { status: 400 }) => Err(CoreError::InvalidCredentials),
            Err(e) => Err(e),
        }
    }

    pub fn refresh_session(&self, refresh_token: &Secret) -> CoreResult<Session> {
        let body = serde_json::json!({"refresh_token": refresh_token.expose()});
        let v = self.post_json(
            "/auth/v1/token?grant_type=refresh_token",
            &body,
            None,
            256 * 1024,
        )?;
        self.parse_session(&v)
    }

    pub fn validate_session(&self, session: &Session) -> CoreResult<()> {
        if !self.config.is_configured() {
            return Err(CoreError::NotConfigured);
        }
        let url = format!("{}/auth/v1/user", self.config.base_url);
        let auth = format!("Bearer {}", session.access_token.expose());
        let resp = http_raw(
            "GET",
            &url,
            &[
                ("apikey", self.config.publishable_key.expose()),
                ("Authorization", &auth),
            ],
            None,
            20,
            256 * 1024,
        )?;
        map_status(&resp)?;
        Ok(())
    }

    pub fn sign_out(&self, session: &Session) {
        let _ = self.post_json(
            "/auth/v1/logout",
            &serde_json::json!({}),
            Some(session.access_token.expose()),
            64 * 1024,
        );
    }

    // Device-link (TV login). Codes/nonces are memory-only secrets.
    pub fn device_link_start(&self, device_name: &str) -> CoreResult<DeviceLinkStart> {
        let nonce = random_uuid();
        let redirect = format!("{}/link", self.config.base_url);
        let body = serde_json::json!({
            "p_device_nonce": nonce,
            "p_redirect_base_url": redirect,
            "p_device_name": device_name,
            "p_device_type": "mobile",
        });
        let v = self.post_json(
            "/rest/v1/rpc/start_device_login_session",
            &body,
            None,
            256 * 1024,
        )?;
        let row = first_row(&v).ok_or(CoreError::Contract("device_link"))?;
        let user_code_raw = row
            .get("user_code")
            .and_then(|x| x.as_str())
            .filter(|c| !c.trim().is_empty())
            .ok_or(CoreError::Contract("user_code"))?;
        Ok(DeviceLinkStart {
            device_code: Secret::new(
                row.get("device_code")
                    .and_then(|x| x.as_str())
                    .ok_or(CoreError::Contract("device_code"))?,
            ),
            nonce: Secret::new(nonce),
            user_code: format_user_code(user_code_raw),
            verification_uri: row
                .get("verification_uri_complete")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            poll_interval_secs: row
                .get("poll_interval_seconds")
                .and_then(|x| x.as_u64())
                .unwrap_or(3)
                .clamp(2, 10),
        })
    }

    pub fn device_link_poll(&self, start: &DeviceLinkStart) -> CoreResult<DeviceLinkStatus> {
        let body = serde_json::json!({
            "p_code": start.device_code.expose(),
            "p_device_nonce": start.nonce.expose(),
        });
        let v = self.post_json("/rest/v1/rpc/poll_tv_login_session", &body, None, 64 * 1024)?;
        let status = first_row(&v)
            .and_then(|r| r.get("status"))
            .and_then(|x| x.as_str())
            .ok_or(CoreError::Contract("device_poll"))?;
        Ok(match status {
            "pending" => DeviceLinkStatus::Pending,
            "approved" => DeviceLinkStatus::Approved,
            _ => DeviceLinkStatus::Expired,
        })
    }

    pub fn device_link_exchange(&self, start: &DeviceLinkStart) -> CoreResult<Session> {
        let body = serde_json::json!({
            "code": start.device_code.expose(),
            "device_nonce": start.nonce.expose(),
        });
        let v = self.post_json("/functions/v1/tv-logins-exchange", &body, None, 256 * 1024)?;
        let mut session = self.parse_session(&v)?;
        if session.user_id.is_empty() {
            // Fetch user with the fresh token (spec §2.2).
            if self.validate_session(&session).is_ok() {
                if let Ok(user) = self.fetch_user(&session) {
                    session.user_id = user.0;
                    session.email = user.1;
                }
            }
        }
        Ok(session)
    }

    fn fetch_user(&self, session: &Session) -> CoreResult<(String, Option<String>)> {
        let url = format!("{}/auth/v1/user", self.config.base_url);
        let auth = format!("Bearer {}", session.access_token.expose());
        let v = get_json(
            &url,
            256 * 1024,
            &[
                ("apikey", self.config.publishable_key.expose()),
                ("Authorization", &auth),
            ],
        )?;
        Ok((
            v.get("id").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
            v.get("email").and_then(|x| x.as_str()).map(|s| s.to_string()),
        ))
    }

    pub fn pull_profiles(&self, session: &Session) -> CoreResult<Vec<Profile>> {
        let v = self.rpc("sync_pull_profiles", serde_json::json!({}), session)?;
        let mut profiles: Vec<Profile> =
            serde_json::from_value(v).map_err(|_| CoreError::Contract("profiles"))?;
        profiles.retain(|p| (1..=6).contains(&p.profile_index));
        profiles.sort_by_key(|p| p.profile_index);
        Ok(profiles)
    }

    /// Server-verified PIN. The PIN is never stored anywhere.
    pub fn verify_pin(
        &self,
        session: &Session,
        profile_index: u8,
        pin: &str,
    ) -> CoreResult<PinVerify> {
        let v = self.rpc(
            "verify_profile_pin",
            serde_json::json!({"p_profile_id": profile_index, "p_pin": pin}),
            session,
        )?;
        let row = first_row(&v).cloned().ok_or(CoreError::Contract("pin"))?;
        let unlocked = row.get("unlocked").and_then(|x| x.as_bool()).unwrap_or(false);
        let retry = row
            .get("retry_after_seconds")
            .and_then(|x| x.as_u64())
            .unwrap_or(0)
            .min(3600) as u32;
        if !unlocked && retry > 0 {
            return Err(CoreError::PinLocked { retry_after_secs: retry });
        }
        Ok(PinVerify { unlocked, retry_after_secs: retry })
    }

    pub fn pull_addons(
        &self,
        session: &Session,
        effective_profile_index: u8,
    ) -> CoreResult<Vec<AddonRow>> {
        if !self.config.is_configured() {
            return Err(CoreError::NotConfigured);
        }
        let url = format!(
            "{}/rest/v1/addons?profile_id=eq.{}&order=sort_order.asc&select=url,name,enabled,sort_order",
            self.config.base_url, effective_profile_index
        );
        let auth = format!("Bearer {}", session.access_token.expose());
        let v = match get_json(
            &url,
            1024 * 1024,
            &[
                ("apikey", self.config.publishable_key.expose()),
                ("Authorization", &auth),
            ],
        ) {
            Ok(v) => v,
            Err(CoreError::Server { .. }) => {
                // Explicit select may be rejected; fall back to all columns.
                let url2 = format!(
                    "{}/rest/v1/addons?profile_id=eq.{}&order=sort_order.asc",
                    self.config.base_url, effective_profile_index
                );
                get_json(
                    &url2,
                    1024 * 1024,
                    &[
                        ("apikey", self.config.publishable_key.expose()),
                        ("Authorization", &auth),
                    ],
                )?
            }
            Err(e) => return Err(e),
        };
        Ok(parse_addon_rows(&v))
    }

    pub fn pull_library(&self, session: &Session, idx: u8) -> CoreResult<Vec<LibraryItem>> {
        // Cursor-before-snapshot, then delta (spec §5.2). Delta failure
        // keeps the snapshot; it never discards good data.
        let cursor = self.delta_cursor(session, idx, "sync_get_library_delta_cursor").ok();
        let mut items: Vec<LibraryItem> = Vec::new();
        let mut offset = 0u32;
        loop {
            let v = self.rpc(
                "sync_pull_library",
                serde_json::json!({"p_profile_id": idx, "p_limit": 500, "p_offset": offset}),
                session,
            )?;
            let page: Vec<LibraryItem> =
                serde_json::from_value(v).map_err(|_| CoreError::Contract("library"))?;
            let n = page.len();
            items.extend(page);
            if n < 500 {
                break;
            }
            offset += 500;
            if offset > 20_000 {
                break;
            }
        }
        if let Some(since) = cursor {
            if let Ok(events) = self.pull_delta::<LibraryItem>(
                session,
                idx,
                "sync_pull_library_delta",
                since,
                500,
            ) {
                apply_library_delta(&mut items, &events);
            }
        }
        items.sort_by(|a, b| b.added_at.cmp(&a.added_at));
        Ok(items)
    }

    pub fn pull_progress(
        &self,
        session: &Session,
        idx: u8,
    ) -> CoreResult<Vec<ProgressRecord>> {
        let cursor = self
            .delta_cursor(session, idx, "sync_get_watch_progress_delta_cursor")
            .ok();
        let v = self.rpc(
            "sync_pull_watch_progress",
            serde_json::json!({"p_profile_id": idx}),
            session,
        )?;
        let mut items: Vec<ProgressRecord> =
            serde_json::from_value(v).map_err(|_| CoreError::Contract("progress"))?;
        if let Some(since) = cursor {
            if let Ok(events) = self.pull_delta::<ProgressRecord>(
                session,
                idx,
                "sync_pull_watch_progress_delta",
                since,
                900,
            ) {
                apply_progress_delta(&mut items, &events);
            }
        }
        items.sort_by(|a, b| b.last_watched.cmp(&a.last_watched));
        Ok(items)
    }

    pub fn pull_watched(&self, session: &Session, idx: u8) -> CoreResult<Vec<WatchedItem>> {
        let mut items = Vec::new();
        let mut page = 1u32;
        loop {
            let v = self.rpc(
                "sync_pull_watched_items",
                serde_json::json!({"p_profile_id": idx, "p_page": page, "p_page_size": 900}),
                session,
            )?;
            let batch: Vec<WatchedItem> =
                serde_json::from_value(v).map_err(|_| CoreError::Contract("watched"))?;
            let n = batch.len();
            items.extend(batch);
            if n < 900 || page > 20 {
                break;
            }
            page += 1;
        }
        Ok(items)
    }

    /// Provider presence only (masked): Phase 1 does not need the
    /// credential values, so they are dropped immediately after parse.
    pub fn pull_provider_presence(
        &self,
        session: &Session,
        idx: u8,
    ) -> CoreResult<Vec<String>> {
        let v = self.rpc(
            "sync_pull_provider_credentials",
            serde_json::json!({"p_profile_id": idx}),
            session,
        )?;
        let mut names = Vec::new();
        if let Some(rows) = v.as_array() {
            for row in rows {
                if let Some(p) = row.get("provider").and_then(|x| x.as_str()) {
                    names.push(p.to_string());
                }
            }
        }
        Ok(names)
    }

    fn delta_cursor(&self, session: &Session, idx: u8, name: &str) -> CoreResult<i64> {
        let v = self.rpc(name, serde_json::json!({"p_profile_id": idx}), session)?;
        Ok(v.as_i64()
            .or_else(|| first_row(&v).and_then(|r| r.as_i64()))
            .or_else(|| {
                first_row(&v)
                    .and_then(|r| r.get("cursor").or_else(|| r.get("event_id")))
                    .and_then(|x| x.as_i64())
            })
            .unwrap_or(0))
    }

    fn pull_delta<T>(
        &self,
        session: &Session,
        idx: u8,
        name: &str,
        mut since: i64,
        limit: u32,
    ) -> CoreResult<Vec<DeltaEvent<T>>>
    where
        T: for<'de> Deserialize<'de>,
    {
        let mut all = Vec::new();
        // Hard bound: a misbehaving server must not loop forever or
        // accumulate unbounded events in memory.
        for _page in 0..60 {
            let v = self.rpc(
                name,
                serde_json::json!({
                    "p_profile_id": idx,
                    "p_since_event_id": since,
                    "p_limit": limit,
                }),
                session,
            )?;
            let rows = v.as_array().cloned().unwrap_or_default();
            let n = rows.len();
            let mut advanced = false;
            for row in rows {
                let event_id = row.get("event_id").and_then(|x| x.as_i64()).unwrap_or(0);
                let op = match row.get("operation").and_then(|x| x.as_str()) {
                    Some("upsert") => DeltaOp::Upsert,
                    Some("delete") => DeltaOp::Delete,
                    _ => DeltaOp::Unknown,
                };
                if let Ok(item) = serde_json::from_value::<T>(row) {
                    all.push(DeltaEvent { event_id, op, item });
                }
                if event_id > since {
                    since = event_id;
                    advanced = true;
                }
            }
            if n < limit as usize || !advanced || all.len() >= 20_000 {
                break;
            }
        }
        all.sort_by_key(|e| e.event_id);
        Ok(all)
    }
}

pub struct DeviceLinkStart {
    pub device_code: Secret,
    pub nonce: Secret,
    pub user_code: String,
    pub verification_uri: String,
    pub poll_interval_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeviceLinkStatus {
    Pending,
    Approved,
    Expired,
}

fn first_row(v: &serde_json::Value) -> Option<&serde_json::Value> {
    match v.as_array() {
        Some(a) => a.first(),
        None => Some(v),
    }
}

pub fn format_user_code(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect::<String>()
        .to_uppercase();
    if clean.len() == 6 {
        format!("{}-{}", &clean[..3], &clean[3..])
    } else {
        clean
    }
}

pub fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut bytes);
    } else {
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes[..16].copy_from_slice(&t.to_le_bytes()[..16.min(16)]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// Normalize an addon transport URL: ensure trailing /manifest.json
/// (before any query). The URL itself is secret.
pub fn normalize_manifest_url(raw: &str) -> String {
    let raw = raw.trim();
    let (path, query) = match raw.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw, None),
    };
    let path = path.trim_end_matches('/');
    let normalized = if path.ends_with("/manifest.json") {
        path.to_string()
    } else {
        format!("{path}/manifest.json")
    };
    match query {
        Some(q) => format!("{normalized}?{q}"),
        None => normalized,
    }
}

pub fn parse_addon_rows(v: &serde_json::Value) -> Vec<AddonRow> {
    let mut rows = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    if let Some(arr) = v.as_array() {
        for row in arr {
            let Some(url) = row.get("url").and_then(|x| x.as_str()) else {
                continue;
            };
            let normalized = normalize_manifest_url(url);
            if seen.contains(&normalized) {
                continue;
            }
            seen.push(normalized.clone());
            rows.push(AddonRow {
                manifest_url: Secret::new(normalized),
                name: row
                    .get("name")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string()),
                enabled: row.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true),
                sort_order: row.get("sort_order").and_then(|x| x.as_i64()).unwrap_or(0),
            });
        }
    }
    rows
}

pub fn effective_addon_profile(profile: &Profile) -> u8 {
    if profile.profile_index != 1 && profile.uses_primary_addons {
        1
    } else {
        profile.profile_index
    }
}

pub fn apply_library_delta(items: &mut Vec<LibraryItem>, events: &[DeltaEvent<LibraryItem>]) {
    for ev in events {
        let key = (&ev.item.content_type, &ev.item.content_id);
        match ev.op {
            DeltaOp::Upsert => {
                if let Some(slot) = items
                    .iter_mut()
                    .find(|i| (&i.content_type, &i.content_id) == key)
                {
                    *slot = ev.item.clone();
                } else {
                    items.push(ev.item.clone());
                }
            }
            DeltaOp::Delete => {
                items.retain(|i| (&i.content_type, &i.content_id) != key);
            }
            DeltaOp::Unknown => {}
        }
    }
}

pub fn apply_progress_delta(
    items: &mut Vec<ProgressRecord>,
    events: &[DeltaEvent<ProgressRecord>],
) {
    for ev in events {
        let key = ev.item.key();
        match ev.op {
            DeltaOp::Upsert => {
                if let Some(slot) = items.iter_mut().find(|i| i.key() == key) {
                    *slot = ev.item.clone();
                } else {
                    items.push(ev.item.clone());
                }
            }
            DeltaOp::Delete => items.retain(|i| i.key() != key),
            DeltaOp::Unknown => {}
        }
    }
}

// ------------------------------------------------- Stremio catalog/meta

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtraDecl {
    pub name: String,
    pub is_required: bool,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogDecl {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub extra: Vec<ExtraDecl>,
}

impl CatalogDecl {
    pub fn has_extra(&self, name: &str) -> bool {
        self.extra.iter().any(|e| e.name == name)
    }
    /// Declares the Stremio `search` extra (global search).
    pub fn supports_search(&self) -> bool {
        self.has_extra("search")
    }
    /// `search` is a required extra: a dedicated search catalog,
    /// as opposed to a browsable row that also accepts a query.
    pub fn search_required(&self) -> bool {
        self.extra
            .iter()
            .any(|e| e.name == "search" && e.is_required)
    }
    pub fn browsable(&self) -> bool {
        !self.extra.iter().any(|e| e.is_required)
    }
    pub fn arabic_label(&self) -> String {
        arabic_catalog_label(&self.id, &self.name, &self.kind)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceDecl {
    pub name: String,
    pub types: Vec<String>,
    pub id_prefixes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub resources: Vec<ResourceDecl>,
    pub types: Vec<String>,
    pub id_prefixes: Vec<String>,
    pub catalogs: Vec<CatalogDecl>,
}

impl Manifest {
    pub fn supports_meta(&self, kind: &str, item_id: &str) -> bool {
        self.resources.iter().any(|r| {
            r.name == "meta"
                && (r.types.is_empty() || r.types.iter().any(|t| t == kind))
                && (r.id_prefixes.is_empty()
                    || r.id_prefixes.iter().any(|p| item_id.starts_with(p.as_str())))
        })
    }
}

/// An enabled addon with its (secret) base URL and parsed manifest.
#[derive(Clone)]
pub struct Addon {
    pub base: Secret,
    /// Config query from the manifest URL (secret), appended to
    /// catalog/meta requests; dropping it breaks query-config addons.
    pub query: Option<Secret>,
    pub display_name: String,
    pub manifest: Manifest,
}

impl fmt::Debug for Addon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Addon(id={}, name={})", self.manifest.id, self.manifest.name)
    }
}

/// Catalogs global search queries, as (addon index, decl) in addon
/// order. Movie/series only (the title flow's kinds). Per addon and
/// kind, dedicated search catalogs (`search` required) win; when an
/// addon has none for a kind, its first browsable catalog that also
/// accepts `search` stands in (Cinemeta-style) — querying every
/// genre row that accepts a query would flood duplicates. Duplicate
/// (kind, id) declarations in one manifest collapse to one query.
pub fn select_search_catalogs(addons: &[Addon]) -> Vec<(usize, CatalogDecl)> {
    let mut out: Vec<(usize, CatalogDecl)> = Vec::new();
    for (index, addon) in addons.iter().enumerate() {
        for kind in ["movie", "series"] {
            let candidates: Vec<&CatalogDecl> = addon
                .manifest
                .catalogs
                .iter()
                .filter(|d| d.kind == kind && d.supports_search())
                .collect();
            let dedicated: Vec<&CatalogDecl> =
                candidates.iter().copied().filter(|d| d.search_required()).collect();
            let chosen: Vec<&CatalogDecl> = if dedicated.is_empty() {
                candidates.into_iter().take(1).collect()
            } else {
                dedicated
            };
            for decl in chosen {
                if !out
                    .iter()
                    .any(|(i, d)| *i == index && d.kind == decl.kind && d.id == decl.id)
                {
                    out.push((index, decl.clone()));
                }
            }
        }
    }
    out
}

/// Merge search hits from every addon: first occurrence of a
/// (kind, id) keeps its place, later duplicates only fill fields
/// the first copy lacks (poster, rating, year…). Items without a
/// kind/id/name cannot open a title page and are dropped.
pub fn dedupe_search_results(items: Vec<MetaPreview>) -> Vec<MetaPreview> {
    let mut out: Vec<MetaPreview> = Vec::new();
    let mut index: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();
    for item in items {
        if item.kind.is_empty() || item.id.is_empty() || item.name.is_empty() {
            continue;
        }
        let key = (item.kind.clone(), item.id.clone());
        match index.get(&key) {
            Some(&i) => {
                let kept = &mut out[i];
                if kept.poster.is_none() {
                    kept.poster = item.poster;
                }
                if kept.background.is_none() {
                    kept.background = item.background;
                }
                if kept.logo.is_none() {
                    kept.logo = item.logo;
                }
                if kept.description.is_none() {
                    kept.description = item.description;
                }
                if kept.release_info.is_none() {
                    kept.release_info = item.release_info;
                }
                if kept.runtime.is_none() {
                    kept.runtime = item.runtime;
                }
                if kept.imdb_rating.is_none() {
                    kept.imdb_rating = item.imdb_rating;
                }
                if kept.genres.is_empty() {
                    kept.genres = item.genres;
                }
            }
            None => {
                index.insert(key, out.len());
                out.push(item);
            }
        }
    }
    out
}

/// Base = transport URL minus one trailing /manifest.json (config
/// segment preserved verbatim). HTTPS only.
pub fn addon_base(manifest_url: &str) -> CoreResult<String> {
    let url = manifest_url.trim();
    if !url.starts_with("https://") {
        return Err(CoreError::HttpOnlyAddon);
    }
    let (path, _query) = match url.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (url, None),
    };
    let base = path
        .strip_suffix("/manifest.json")
        .unwrap_or_else(|| path.trim_end_matches('/'));
    Ok(base.trim_end_matches('/').to_string())
}

pub fn parse_manifest(v: &serde_json::Value) -> CoreResult<Manifest> {
    let id = v
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or(CoreError::Contract("manifest.id"))?
        .to_string();
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or(&id)
        .to_string();
    let types = str_vec(v.get("types"));
    let id_prefixes = str_vec(v.get("idPrefixes"));
    let mut resources = Vec::new();
    if let Some(arr) = v.get("resources").and_then(|x| x.as_array()) {
        for r in arr {
            match r {
                serde_json::Value::String(s) => resources.push(ResourceDecl {
                    name: s.clone(),
                    types: types.clone(),
                    id_prefixes: id_prefixes.clone(),
                }),
                serde_json::Value::Object(_) => resources.push(ResourceDecl {
                    name: r.get("name").and_then(|x| x.as_str()).unwrap_or_default().into(),
                    types: {
                        let t = str_vec(r.get("types"));
                        if t.is_empty() { types.clone() } else { t }
                    },
                    id_prefixes: {
                        let p = str_vec(r.get("idPrefixes"));
                        if p.is_empty() { id_prefixes.clone() } else { p }
                    },
                }),
                _ => {}
            }
        }
    }
    let mut catalogs = Vec::new();
    if let Some(arr) = v.get("catalogs").and_then(|x| x.as_array()) {
        for c in arr {
            let (Some(cid), Some(kind)) = (
                c.get("id").and_then(|x| x.as_str()),
                c.get("type").and_then(|x| x.as_str()),
            ) else {
                continue;
            };
            let mut extra = Vec::new();
            if let Some(extras) = c.get("extra").and_then(|x| x.as_array()) {
                for e in extras {
                    if let Some(name) = e.get("name").and_then(|x| x.as_str()) {
                        extra.push(ExtraDecl {
                            name: name.to_string(),
                            is_required: e
                                .get("isRequired")
                                .and_then(|x| x.as_bool())
                                .unwrap_or(false),
                            options: str_vec(e.get("options")),
                        });
                    }
                }
            }
            catalogs.push(CatalogDecl {
                id: cid.to_string(),
                kind: kind.to_string(),
                name: c
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or(cid)
                    .to_string(),
                extra,
            });
        }
    }
    Ok(Manifest { id, name, resources, types, id_prefixes, catalogs })
}

fn str_vec(v: Option<&serde_json::Value>) -> Vec<String> {
    match v {
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

pub fn fetch_addon(row: &AddonRow) -> CoreResult<Addon> {
    let base = addon_base(row.manifest_url.expose())?;
    let query = row
        .manifest_url
        .expose()
        .split_once('?')
        .map(|(_, q)| q.trim().to_string())
        .filter(|q| !q.is_empty());
    let url = match &query {
        Some(q) => format!("{base}/manifest.json?{q}"),
        None => format!("{base}/manifest.json"),
    };
    let v = get_json_timeout(&url, 256 * 1024, &[], 6)?;
    let manifest = parse_manifest(&v)?;
    Ok(Addon {
        display_name: row.name.clone().unwrap_or_else(|| manifest.name.clone()),
        base: Secret::new(base),
        query: query.map(Secret::new),
        manifest,
    })
}

/// Rebuild an Addon from a disk-cached manifest + the live row
/// (base/query come from the secret row in memory, never from disk).
pub fn addon_from_cached_manifest(row: &AddonRow, manifest: Manifest) -> CoreResult<Addon> {
    let base = addon_base(row.manifest_url.expose())?;
    let query = row
        .manifest_url
        .expose()
        .split_once('?')
        .map(|(_, q)| q.trim().to_string())
        .filter(|q| !q.is_empty());
    Ok(Addon {
        display_name: row.name.clone().unwrap_or_else(|| manifest.name.clone()),
        base: Secret::new(base),
        query: query.map(Secret::new),
        manifest,
    })
}

fn with_addon_query(addon: &Addon, url: String) -> String {
    match &addon.query {
        Some(q) => format!("{url}?{}", q.expose()),
        None => url,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetaPreview {
    pub id: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub poster: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub background: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub logo: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub description: Option<String>,
    #[serde(
        default,
        rename = "releaseInfo",
        deserialize_with = "de_opt_string"
    )]
    pub release_info: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub runtime: Option<String>,
    #[serde(
        default,
        rename = "imdbRating",
        deserialize_with = "de_opt_f64"
    )]
    pub imdb_rating: Option<f64>,
    #[serde(default, deserialize_with = "de_string_vec")]
    pub genres: Vec<String>,
}

impl MetaPreview {
    pub fn sanitized(mut self) -> Self {
        self.poster = self.poster.and_then(|u| artwork_url(&u));
        self.background = self.background.and_then(|u| artwork_url(&u));
        self.logo = self.logo.and_then(|u| artwork_url(&u));
        self
    }
}

/// HTTPS artwork only; http upgraded solely for image.tmdb.org.
pub fn artwork_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.starts_with("https://") {
        Some(url.to_string())
    } else if let Some(rest) = url.strip_prefix("http://image.tmdb.org/") {
        Some(format!("https://image.tmdb.org/{rest}"))
    } else {
        None
    }
}

/// Rewrite a TMDB image size segment to the bucket we need.
pub fn tmdb_resize(url: &str, size: &str) -> String {
    const SIZES: [&str; 9] = [
        "w92", "w154", "w185", "w300", "w342", "w500", "w780", "w1280", "original",
    ];
    // Cinemeta/metahub posters: large/medium -> small (card size).
    if url.contains("images.metahub.space/poster/") {
        return url
            .replace("/poster/large/", "/poster/small/")
            .replace("/poster/medium/", "/poster/small/");
    }
    if let Some(rest) = url.strip_prefix("https://image.tmdb.org/t/p/") {
        if let Some((seg, tail)) = rest.split_once('/') {
            if SIZES.contains(&seg) {
                return format!("https://image.tmdb.org/t/p/{size}/{tail}");
            }
        }
    }
    url.to_string()
}

pub fn catalog_url(base: &str, kind: &str, catalog_id: &str, extras: &[(String, String)]) -> String {
    let mut url = format!(
        "{base}/catalog/{}/{}.json",
        encode_segment(kind, false),
        encode_segment(catalog_id, false)
    );
    let pairs: Vec<String> = extras
        .iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .map(|(k, v)| format!("{}={}", encode_query(k), encode_query(v)))
        .collect();
    if !pairs.is_empty() {
        url = format!(
            "{base}/catalog/{}/{}/{}.json",
            encode_segment(kind, false),
            encode_segment(catalog_id, false),
            pairs.join("&")
        );
    }
    url
}

pub fn meta_url(base: &str, kind: &str, item_id: &str) -> String {
    format!(
        "{base}/meta/{}/{}.json",
        encode_segment(kind, false),
        encode_segment(item_id, true)
    )
}

pub fn fetch_catalog(
    addon: &Addon,
    decl: &CatalogDecl,
    skip: usize,
    extra: Option<(&str, &str)>,
) -> CoreResult<Vec<MetaPreview>> {
    fetch_catalog_timeout(addon, decl, skip, extra, 10)
}

/// `fetch_catalog` with a caller-chosen deadline: global search
/// fans out to every addon at once, so one slow addon must give
/// up sooner than a home row would.
pub fn fetch_catalog_timeout(
    addon: &Addon,
    decl: &CatalogDecl,
    skip: usize,
    extra: Option<(&str, &str)>,
    timeout_secs: u64,
) -> CoreResult<Vec<MetaPreview>> {
    let mut extras: Vec<(String, String)> = Vec::new();
    if let Some((k, v)) = extra {
        extras.push((k.to_string(), v.to_string()));
    }
    if skip > 0 && decl.has_extra("skip") {
        extras.push(("skip".into(), skip.to_string()));
    }
    let url = with_addon_query(
        addon,
        catalog_url(addon.base.expose(), &decl.kind, &decl.id, &extras),
    );
    let v = get_json_timeout(&url, 4 * 1024 * 1024, &[], timeout_secs)?;
    Ok(parse_catalog_response(&v))
}

pub fn parse_catalog_response(v: &serde_json::Value) -> Vec<MetaPreview> {
    let mut out = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    if let Some(metas) = v.get("metas").and_then(|x| x.as_array()) {
        for m in metas {
            if let Ok(item) = serde_json::from_value::<MetaPreview>(m.clone()) {
                if item.id.is_empty() || item.name.is_empty() {
                    continue;
                }
                let key = (item.kind.clone(), item.id.clone());
                if seen.contains(&key) {
                    continue;
                }
                seen.push(key);
                out.push(item.sanitized());
            }
        }
    }
    out
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Video {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub season: Option<u32>,
    #[serde(default)]
    pub episode: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub released: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub thumbnail: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub overview: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub runtime: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetaDetail {
    #[serde(flatten)]
    pub preview: MetaPreview,
    #[serde(default, deserialize_with = "de_string_vec")]
    pub cast: Vec<String>,
    #[serde(default, deserialize_with = "de_string_vec")]
    pub director: Vec<String>,
    #[serde(default, deserialize_with = "de_string_vec")]
    pub writer: Vec<String>,
    #[serde(default)]
    pub videos: Vec<Video>,
}

pub fn fetch_meta(addons: &[Addon], kind: &str, item_id: &str) -> CoreResult<MetaDetail> {
    let mut last_err = CoreError::Contract("meta");
    for addon in addons {
        if !addon.manifest.supports_meta(kind, item_id) {
            continue;
        }
        let url = with_addon_query(addon, meta_url(addon.base.expose(), kind, item_id));
        match get_json_timeout(&url, 8 * 1024 * 1024, &[], 8) {
            Ok(v) => {
                if let Some(meta) = v.get("meta") {
                    if let Ok(mut detail) =
                        serde_json::from_value::<MetaDetail>(meta.clone())
                    {
                        detail.preview = detail.preview.sanitized();
                        for video in &mut detail.videos {
                            video.thumbnail =
                                video.thumbnail.take().and_then(|u| artwork_url(&u));
                            if video.overview.is_none() {
                                video.overview = video.description.clone();
                            }
                        }
                        return Ok(detail);
                    }
                }
                last_err = CoreError::Contract("meta-shape");
            }
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// Group episodes by season (specials last), episodes ascending.
pub fn group_episodes(videos: &[Video]) -> Vec<(Option<u32>, Vec<Video>)> {
    let mut groups: Vec<(Option<u32>, Vec<Video>)> = Vec::new();
    for v in videos {
        if let Some(g) = groups.iter_mut().find(|(s, _)| *s == v.season) {
            g.1.push(v.clone());
        } else {
            groups.push((v.season, vec![v.clone()]));
        }
    }
    for (_, eps) in &mut groups {
        eps.sort_by_key(|e| e.episode.unwrap_or(u32::MAX));
    }
    groups.sort_by_key(|(s, _)| match s {
        Some(0) => (2, 0),
        Some(n) => (0, *n),
        None => (1, 0),
    });
    groups
}

pub fn arabic_catalog_label(id: &str, name: &str, kind: &str) -> String {
    let hay = format!("{} {}", id.to_lowercase(), name.to_lowercase());
    let base: Option<&str> = if hay.contains("trending") {
        Some("الرائج الآن")
    } else if hay.contains("airing") {
        Some("يُعرض اليوم")
    } else if hay.contains("acclaimed") || hay.contains("top") {
        Some("الأعلى تقييمًا")
    } else if hay.contains("upcoming") {
        Some("قادم قريبًا")
    } else if hay.contains("popular") {
        Some("الأكثر شعبية")
    } else if hay.contains("netflix") {
        Some("Netflix")
    } else if hay.contains("disney") {
        Some("Disney+")
    } else if hay.contains("prime") {
        Some("Prime Video")
    } else if hay.contains("documentar") {
        Some("وثائقيات")
    } else if hay.contains("family") {
        Some("عائلي")
    } else if hay.contains("international") {
        Some("عالمي")
    } else if hay.contains("independent") || hay.contains("indie") {
        Some("مستقل")
    } else if hay.contains("language") {
        Some("حسب اللغة")
    } else if hay.contains("year") {
        Some("حسب السنة")
    } else if hay.contains("new") || hay.contains("latest") {
        Some("جديد")
    } else {
        None
    };
    match base {
        Some(label) => {
            let suffix = match kind {
                "movie" => " — أفلام",
                "series" => " — مسلسلات",
                _ => "",
            };
            // Brand rows read naturally without a kind suffix when the
            // addon name already carries it; keep suffix for clarity.
            format!("{label}{suffix}")
        }
        None => name.to_string(),
    }
}

// ------------------------------------------------- streams/subtitles

impl Manifest {
    pub fn supports_resource(&self, name: &str, kind: &str, item_id: &str) -> bool {
        self.resources.iter().any(|r| {
            r.name == name
                && (r.types.is_empty() || r.types.iter().any(|t| t == kind))
                && (r.id_prefixes.is_empty()
                    || r.id_prefixes.iter().any(|p| item_id.starts_with(p.as_str())))
        })
    }
}

/// Strict source separation (owner rule): debrid/cached, cloud and
/// raw P2P never mix; autoplay only ever picks Debrid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceClass {
    Debrid,
    Cloud,
    P2p,
}

#[derive(Clone)]
pub struct StreamSource {
    pub addon_name: String,
    pub name: String,
    pub title: String,
    pub url: Option<Secret>,
    pub info_hash: Option<String>,
    pub class: SourceClass,
    pub quality: String,
    pub score: i64,
    pub size_bytes: Option<u64>,
    pub seeders: Option<u32>,
    pub codec: String,
    pub audio: String,
    pub filename: String,
    /// behaviorHints.proxyHeaders.request (mawj passes these to
    /// the player; some sources 403 without them). Secrets: never
    /// logged or shown.
    pub headers: Vec<(String, String)>,
    /// behaviorHints.notReady: listed but never playable/autoplay.
    pub not_ready: bool,
}

impl fmt::Debug for StreamSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StreamSource({:?} {} {})", self.class, self.addon_name, self.quality)
    }
}

pub fn classify_stream(name: &str, title: &str, has_url: bool, has_hash: bool) -> SourceClass {
    if has_hash && !has_url {
        return SourceClass::P2p;
    }
    let text = format!("{name} {title}").to_lowercase();
    let debrid = [
        "⚡", "cached", "debrid", "torbox", "real-debrid", "realdebrid",
        "alldebrid", "premiumize", "debrid-link", "[rd", "[tb", "[ad",
    ];
    if debrid.iter().any(|k| text.contains(k)) {
        return SourceClass::Debrid;
    }
    // Any other direct URL is treated as cloud/direct: playable
    // manually, never autoplayed as debrid.
    SourceClass::Cloud
}

pub fn stream_score(name: &str, title: &str) -> (String, i64) {
    let text = format!("{name} {title}").to_lowercase();
    let (quality, mut score) = if text.contains("2160") || text.contains("4k") {
        ("4K", 4000)
    } else if text.contains("1080") {
        ("1080p", 3000)
    } else if text.contains("720") {
        ("720p", 2000)
    } else if text.contains("480") {
        ("480p", 1000)
    } else {
        ("", 0)
    };
    if text.contains("dolby vision") || text.contains(" dv") || text.contains("dovi") {
        score += 300;
    }
    if text.contains("hdr10+") {
        score += 250;
    } else if text.contains("hdr") {
        score += 200;
    }
    if text.contains("atmos") {
        score += 100;
    }
    // Cached on the debrid service first; uncached last.
    if text.contains("uncached") || text.contains('⏳') {
        score -= 800;
    } else if text.contains("cached") || text.contains('⚡') {
        score += 400;
    }
    if text.contains("remux") {
        score += 150;
    }
    if text.contains("bluray") || text.contains("blu-ray") {
        score += 80;
    }
    if text.contains("web-dl") || text.contains("webdl") {
        score += 60;
    }
    // CAM/TS recordings are never "best" (mawj smart-source rule).
    if [" cam", "hdcam", "hdtc", " telesync", " ts ", "scr "]
        .iter()
        .any(|k| text.contains(k))
    {
        score -= 2500;
    }
    (quality.to_string(), score)
}

/// Parse size ("18.5 GB", "700 MB", "💾 1.4GB") from release text.
/// Dirty copies (CAM/TS/SCR) hidden by default; shown only when
/// nothing clean exists.
pub fn is_dirty_copy(name: &str, title: &str) -> bool {
    let text = format!(" {name} {title} ").to_lowercase();
    [" cam", "hdcam", "hdtc", " telesync", " ts ", " hdts", "scr ", "dvdscr"]
        .iter()
        .any(|k| text.contains(k))
}

fn parse_size_bytes(text: &str) -> Option<u64> {
    let lower = text.to_lowercase();
    for (unit, mult) in [("gb", 1_000_000_000f64), ("mb", 1_000_000f64), ("tb", 1_000_000_000_000f64)] {
        let mut search = 0;
        while let Some(pos) = lower[search..].find(unit) {
            let end = search + pos;
            let num: String = lower[..end]
                .chars()
                .rev()
                .skip_while(|c| *c == ' ')
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if let Ok(v) = num.parse::<f64>() {
                if v > 0.0 {
                    return Some((v * mult) as u64);
                }
            }
            search = end + unit.len();
        }
    }
    None
}

/// Parse seeders ("👤 123", "Seeders: 45", "S: 45").
fn parse_seeders(text: &str) -> Option<u32> {
    for marker in ["👤", "seeders", "seeds", "s:"] {
        if let Some(pos) = text.to_lowercase().find(marker) {
            let rest = &text[pos + marker.len()..];
            let num: String = rest
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(v) = num.parse::<u32>() {
                return Some(v);
            }
        }
    }
    None
}

fn parse_codec(text: &str) -> String {
    let t = text.to_lowercase();
    if t.contains("av1") {
        "AV1".into()
    } else if t.contains("hevc") || t.contains("x265") || t.contains("h.265") || t.contains("h265") {
        "HEVC".into()
    } else if t.contains("x264") || t.contains("h.264") || t.contains("h264") || t.contains("avc") {
        "H.264".into()
    } else {
        String::new()
    }
}

fn parse_audio(text: &str) -> String {
    let t = text.to_lowercase();
    if t.contains("atmos") {
        "Atmos".into()
    } else if t.contains("dts-hd") || t.contains("dts:x") || t.contains("dtsx") {
        "DTS-HD".into()
    } else if t.contains("dts") {
        "DTS".into()
    } else if t.contains("truehd") {
        "TrueHD".into()
    } else if t.contains("ddp") || t.contains("dd+") || t.contains("eac3") {
        "DD+".into()
    } else if t.contains("aac") {
        "AAC".into()
    } else if t.contains("ac3") || t.contains("dd5") {
        "DD".into()
    } else {
        String::new()
    }
}

fn parse_streams(addon_name: &str, v: &serde_json::Value) -> Vec<StreamSource> {
    let mut out = Vec::new();
    let arr_owned;
    let arr_ref = match v.get("streams").and_then(|x| x.as_array()) {
        Some(a) => Some(a),
        None => {
            arr_owned = v.as_array().cloned();
            arr_owned.as_ref()
        }
    };
    if let Some(arr) = arr_ref {
        for item in arr {
            let name = item.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let title = item
                .get("title")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let description = item
                .get("description")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let url = item
                .get("url")
                .and_then(|x| x.as_str())
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
                .map(|u| Secret::new(u.to_string()));
            let info_hash = item
                .get("infoHash")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string());
            if url.is_none() && info_hash.is_none() {
                continue;
            }
            let hints = item.get("behaviorHints");
            let filename = hints
                .and_then(|h| h.get("filename"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let text = format!("{name} {title} {description} {filename}");
            let size_bytes = hints
                .and_then(|h| h.get("videoSize"))
                .and_then(|x| x.as_u64())
                .filter(|n| *n > 0)
                .or_else(|| parse_size_bytes(&text));
            let class = classify_stream(&name, &text, url.is_some(), info_hash.is_some());
            let (quality, mut score) = stream_score(&name, &text);
            // Bigger file at same quality usually means higher bitrate;
            // capped so size never outranks a quality tier.
            if let Some(bytes) = size_bytes {
                score += ((bytes / 1_000_000_000) as i64 * 10).min(200);
            }
            let seeders = parse_seeders(&text);
            if let Some(sd) = seeders {
                score += (sd as i64).min(100);
            }
            let headers: Vec<(String, String)> = hints
                .and_then(|h| h.get("proxyHeaders"))
                .and_then(|p| p.get("request"))
                .and_then(|r| r.as_object())
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| {
                            v.as_str().map(|s| (k.clone(), s.to_string()))
                        })
                        .filter(|(k, _)| !k.eq_ignore_ascii_case("range"))
                        .collect()
                })
                .unwrap_or_default();
            out.push(StreamSource {
                addon_name: addon_name.to_string(),
                name,
                title,
                url,
                info_hash,
                class,
                quality,
                score,
                size_bytes,
                seeders,
                codec: parse_codec(&text),
                audio: parse_audio(&text),
                filename,
                headers,
                not_ready: hints
                    .and_then(|h| h.get("notReady"))
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
            });
        }
    }
    out
}

/// Per-addon fetch diagnostic: name + timing + count + error tag.
/// Never carries the configured URL or any secret.
#[derive(Clone, Debug)]
pub struct AddonStreamDiag {
    pub addon_name: String,
    pub ms: u128,
    pub count: usize,
    pub error: Option<String>,
}

/// Deduplicate by URL / info-hash, keeping the best-scored copy.
pub fn dedupe_streams(all: Vec<StreamSource>) -> Vec<StreamSource> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<StreamSource> = Vec::new();
    for src in all {
        let key = match (&src.url, &src.info_hash) {
            (Some(u), _) => format!("u:{}", u.expose()),
            (None, Some(h)) => format!("h:{}", h.to_lowercase()),
            _ => format!("t:{}:{}", src.addon_name, src.title),
        };
        match seen.get(&key) {
            Some(&i) => {
                if src.score > out[i].score {
                    out[i] = src;
                }
            }
            None => {
                seen.insert(key, out.len());
                out.push(src);
            }
        }
    }
    out
}

/// Sort best-first inside each class; classes stay separated in UI.
pub fn sort_streams(all: &mut [StreamSource]) {
    all.sort_by(|a, b| b.score.cmp(&a.score));
}

/// Mawj-style source pull: every supporting addon in parallel, each
/// result published the moment it lands (never wait for the slowest
/// addon), short timeout + one retry on transient failure, per-addon
/// diagnostics. Configured addon URLs stay secret, never logged.
pub fn fetch_streams_streaming<F: FnMut(AddonStreamDiag, Vec<StreamSource>)>(
    addons: &[Addon],
    kind: &str,
    item_id: &str,
    mut publish: F,
) {
    let _ = (kind, item_id);
    let supporting: Vec<Addon> = addons
        .iter()
        .filter(|a| {
            a.manifest
                .resources
                .iter()
                .any(|res| res.name == "stream")
        })
        .cloned()
        .collect();
    let (tx, rx) = std::sync::mpsc::channel::<(AddonStreamDiag, Vec<StreamSource>)>();
    for addon in supporting {
        let tx = tx.clone();
        let kind = kind.to_string();
        let item_id = item_id.to_string();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let url = with_addon_query(
                &addon,
                format!(
                    "{}/stream/{}/{}.json",
                    addon.base.expose(),
                    encode_segment(&kind, false),
                    encode_segment(&item_id, true)
                ),
            );
            // 10s exact per-request cap + one retry after 400ms
            // on network failure only; other errors fail fast.
            let mut attempt = 0;
            let result = loop {
                attempt += 1;
                match get_json_timeout(&url, 32 * 1024 * 1024, &[], 10) {
                    Ok(v) => break Ok(v),
                    Err(e) => {
                        // Retry once on network failure only:
                        // 5xx/429 answers are final for this pull.
                        let transient = matches!(e, CoreError::Network);
                        if transient && attempt < 2 {
                            std::thread::sleep(Duration::from_millis(400));
                            continue;
                        }
                        break Err(e);
                    }
                }
            };
            let (sources, error) = match result {
                Ok(v) => (parse_streams(&addon.manifest.name, &v), None),
                Err(e) => (Vec::new(), Some(error_tag(&e))),
            };
            let diag = AddonStreamDiag {
                addon_name: addon.manifest.name.clone(),
                ms: started.elapsed().as_millis(),
                count: sources.len(),
                error,
            };
            let _ = tx.send((diag, sources));
        });
    }
    drop(tx);
    for (diag, sources) in rx {
        publish(diag, sources);
    }
}

fn error_tag(e: &CoreError) -> String {
    match e {
        CoreError::Network => "شبكة/مهلة".into(),
        CoreError::RateLimited { .. } => "حد طلبات".into(),
        CoreError::Server { status } => format!("خادم {status}"),
        CoreError::Contract(_) => "رد غير صالح".into(),
        _ => "خطأ".into(),
    }
}

/// All stream addons in parallel; results sorted best-first inside
/// each class. Configured addon URLs stay secret, never logged.
pub fn fetch_streams(addons: &[Addon], kind: &str, item_id: &str) -> Vec<StreamSource> {
    let mut all = Vec::new();
    fetch_streams_streaming(addons, kind, item_id, |_diag, mut sources| {
        all.append(&mut sources);
    });
    let mut all = dedupe_streams(all);
    sort_streams(&mut all);
    all
}

#[derive(Clone, Debug)]
pub struct SubtitleOption {
    pub lang: String,
    pub url: Secret,
}

pub fn fetch_subtitles(addons: &[Addon], kind: &str, item_id: &str) -> Vec<SubtitleOption> {
    let supporting: Vec<&Addon> = addons
        .iter()
        .filter(|a| a.manifest.supports_resource("subtitles", kind, item_id))
        .collect();
    let mut all: Vec<SubtitleOption> = std::thread::scope(|scope| {
        let handles: Vec<_> = supporting
            .iter()
            .map(|addon| {
                scope.spawn(move || {
                    let url = with_addon_query(
                        addon,
                        format!(
                            "{}/subtitles/{}/{}.json",
                            addon.base.expose(),
                            encode_segment(kind, false),
                            encode_segment(item_id, true)
                        ),
                    );
                    let mut out = Vec::new();
                    if let Ok(v) = get_json_timeout(&url, 4 * 1024 * 1024, &[], 8) {
                        if let Some(arr) = v.get("subtitles").and_then(|x| x.as_array()) {
                            for item in arr {
                                if let (Some(u), Some(lang)) = (
                                    item.get("url").and_then(|x| x.as_str()),
                                    item.get("lang").and_then(|x| x.as_str()),
                                ) {
                                    if u.starts_with("https://") {
                                        out.push(SubtitleOption {
                                            lang: lang.to_string(),
                                            url: Secret::new(u.to_string()),
                                        });
                                    }
                                }
                            }
                        }
                    }
                    out
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    });
    // Arabic first, then English, then the rest.
    all.sort_by_key(|s| match s.lang.as_str() {
        "ara" | "ar" => 0,
        "eng" | "en" => 1,
        _ => 2,
    });
    all
}

/// Download subtitle text (mawj sidecar rules): 8MiB cap, gzip,
/// valid UTF-8 never re-decoded, otherwise Windows-1256
/// (legacy Arabic). ZIP rejected. URL never logged.
pub fn download_subtitle_text(url: &str) -> Option<String> {
    let resp = http_raw("GET", url, &[], None, 12, 8 * 1024 * 1024).ok()?;
    if !(200..=299).contains(&resp.status) || resp.body.starts_with(b"PK\x03\x04") {
        return None;
    }
    Some(decode_subtitle_bytes(&resp.body))
}

fn decode_subtitle_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    const CP1256: [u32; 128] = [8364,1662,8218,402,8222,8230,8224,8225,710,8240,1657,8249,338,1670,1688,1672,1711,8216,8217,8220,8221,8226,8211,8212,1705,8482,1681,8250,339,8204,8205,1722,160,1548,162,163,164,165,166,167,168,169,1726,171,172,173,174,175,176,177,178,179,180,181,182,183,184,185,1563,187,188,189,190,1567,1729,1569,1570,1571,1572,1573,1574,1575,1576,1577,1578,1579,1580,1581,1582,1583,1584,1585,1586,1587,1588,1589,1590,215,1591,1592,1593,1594,1600,1601,1602,1603,224,1604,226,1605,1606,1607,1608,231,232,233,234,235,1609,1610,238,239,1611,1612,1613,1614,244,1615,1616,247,1617,249,1618,251,252,8206,8207,1746];
    bytes
        .iter()
        .map(|&b| {
            if b < 128 {
                b as char
            } else {
                char::from_u32(CP1256[(b - 128) as usize]).unwrap_or('\u{fffd}')
            }
        })
        .collect()
}

/// Intro segment (seconds) from IntroDB when available; manual
/// skip always, auto-skip stays behind a toggle (off default).
pub fn fetch_intro_segment(imdb_id: &str, season: u32, episode: u32) -> Option<(f64, f64)> {
    if !imdb_id.starts_with("tt") {
        return None;
    }
    let url = format!(
        "https://api.introdb.app/segments?imdb_id={}&season={}&episode={}",
        encode_segment(imdb_id, false),
        season,
        episode
    );
    let v = get_json_timeout(&url, 256 * 1024, &[], 6).ok()?;
    let arr = v.as_array()?;
    for seg in arr {
        let kind = seg.get("segment_type").and_then(|x| x.as_str()).unwrap_or("");
        if kind == "intro" || kind == "opening" {
            let start = seg.get("start_sec").and_then(|x| x.as_f64())?;
            let end = seg.get("end_sec").and_then(|x| x.as_f64())?;
            if end > start && start >= 0.0 {
                return Some((start, end));
            }
        }
    }
    None
}

// ----------------------------------------------------------------- TMDB

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TmdbKeyStatus {
    Valid,
    Invalid,
    Unreachable,
}

fn tmdb_is_v4(key: &str) -> bool {
    key.matches('.').count() == 2 && key.len() > 40
}

pub(crate) fn tmdb_get(key: &Secret, path_and_query: &str) -> CoreResult<serde_json::Value> {
    let sep = if path_and_query.contains('?') { "&" } else { "?" };
    if tmdb_is_v4(key.expose()) {
        let url = format!("https://api.themoviedb.org{path_and_query}");
        let auth = format!("Bearer {}", key.expose());
        get_json_timeout(&url, 4 * 1024 * 1024, &[("Authorization", &auth)], 10)
    } else {
        // Concatenation: the keyed URL is a secret, never logged
        // and never reconstructable from a format pattern.
        let mut url = format!("https://api.themoviedb.org{path_and_query}{sep}");
        url.push_str("api_key");
        url.push('=');
        url.push_str(&encode_query(key.expose()));
        get_json_timeout(&url, 4 * 1024 * 1024, &[], 10)
    }
}

pub fn tmdb_validate(key: &Secret) -> TmdbKeyStatus {
    if key.is_empty() {
        return TmdbKeyStatus::Invalid;
    }
    match tmdb_get(key, "/3/configuration") {
        Ok(_) => TmdbKeyStatus::Valid,
        Err(CoreError::SessionInvalid) => TmdbKeyStatus::Invalid,
        Err(CoreError::Server { status: 401 }) => TmdbKeyStatus::Invalid,
        Err(_) => TmdbKeyStatus::Unreachable,
    }
}

#[derive(Debug, Clone, Default)]
pub struct ArtworkSet {
    pub backdrop: Option<String>,
    pub logo: Option<String>,
    pub posters: Vec<String>,
    pub has_arabic_poster: bool,
}

#[derive(Debug, Clone)]
struct TmdbImage {
    file_path: String,
    lang: Option<String>,
    vote_average: f64,
    vote_count: i64,
    width: i64,
}

fn parse_tmdb_images(v: Option<&serde_json::Value>) -> Vec<TmdbImage> {
    let mut out = Vec::new();
    if let Some(arr) = v.and_then(|x| x.as_array()) {
        for img in arr {
            if let Some(path) = img.get("file_path").and_then(|x| x.as_str()) {
                out.push(TmdbImage {
                    file_path: path.to_string(),
                    lang: img
                        .get("iso_639_1")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string()),
                    vote_average: img
                        .get("vote_average")
                        .and_then(|x| x.as_f64())
                        .unwrap_or(0.0),
                    vote_count: img.get("vote_count").and_then(|x| x.as_i64()).unwrap_or(0),
                    width: img.get("width").and_then(|x| x.as_i64()).unwrap_or(0),
                });
            }
        }
    }
    out
}

fn lang_rank(lang: &Option<String>, backdrop: bool) -> u8 {
    match (lang.as_deref(), backdrop) {
        (Some("ar"), _) => 0,
        (None, true) => 1,
        (Some("en"), true) => 2,
        (Some("en"), false) => 1,
        (None, false) => 2,
        _ => 3,
    }
}

fn sort_images(images: &mut [TmdbImage], backdrop: bool) {
    images.sort_by(|a, b| {
        lang_rank(&a.lang, backdrop)
            .cmp(&lang_rank(&b.lang, backdrop))
            .then(b.vote_average.partial_cmp(&a.vote_average).unwrap_or(std::cmp::Ordering::Equal))
            .then(b.vote_count.cmp(&a.vote_count))
            .then(b.width.cmp(&a.width))
    });
}

pub fn select_artwork(v: &serde_json::Value) -> ArtworkSet {
    let mut backdrops = parse_tmdb_images(v.get("backdrops"));
    let mut posters = parse_tmdb_images(v.get("posters"));
    let mut logos = parse_tmdb_images(v.get("logos"));
    sort_images(&mut backdrops, true);
    sort_images(&mut posters, false);
    sort_images(&mut logos, false);
    let img = |size: &str, path: &str| format!("https://image.tmdb.org/t/p/{size}{path}");
    ArtworkSet {
        backdrop: backdrops.first().map(|i| img("w1280", &i.file_path)),
        logo: logos.first().map(|i| img("w500", &i.file_path)),
        has_arabic_poster: posters.iter().any(|p| p.lang.as_deref() == Some("ar")),
        posters: posters
            .iter()
            .take(6)
            .map(|i| img("w500", &i.file_path))
            .collect(),
    }
}

/// Resolve a catalog id to (tmdb_kind, tmdb_id); tt… via /find.
pub fn tmdb_resolve(
    key: &Secret,
    kind: &str,
    item_id: &str,
    cache: &mut HashMap<String, (String, i64)>,
) -> CoreResult<(String, i64)> {
    if let Some(rest) = item_id.strip_prefix("tmdb:") {
        let id: i64 = rest.parse().map_err(|_| CoreError::Contract("tmdb-id"))?;
        return Ok((if kind == "series" { "tv".into() } else { "movie".into() }, id));
    }
    if item_id.starts_with("tt") {
        if let Some(hit) = cache.get(item_id) {
            return Ok(hit.clone());
        }
        let v = tmdb_get(
            key,
            &format!("/3/find/{}?external_source=imdb_id&language=ar-SA", encode_segment(item_id, false)),
        )?;
        for (field, tmdb_kind) in [("movie_results", "movie"), ("tv_results", "tv")] {
            if let Some(first) = v
                .get(field)
                .and_then(|x| x.as_array())
                .and_then(|a| a.first())
            {
                if let Some(id) = first.get("id").and_then(|x| x.as_i64()) {
                    let resolved = (tmdb_kind.to_string(), id);
                    cache.insert(item_id.to_string(), resolved.clone());
                    return Ok(resolved);
                }
            }
        }
    }
    Err(CoreError::Contract("tmdb-resolve"))
}

pub fn tmdb_artwork(
    key: &Secret,
    kind: &str,
    item_id: &str,
    cache: &mut HashMap<String, (String, i64)>,
) -> CoreResult<ArtworkSet> {
    let (tmdb_kind, id) = tmdb_resolve(key, kind, item_id, cache)?;
    let v = tmdb_get(
        key,
        &format!(
            "/3/{tmdb_kind}/{id}/images?language=ar-SA&include_image_language=ar,en,null"
        ),
    )?;
    Ok(select_artwork(&v))
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_classification_separates_classes() {
        assert_eq!(classify_stream("Comet ⚡", "2160p cached", true, false), SourceClass::Debrid);
        assert_eq!(classify_stream("Torrentio", "1080p", false, true), SourceClass::P2p);
        assert_eq!(classify_stream("Direct", "720p", true, false), SourceClass::Cloud);
        let v = serde_json::json!({"streams":[
            {"name":"A ⚡","title":"2160p DV Atmos","url":"https://example.invalid/a"},
            {"name":"B","title":"1080p","infoHash":"abc"}
        ]});
        let parsed = parse_streams("Addon", &v);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].class, SourceClass::Debrid);
        assert!(parsed[0].score > parsed[1].score);
    }

    #[test]
    fn stream_parse_details_and_dedupe() {
        let v = serde_json::json!({"streams":[
            {"name":"Comet ⚡","title":"2160p DV HDR Atmos HEVC 💾 18.5 GB 👤 42","url":"https://example.invalid/a","behaviorHints":{"filename":"Movie.2160p.mkv","videoSize":18500000000u64,"proxyHeaders":{"request":{"User-Agent":"TestAgent","Range":"bytes=0-1"}}}},
            {"name":"Dup","title":"1080p","url":"https://example.invalid/a"},
            {"name":"CAM","title":"1080p HDCAM","url":"https://example.invalid/c"}
        ]});
        let parsed = parse_streams("Addon", &v);
        assert_eq!(parsed[0].size_bytes, Some(18_500_000_000));
        assert_eq!(parsed[0].seeders, Some(42));
        assert_eq!(parsed[0].codec, "HEVC");
        assert_eq!(parsed[0].audio, "Atmos");
        assert_eq!(parsed[0].headers, vec![("User-Agent".to_string(), "TestAgent".to_string())]);
        let deduped = dedupe_streams(parsed);
        assert_eq!(deduped.len(), 2);
        assert!(deduped[0].score > deduped[1].score);
    }

    #[test]
    fn secret_debug_is_redacted() {
        let s = Secret::new("FAKE_SECRET_VALUE");
        assert!(!format!("{s:?}").contains("FAKE"));
        assert!(!format!("{s}").contains("FAKE"));
        assert_eq!(s.masked_hint(), "\u{2022}\u{2022}\u{2022}\u{2022}ALUE");
    }

    #[test]
    fn session_fixture_parses() {
        let client = NuvioClient::new(
            ServerConfig::new("https://example.invalid", "FAKE_KEY").unwrap(),
        );
        let v: serde_json::Value = serde_json::from_str(
            r#"{"access_token":"FAKE_ACCESS","token_type":"bearer","expires_in":3600,
                "expires_at":1893456000,"refresh_token":"FAKE_REFRESH",
                "user":{"id":"synthetic-user","email":"user@example.invalid"}}"#,
        )
        .unwrap();
        let session = client.parse_session(&v).unwrap();
        assert_eq!(session.expires_at_unix, 1893456000);
        assert_eq!(session.user_id, "synthetic-user");
        assert!(!format!("{session:?}").contains("FAKE"));
    }

    #[test]
    fn profile_and_pin_fixtures_parse() {
        let profiles: Vec<Profile> = serde_json::from_str(
            r##"[{"id":"synthetic-1","user_id":"synthetic-user","profile_index":2,
                 "name":"رئيسي","avatar_color_hex":"#1E88E5","uses_primary_addons":true,
                 "pin_enabled":true,"pin_locked_until":null,
                 "updated_at":"2030-01-01T00:00:00Z"}]"##,
        )
        .unwrap();
        assert_eq!(profiles[0].profile_index, 2);
        assert_eq!(effective_addon_profile(&profiles[0]), 1);
    }

    #[test]
    fn addon_rows_normalize_and_dedupe() {
        let v: serde_json::Value = serde_json::from_str(
            r#"[{"url":"https://addons.example.invalid/catalog/manifest.json","name":"تجريبية","enabled":true,"sort_order":0},
                {"url":"https://addons.example.invalid/subs","name":null,"enabled":false,"sort_order":1},
                {"url":"https://addons.example.invalid/catalog/manifest.json","name":"dup","enabled":true,"sort_order":2}]"#,
        )
        .unwrap();
        let rows = parse_addon_rows(&v);
        assert_eq!(rows.len(), 2);
        assert!(rows[1].manifest_url.expose().ends_with("/subs/manifest.json"));
        assert!(!format!("{:?}", rows[0]).contains("example.invalid"));
        assert_eq!(
            addon_base(rows[0].manifest_url.expose()).unwrap(),
            "https://addons.example.invalid/catalog"
        );
        assert!(addon_base("http://addons.example.invalid/manifest.json").is_err());
    }

    #[test]
    fn library_delta_delete_and_progress_key() {
        let mut items: Vec<LibraryItem> = serde_json::from_str(
            r#"[{"content_id":"tt0000001","content_type":"movie","name":"فيلم تجريبي",
                 "poster":null,"release_info":"2030","imdb_rating":7.5,
                 "genres":["Drama"],"added_at":1893456000000}]"#,
        )
        .unwrap();
        let events = vec![DeltaEvent {
            event_id: 42,
            op: DeltaOp::Delete,
            item: LibraryItem {
                content_id: "tt0000001".into(),
                content_type: "movie".into(),
                ..Default::default()
            },
        }];
        apply_library_delta(&mut items, &events);
        assert!(items.is_empty());

        let progress: ProgressRecord = serde_json::from_str(
            r#"{"content_id":"tt0000002","content_type":"series","video_id":"tt0000002:1:2",
                "season":1,"episode":2,"position":600000,"duration":2700000,
                "last_watched":1893456000000}"#,
        )
        .unwrap();
        assert_eq!(progress.key(), "tt0000002_s1e2");
    }

    #[test]
    fn watched_at_packed_normalizes() {
        // 2030-01-01T00:00:00Z == 1893456000000 ms.
        assert_eq!(normalize_watched_at(20300101000000), 1893456000000);
        assert_eq!(normalize_watched_at(1893456000000), 1893456000000);
    }

    #[test]
    fn manifest_and_catalog_fixtures_parse() {
        let manifest = parse_manifest(
            &serde_json::from_str(
                r#"{"id":"synthetic.catalog","name":"كتالوج تجريبي","version":"1.0.0",
                    "resources":["catalog",
                      {"name":"meta","types":["movie","series"],"idPrefixes":["tt","tmdb:"]}],
                    "types":["movie","series"],"idPrefixes":["tt","tmdb:"],
                    "catalogs":[
                      {"type":"movie","id":"tmdb.trending","name":"Trending",
                       "extra":[{"name":"genre","options":["Drama"]},{"name":"skip"}]},
                      {"type":"movie","id":"tmdb.search","name":"Search",
                       "extra":[{"name":"search","isRequired":true}]}]}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(manifest.supports_meta("movie", "tt0000001"));
        assert!(manifest.supports_meta("series", "tmdb:990001"));
        assert!(!manifest.supports_meta("movie", "other:1"));
        assert!(manifest.catalogs[0].browsable());
        assert!(!manifest.catalogs[1].browsable());
        assert_eq!(manifest.catalogs[0].arabic_label(), "الرائج الآن — أفلام");

        let items = parse_catalog_response(
            &serde_json::from_str(
                r#"{"metas":[
                    {"id":"tt0000001","type":"movie","name":"فيلم",
                     "poster":"https://image.tmdb.org/t/p/w500/synthetic.jpg",
                     "releaseInfo":2030,"imdbRating":"8.4","genres":"Drama"},
                    {"id":"tt0000001","type":"movie","name":"مكرر"},
                    {"id":"","type":"movie","name":"بلا معرف"},
                    {"id":"tt0000009","type":"movie","name":"بلا تقييم","imdbRating":"N/A",
                     "poster":"http://untrusted.example.invalid/p.jpg"}]}"#,
            )
            .unwrap(),
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].imdb_rating, Some(8.4));
        assert_eq!(items[0].release_info.as_deref(), Some("2030"));
        assert_eq!(items[1].imdb_rating, None);
        assert_eq!(items[1].poster, None);
    }

    #[test]
    fn url_construction_encoding() {
        assert_eq!(
            catalog_url(
                "https://catalog.example.invalid/CFG",
                "series",
                "tmdb.airing-today",
                &[("skip".into(), "100".into())]
            ),
            "https://catalog.example.invalid/CFG/catalog/series/tmdb.airing-today/skip=100.json"
        );
        let search = catalog_url(
            "https://catalog.example.invalid/CFG",
            "movie",
            "tmdb.search",
            &[("search".into(), "العهد & أكثر".into())],
        );
        assert!(search.contains("search=%D8%A7%D9%84%D8%B9%D9%87%D8%AF%20%26%20"));
        assert_eq!(
            meta_url("https://catalog.example.invalid/CFG", "series", "tmdb:990001"),
            "https://catalog.example.invalid/CFG/meta/series/tmdb:990001.json"
        );
        assert_eq!(
            tmdb_resize("https://image.tmdb.org/t/p/w500/abc.jpg", "w342"),
            "https://image.tmdb.org/t/p/w342/abc.jpg"
        );
        assert_eq!(
            tmdb_resize("https://other.example.invalid/w500/abc.jpg", "w342"),
            "https://other.example.invalid/w500/abc.jpg"
        );
    }

    #[test]
    fn meta_episodes_group_specials_last() {
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0000002","type":"series","name":"مسلسل تجريبي",
                "cast":["ممثل"],"director":"مخرج",
                "videos":[
                  {"id":"tt0000002:0:1","title":"خاصة","season":0,"episode":1},
                  {"id":"tt0000002:1:2","title":"ثانية","season":1,"episode":2},
                  {"id":"tt0000002:1:1","title":"أولى","season":1,"episode":1}]}"#,
        )
        .unwrap();
        let groups = group_episodes(&detail.videos);
        assert_eq!(groups[0].0, Some(1));
        assert_eq!(groups[0].1[0].episode, Some(1));
        assert_eq!(groups[1].0, Some(0));
        assert_eq!(detail.director, vec!["مخرج".to_string()]);
    }

    #[test]
    fn tmdb_artwork_selection_arabic_first() {
        let set = select_artwork(
            &serde_json::from_str(
                r#"{"posters":[
                      {"file_path":"/en.jpg","iso_639_1":"en","vote_average":9.0,"vote_count":100,"width":2000},
                      {"file_path":"/ar.jpg","iso_639_1":"ar","vote_average":5.0,"vote_count":2,"width":1000}],
                    "backdrops":[
                      {"file_path":"/en-bg.jpg","iso_639_1":"en","vote_average":9.0,"vote_count":100,"width":3840},
                      {"file_path":"/null-bg.jpg","iso_639_1":null,"vote_average":5.0,"vote_count":2,"width":1920},
                      {"file_path":"/ar-bg.jpg","iso_639_1":"ar","vote_average":4.0,"vote_count":1,"width":1280}],
                    "logos":[
                      {"file_path":"/en-logo.png","iso_639_1":"en","vote_average":9.0,"vote_count":9,"width":1000},
                      {"file_path":"/ar-logo.png","iso_639_1":"ar","vote_average":5.0,"vote_count":1,"width":800}]}"#,
            )
            .unwrap(),
        );
        assert!(set.posters[0].ends_with("/ar.jpg"));
        assert!(set.backdrop.unwrap().ends_with("/ar-bg.jpg"));
        assert!(set.logo.unwrap().ends_with("/ar-logo.png"));
        assert!(set.has_arabic_poster);
    }

    #[test]
    fn search_catalog_selection() {
        let addon = |manifest: &str| Addon {
            base: Secret::new("https://addons.example.invalid"),
            query: None,
            display_name: "تجريبية".into(),
            manifest: parse_manifest(&serde_json::from_str(manifest).unwrap()).unwrap(),
        };
        let addons = vec![
            // Dedicated search for both kinds + browsable rows that
            // also accept search: only the dedicated ones query,
            // and a duplicated declaration collapses.
            addon(
                r#"{"id":"a","name":"A","catalogs":[
                    {"type":"movie","id":"top","name":"Top",
                     "extra":[{"name":"genre"},{"name":"search"}]},
                    {"type":"movie","id":"search","name":"Search",
                     "extra":[{"name":"search","isRequired":true}]},
                    {"type":"movie","id":"search","name":"Search dup",
                     "extra":[{"name":"search","isRequired":true}]},
                    {"type":"series","id":"search","name":"Search",
                     "extra":[{"name":"search","isRequired":true}]},
                    {"type":"channel","id":"search","name":"Search",
                     "extra":[{"name":"search","isRequired":true}]}]}"#,
            ),
            // No dedicated search: first optional-search catalog per
            // kind stands in, later genre rows are not queried.
            addon(
                r#"{"id":"b","name":"B","catalogs":[
                    {"type":"movie","id":"top","name":"Top",
                     "extra":[{"name":"skip"},{"name":"search"}]},
                    {"type":"movie","id":"genre","name":"Genre",
                     "extra":[{"name":"genre"},{"name":"search"}]},
                    {"type":"series","id":"top","name":"Top",
                     "extra":[{"name":"search"}]},
                    {"type":"movie","id":"plain","name":"Plain"}]}"#,
            ),
            // No search extra at all: contributes nothing.
            addon(
                r#"{"id":"c","name":"C","catalogs":[
                    {"type":"movie","id":"top","name":"Top",
                     "extra":[{"name":"skip"}]}]}"#,
            ),
        ];
        let picked: Vec<(usize, String, String)> = select_search_catalogs(&addons)
            .iter()
            .map(|(i, d)| (*i, d.kind.clone(), d.id.clone()))
            .collect();
        assert_eq!(
            picked,
            vec![
                (0, "movie".into(), "search".into()),
                (0, "series".into(), "search".into()),
                (1, "movie".into(), "top".into()),
                (1, "series".into(), "top".into()),
            ]
        );
        assert!(select_search_catalogs(&[]).is_empty());
    }

    #[test]
    fn search_results_dedupe_merges_fields() {
        let item = |kind: &str, id: &str, name: &str| MetaPreview {
            kind: kind.into(),
            id: id.into(),
            name: name.into(),
            ..Default::default()
        };
        let mut rich = item("movie", "tt1", "نسخة غنية");
        rich.poster = Some("https://image.tmdb.org/t/p/w500/p.jpg".into());
        rich.imdb_rating = Some(8.4);
        rich.release_info = Some("2030".into());
        let out = dedupe_search_results(vec![
            item("movie", "tt1", "الأول"),
            item("series", "tt1", "نفس المعرف، نوع آخر"),
            rich,
            item("", "tt2", "بلا نوع"),
            item("movie", "", "بلا معرف"),
            item("movie", "tt3", ""),
        ]);
        assert_eq!(out.len(), 2);
        // First occurrence keeps its place and name; the duplicate
        // only fills the fields it lacked.
        assert_eq!(out[0].name, "الأول");
        assert_eq!(out[0].imdb_rating, Some(8.4));
        assert_eq!(out[0].release_info.as_deref(), Some("2030"));
        assert!(out[0].poster.is_some());
        assert_eq!(out[1].kind, "series");
    }

    #[test]
    fn device_code_formatting() {
        assert_eq!(format_user_code("abc123"), "ABC-123");
        assert_eq!(format_user_code("ab-c123"), "ABC-123");
    }
}
