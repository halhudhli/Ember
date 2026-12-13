//! Phase 1 player shell wiring: Slint UI <-> core (Nuvio read-only
//! sync, catalogs, TMDB artwork) with all network/decode work on
//! worker threads. Results return via invoke_from_event_loop and are
//! generation-checked so stale responses never paint over new state.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::bridge;
use crate::core::{
    self, Addon, ArtworkSet, CoreError, DeviceLinkStart, DeviceLinkStatus, LibraryItem,
    MetaDetail, MetaPreview, NuvioClient, Profile, ProgressRecord, Secret, ServerConfig,
    Session, TmdbKeyStatus,
};
use crate::images::{self, DecodedImage};
use crate::{
    CatalogRow, EpisodeItem, LoadState, LoginMode, PlayerWindow, PosterItem, ProfileItem,
    RowKind, Screen, SeasonGroup, TitleMeta, TmdbState,
};

const MAX_ROWS: usize = 12;
const MAX_ROW_ITEMS: usize = 30;
const MAX_LIBRARY_ITEMS: usize = 300;

#[derive(Clone, Default)]
struct Title {
    key: String,
    kind: String,
    id: String,
    name: String,
    poster: Option<String>,
    background: Option<String>,
    logo: Option<String>,
    overview: String,
    year: String,
    rating: Option<f64>,
    genres: Vec<String>,
    runtime: String,
    in_library: bool,
    progress: f32,
    progress_label: String,
}

impl Title {
    fn from_preview(p: &MetaPreview, library_ids: &[String]) -> Self {
        Title {
            key: format!("{}/{}", p.kind, p.id),
            kind: p.kind.clone(),
            id: p.id.clone(),
            name: p.name.clone(),
            poster: p.poster.clone().map(|u| core::tmdb_resize(&u, "w342")),
            background: p.background.clone(),
            logo: p.logo.clone(),
            overview: p.description.clone().unwrap_or_default(),
            year: p.release_info.clone().unwrap_or_default(),
            rating: p.imdb_rating,
            genres: p.genres.clone(),
            runtime: p.runtime.clone().unwrap_or_default(),
            in_library: library_ids.iter().any(|id| id == &p.id),
            progress: -1.0,
            progress_label: String::new(),
        }
    }
    fn from_library(item: &LibraryItem) -> Self {
        Title {
            key: format!("{}/{}", item.content_type, item.content_id),
            kind: item.content_type.clone(),
            id: item.content_id.clone(),
            name: item.name.clone(),
            poster: item.poster.clone().and_then(|u| core::artwork_url(&u))
                .map(|u| core::tmdb_resize(&u, "w342")),
            background: item.background.clone().and_then(|u| core::artwork_url(&u)),
            logo: item.logo.clone().and_then(|u| core::artwork_url(&u)),
            overview: item.description.clone().unwrap_or_default(),
            year: item.release_info.clone().unwrap_or_default(),
            rating: item.imdb_rating,
            genres: item.genres.clone(),
            runtime: String::new(),
            in_library: true,
            progress: -1.0,
            progress_label: String::new(),
        }
    }
    fn meta_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.year.is_empty() {
            parts.push(self.year.clone());
        }
        parts.push(if self.kind == "series" { "مسلسل".into() } else { "فيلم".into() });
        if !self.runtime.is_empty() {
            parts.push(self.runtime.clone());
        }
        parts.join(" • ")
    }
    fn to_meta(&self, logo: Option<&DecodedImage>) -> TitleMeta {
        TitleMeta {
            id: self.key.clone().into(),
            title: self.name.clone().into(),
            original_title: SharedString::default(),
            logo: logo.map(|i| i.to_slint()).unwrap_or_default(),
            has_logo: logo.is_some(),
            meta_line: self.meta_line().into(),
            rating_line: self
                .rating
                .map(|r| format!("IMDb {r:.1}"))
                .unwrap_or_default()
                .into(),
            genres_line: self.genres.join(" • ").into(),
            overview: self.overview.clone().into(),
            cast_line: SharedString::default(),
            in_library: self.in_library,
            progress: self.progress,
            progress_label: self.progress_label.clone().into(),
        }
    }
    fn to_poster(&self, image: Option<&DecodedImage>, wide: bool) -> PosterItem {
        PosterItem {
            id: self.key.clone().into(),
            title: self.name.clone().into(),
            year: self.year.clone().into(),
            rating: self
                .rating
                .map(|r| format!("{r:.1}"))
                .unwrap_or_default()
                .into(),
            type_label: if self.kind == "series" { "مسلسل".into() } else { "فيلم".into() },
            poster: image.map(|i| cached_slint_image(&self.key, i)).unwrap_or_default(),
            has_poster: image.is_some(),
            in_library: self.in_library,
            progress: self.progress,
            progress_label: if wide {
                self.progress_label.clone().into()
            } else {
                SharedString::default()
            },
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
struct Prefs {
    profile_index: Option<u8>,
    tmdb_prompt_dismissed: bool,
    tmdb_status: String,
}

struct AppState {
    config: Option<ServerConfig>,
    session: Option<Session>,
    profiles: Vec<Profile>,
    profile: Option<Profile>,
    addons: Vec<Addon>,
    library: Vec<LibraryItem>,
    progress: Vec<ProgressRecord>,
    rows: Vec<(String, String, RowKind, Vec<Title>)>,
    library_titles: Vec<Title>,
    titles: HashMap<String, Title>,
    focused_key: Option<String>,
    focused_logo: Option<DecodedImage>,
    cycle_posters: Vec<DecodedImage>,
    cycle_index: usize,
    cycle_front_a: bool,
    posters: HashMap<String, DecodedImage>,
    posters_dirty: bool,
    pin_profile: Option<Profile>,
    pin_digits: String,
    pin_error_count: i32,
    pin_busy: bool,
    device_generation: u64,
    /// Bumped on sign-out / switch / login-mode change / PIN cancel:
    /// stale workers must never resurrect a previous session/profile.
    auth_generation: u64,
    tmdb_generation: u64,
    restoring: bool,
    login_in_flight: bool,
    poster_order: std::collections::VecDeque<String>,
    cache_label: String,
    tmdb_status: TmdbState,
    tmdb_masked: String,
    prefs: Prefs,
    sync_status: String,
    offline: bool,
    screen_stack: Vec<Screen>,
    title_key: Option<String>,
    title_detail: Option<MetaDetail>,
    tmdb_id_cache: HashMap<String, (String, i64)>,
    last_scroll: Option<Instant>,
}

impl Default for AppState {
    fn default() -> Self {
        AppState {
            config: None,
            session: None,
            profiles: Vec::new(),
            profile: None,
            addons: Vec::new(),
            library: Vec::new(),
            progress: Vec::new(),
            rows: Vec::new(),
            library_titles: Vec::new(),
            titles: HashMap::new(),
            focused_key: None,
            focused_logo: None,
            cycle_posters: Vec::new(),
            cycle_index: 0,
            cycle_front_a: true,
            posters: HashMap::new(),
            posters_dirty: false,
            pin_profile: None,
            pin_digits: String::new(),
            pin_error_count: 0,
            pin_busy: false,
            device_generation: 0,
            auth_generation: 0,
            tmdb_generation: 0,
            restoring: true,
            login_in_flight: false,
            poster_order: std::collections::VecDeque::new(),
            cache_label: "فارغة".into(),
            tmdb_status: TmdbState::None,
            tmdb_masked: String::new(),
            prefs: Prefs::default(),
            sync_status: "لم تتم المزامنة بعد".into(),
            offline: false,
            screen_stack: vec![Screen::Login],
            title_key: None,
            title_detail: None,
            tmdb_id_cache: HashMap::new(),
            last_scroll: None,
        }
    }
}

type Shared = Arc<Mutex<AppState>>;
static SYNC_GENERATION: AtomicU64 = AtomicU64::new(1);

fn artwork_dir() -> PathBuf {
    if let Some(dir) = bridge::cache_dir_path() {
        return dir.join("artwork");
    }
    if let Some(dir) = bridge::files_dir_path() {
        return dir.join("artwork");
    }
    std::env::temp_dir().join("ember-artwork")
}

fn save_slot_json<T: serde::Serialize>(slot: &str, value: &T) -> bool {
    if let Ok(mut bytes) = serde_json::to_vec(value) {
        let ok = bridge::secure_store_put(slot, &bytes);
        for b in &mut bytes {
            *b = 0;
        }
        if !ok {
            bridge::stage("secure-store-put-failed");
        }
        ok
    } else {
        false
    }
}

/// Clear every per-profile/per-account field. Called on profile enter,
/// switch, sign-out and forced login so one profile's library,
/// progress, posters and backdrop can never leak into another's home.
fn clear_profile_state(s: &mut AppState) {
    s.addons.clear();
    s.library.clear();
    s.progress.clear();
    s.rows.clear();
    s.library_titles.clear();
    s.titles.clear();
    s.focused_key = None;
    s.focused_logo = None;
    s.cycle_posters.clear();
    s.cycle_index = 0;
    s.posters.clear();
    s.poster_order.clear();
    s.posters_dirty = false;
    s.title_key = None;
    s.title_detail = None;
    s.pin_profile = None;
    s.pin_digits.clear();
    s.pin_error_count = 0;
    s.pin_busy = false;
    s.offline = false;
    s.sync_status = "لم تتم المزامنة بعد".into();
}

fn clear_content_ui(ui: &PlayerWindow) {
    ui.set_home_rows(ModelRc::new(VecModel::from(Vec::<CatalogRow>::new())));
    ui.set_library_items(ModelRc::new(VecModel::from(Vec::<PosterItem>::new())));
    ui.set_focused_id(SharedString::default());
    ui.set_has_focus(false);
    ui.set_cycling(false);
    ui.set_bg_current(slint::Image::default());
    ui.set_bg_next(slint::Image::default());
    ui.set_has_bg_current(false);
    ui.set_bg_fade(0.0);
    ui.set_offline(false);
}

fn load_slot_json<T: serde::de::DeserializeOwned>(slot: &str) -> Option<T> {
    let mut bytes = bridge::secure_store_get(slot)?;
    let parsed = serde_json::from_slice(&bytes).ok();
    for b in &mut bytes {
        *b = 0;
    }
    parsed
}

fn save_prefs(state: &Shared) {
    let prefs = state.lock().unwrap().prefs.clone();
    save_slot_json("prefs", &prefs);
}

fn remaining_label(position_ms: i64, duration_ms: i64) -> String {
    if duration_ms <= 0 {
        return String::new();
    }
    let remaining_min = ((duration_ms - position_ms).max(0) / 60_000) as i64;
    match remaining_min {
        0 => "أوشك على الانتهاء".into(),
        1 => "تبقّت دقيقة".into(),
        2 => "تبقّت دقيقتان".into(),
        3..=10 => format!("تبقّت {remaining_min} دقائق"),
        _ => format!("تبقّت {remaining_min} دقيقة"),
    }
}

fn cache_size_label() -> String {
    let bytes = images::cache_size_bytes(&artwork_dir());
    if bytes >= 1024 * 1024 {
        format!("{} ميغابايت", bytes / (1024 * 1024))
    } else if bytes > 0 {
        format!("{} كيلوبايت", bytes / 1024)
    } else {
        "فارغة".into()
    }
}

fn set_screen(ui: &PlayerWindow, state: &Shared, screen: Screen) {
    {
        let mut s = state.lock().unwrap();
        if s.screen_stack.last() != Some(&screen) {
            s.screen_stack.push(screen);
        }
    }
    ui.set_screen(screen);
    bridge::set_secure_window(matches!(screen, Screen::Login | Screen::Profiles));
}

fn profile_color(index: u8, hex: &Option<String>) -> slint::Color {
    if let Some(hex) = hex {
        let h = hex.trim_start_matches('#');
        if h.len() == 6 {
            if let Ok(v) = u32::from_str_radix(h, 16) {
                return slint::Color::from_rgb_u8(
                    ((v >> 16) & 0xff) as u8,
                    ((v >> 8) & 0xff) as u8,
                    (v & 0xff) as u8,
                );
            }
        }
    }
    const COLORS: [(u8, u8, u8); 6] = [
        (0xf5, 0xa6, 0x23),
        (0x1e, 0x88, 0xe5),
        (0x8e, 0x24, 0xaa),
        (0x00, 0x97, 0x7b),
        (0xc0, 0x39, 0x2b),
        (0x5e, 0x35, 0xb1),
    ];
    let (r, g, b) = COLORS[((index.max(1) - 1) % 6) as usize];
    slint::Color::from_rgb_u8(r, g, b)
}

fn show_profiles(ui: &PlayerWindow, state: &Shared) {
    let items: Vec<ProfileItem> = {
        let s = state.lock().unwrap();
        s.profiles
            .iter()
            .map(|p| ProfileItem {
                id: p.profile_index.to_string().into(),
                name: p.name.clone().into(),
                avatar: slint::Image::default(),
                has_avatar: false,
                initial: p
                    .name
                    .chars()
                    .next()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "؟".into())
                    .into(),
                color: profile_color(p.profile_index, &p.avatar_color_hex),
                has_pin: p.pin_enabled,
                is_kids: p.name.to_lowercase().contains("kids")
                    || p.name.contains("أطفال"),
            })
            .collect()
    };
    ui.set_profiles(ModelRc::new(VecModel::from(items)));
    ui.set_pin_visible(false);
    set_screen(ui, state, Screen::Profiles);
}

thread_local! {
    /// slint::Image is not Send, so the texture cache lives on the UI
    /// thread: each poster converts RGBA -> Image exactly once instead
    /// of copying ~0.7MB per poster on every model refresh.
    static IMAGE_CACHE: std::cell::RefCell<HashMap<String, slint::Image>> =
        std::cell::RefCell::new(HashMap::new());
}

fn cached_slint_image(key: &str, img: &DecodedImage) -> slint::Image {
    // Sample checksum guards against a changed poster under same key.
    let sample: u64 = img.rgba.iter().step_by(4099).map(|&b| b as u64).sum();
    let cache_key = format!("{key}:{}x{}:{sample}", img.width, img.height);
    IMAGE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 256 {
            cache.clear();
        }
        cache.entry(cache_key).or_insert_with(|| img.to_slint()).clone()
    })
}

fn clear_image_cache() {
    IMAGE_CACHE.with(|cache| cache.borrow_mut().clear());
}

fn build_rows_model(state: &Shared) -> ModelRc<CatalogRow> {
    let s = state.lock().unwrap();
    let rows: Vec<CatalogRow> = s
        .rows
        .iter()
        .map(|(id, title, kind, items)| CatalogRow {
            id: id.clone().into(),
            title: title.clone().into(),
            kind: *kind,
            items: ModelRc::new(VecModel::from(
                items
                    .iter()
                    .map(|t| {
                        t.to_poster(
                            s.posters.get(&t.key),
                            *kind == RowKind::ContinueWatching,
                        )
                    })
                    .collect::<Vec<_>>(),
            )),
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

fn refresh_home_models(ui: &PlayerWindow, state: &Shared) {
    ui.set_home_rows(build_rows_model(state));
    let (library_items, library_state, home_state) = {
        let s = state.lock().unwrap();
        let items: Vec<PosterItem> = s
            .library_titles
            .iter()
            .map(|t| t.to_poster(s.posters.get(&t.key), false))
            .collect();
        let library_state = if s.library_titles.is_empty() {
            LoadState::Empty
        } else {
            LoadState::Ready
        };
        let home_state = if s.rows.iter().all(|(_, _, _, items)| items.is_empty()) {
            if s.offline { LoadState::Error } else { LoadState::Empty }
        } else {
            LoadState::Ready
        };
        (items, library_state, home_state)
    };
    ui.set_library_items(ModelRc::new(VecModel::from(library_items)));
    ui.set_library_state(library_state);
    ui.set_home_state(home_state);
    ui.set_offline(state.lock().unwrap().offline);
    refresh_settings(ui, state);
}

fn refresh_settings(ui: &PlayerWindow, state: &Shared) {
    let s = state.lock().unwrap();
    ui.set_settings_profile_name(
        s.profile.as_ref().map(|p| p.name.clone()).unwrap_or_default().into(),
    );
    ui.set_settings_account(
        s.session
            .as_ref()
            .and_then(|sess| sess.email.clone())
            .unwrap_or_default()
            .into(),
    );
    ui.set_settings_sync_status(s.sync_status.clone().into());
    ui.set_tmdb_state(s.tmdb_status);
    ui.set_tmdb_masked(s.tmdb_masked.clone().into());
    ui.set_show_tmdb_prompt(
        s.tmdb_status == TmdbState::None && !s.prefs.tmdb_prompt_dismissed,
    );
    ui.set_settings_cache_size(format!("{} • {}", s.cache_label, images::stats_line()).into());
    drop(s);
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ui.set_settings_version(
        VERSION.get_or_init(bridge::version_name).clone().into(),
    );
}

// ------------------------------------------------------------ sync flow

fn client_and_session(state: &Shared) -> Option<(NuvioClient, Session)> {
    let s = state.lock().unwrap();
    match (&s.config, &s.session) {
        (Some(config), Some(session)) => {
            Some((NuvioClient::new(config.clone()), session.clone()))
        }
        _ => None,
    }
}

/// Refresh the session if needed (single worker at a time by
/// construction: sync is generation-guarded). Returns false when the
/// session is definitively invalid and the user must log in again.
fn ensure_fresh_session(state: &Shared) -> bool {
    // Single-flight: two workers refreshing with the same rotating
    // refresh token would invalidate each other.
    static REFRESH_LOCK: Mutex<()> = Mutex::new(());
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some((client, session)) = client_and_session(state) else {
        return false;
    };
    if !session.needs_refresh() {
        return true;
    }
    match client.refresh_session(&session.refresh_token) {
        Ok(mut fresh) => {
            if fresh.user_id.is_empty() {
                fresh.user_id = session.user_id.clone();
            }
            if fresh.email.is_none() {
                fresh.email = session.email.clone();
            }
            save_slot_json("session", &fresh);
            state.lock().unwrap().session = Some(fresh);
            true
        }
        Err(CoreError::SessionInvalid) => false,
        // Network / 429 / 5xx / contract: keep the stored session and
        // retry later; only a definitive 401 forces re-login.
        Err(_) => true,
    }
}

/// Poster queue in visible-first order: column-major across rows
/// (first items of every row before later items of the first row),
/// library last, coalesced by URL so duplicates download once.
fn poster_queue(state: &Shared) -> Vec<(String, Vec<String>)> {
    let s = state.lock().unwrap();
    let mut by_url: Vec<(String, Vec<String>)> = Vec::new();
    let push = |key: &str, url: &str, by_url: &mut Vec<(String, Vec<String>)>| {
        if s.posters.contains_key(key) {
            return;
        }
        if let Some((_, keys)) = by_url.iter_mut().find(|(u, _)| u == url) {
            if !keys.iter().any(|k| k == key) {
                keys.push(key.to_string());
            }
        } else {
            by_url.push((url.to_string(), vec![key.to_string()]));
        }
    };
    let max_items = s.rows.iter().map(|(_, _, _, items)| items.len()).max().unwrap_or(0);
    for idx in 0..max_items {
        for (_, _, _, items) in &s.rows {
            if let Some(t) = items.get(idx) {
                if let Some(url) = &t.poster {
                    push(&t.key, url, &mut by_url);
                }
            }
        }
    }
    for t in &s.library_titles {
        if let Some(url) = &t.poster {
            push(&t.key, url, &mut by_url);
        }
    }
    by_url
}

fn spawn_poster_loading(state: Shared, generation: u64) {
    let queue = Arc::new(poster_queue(&state));
    if queue.is_empty() {
        return;
    }
    bridge::stage(&format!("posters-queued-{}", queue.len()));
    let next = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicU64::new(0));
    // 8 bounded workers: a dead/slow host stalls one slot, not all.
    for _ in 0..8 {
        let state = state.clone();
        let queue = queue.clone();
        let next = next.clone();
        let done = done.clone();
        std::thread::spawn(move || {
            let dir = artwork_dir();
            loop {
                if SYNC_GENERATION.load(Ordering::SeqCst) != generation {
                    return;
                }
                let i = next.fetch_add(1, Ordering::SeqCst) as usize;
                let Some((url, keys)) = queue.get(i) else { break };
                if let Some(img) = images::load_artwork(&dir, url, 342, 513) {
                    let mut s = state.lock().unwrap();
                    const MAX_POSTERS: usize = 192;
                    for key in keys {
                        if !s.posters.contains_key(key) {
                            while s.posters.len() >= MAX_POSTERS {
                                match s.poster_order.pop_front() {
                                    Some(old) => { s.posters.remove(&old); }
                                    None => break,
                                }
                            }
                            s.poster_order.push_back(key.clone());
                        }
                        s.posters.insert(key.clone(), img.clone());
                    }
                    s.posters_dirty = true;
                }
                if done.fetch_add(1, Ordering::SeqCst) + 1 == queue.len() as u64 {
                    bridge::stage(&format!("posters-done {}", images::stats_line()));
                }
            }
        });
    }
}

fn compose_rows(state: &Shared, catalog_rows: Vec<(String, String, Vec<Title>)>) {
    let mut s = state.lock().unwrap();
    let library_ids: Vec<String> =
        s.library.iter().map(|i| i.content_id.clone()).collect();
    s.library_titles = s
        .library
        .iter()
        .take(MAX_LIBRARY_ITEMS)
        .map(Title::from_library)
        .collect();
    // Continue watching: progress joined with library metadata.
    let mut continue_items: Vec<Title> = Vec::new();
    for record in s.progress.iter() {
        if continue_items.len() >= MAX_ROW_ITEMS {
            break;
        }
        if record.duration > 0 && record.fraction() >= 0.97 {
            continue;
        }
        let mut title = s
            .library
            .iter()
            .find(|i| i.content_id == record.content_id)
            .map(Title::from_library)
            .unwrap_or_else(|| Title {
                key: format!("{}/{}", record.content_type, record.content_id),
                kind: if record.content_type.is_empty() {
                    "movie".into()
                } else {
                    record.content_type.clone()
                },
                id: record.content_id.clone(),
                name: match (record.season, record.episode) {
                    (Some(season), Some(episode)) => {
                        format!("مسلسل — الموسم {season} الحلقة {episode}")
                    }
                    _ => "عمل قيد المشاهدة".into(),
                },
                ..Default::default()
            });
        title.progress = record.fraction();
        title.progress_label = remaining_label(record.position, record.duration);
        if !continue_items.iter().any(|t: &Title| t.key == title.key) {
            continue_items.push(title);
        }
    }
    let mut rows: Vec<(String, String, RowKind, Vec<Title>)> = Vec::new();
    if !continue_items.is_empty() {
        rows.push((
            "continue".into(),
            "أكمل المشاهدة".into(),
            RowKind::ContinueWatching,
            continue_items,
        ));
    }
    if !s.library_titles.is_empty() {
        rows.push((
            "library".into(),
            "مكتبتي".into(),
            RowKind::Library,
            s.library_titles.iter().take(MAX_ROW_ITEMS).cloned().collect(),
        ));
    }
    for (id, label, items) in catalog_rows {
        if rows.len() >= MAX_ROWS {
            break;
        }
        if !items.is_empty() {
            rows.push((id, label, RowKind::Catalog, items));
        }
    }
    s.titles.clear();
    for (_, _, _, items) in &rows {
        for t in items {
            s.titles.insert(t.key.clone(), t.clone());
        }
    }
    let library_titles = s.library_titles.clone();
    for t in library_titles {
        s.titles.entry(t.key.clone()).or_insert(t);
    }
    let _ = library_ids;
    s.rows = rows;
}

/// Full read-only sync for the selected profile, then catalog rows.
/// Runs on a worker thread; UI updates via invoke_from_event_loop.
fn spawn_sync(state: Shared, weak: slint::Weak<PlayerWindow>) {
    let generation = SYNC_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        if !ensure_fresh_session(&state) {
            let state2 = state.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    force_login(&ui, &state2, "انتهت الجلسة. سجّل الدخول مجددًا");
                }
            });
            return;
        }
        let Some((client, session)) = client_and_session(&state) else {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_home_state(LoadState::Error);
                    ui.set_library_state(LoadState::Error);
                }
            });
            return;
        };
        let Some(profile) = state.lock().unwrap().profile.clone() else {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_home_state(LoadState::Error);
                    ui.set_library_state(LoadState::Error);
                }
            });
            return;
        };
        let idx = profile.profile_index;
        let effective = core::effective_addon_profile(&profile);

        let mut failures: Vec<&'static str> = Vec::new();
        let mut network_failed = false;
        let mut session_invalid = false;
        let stale = |generation: u64| {
            SYNC_GENERATION.load(Ordering::SeqCst) != generation
        };

        let addon_rows = match client.pull_addons(&session, effective) {
            Ok(rows) => rows,
            Err(e) => {
                network_failed |= e == CoreError::Network;
                session_invalid |= e == CoreError::SessionInvalid;
                failures.push("الإضافات");
                Vec::new()
            }
        };
        if stale(generation) {
            return;
        }
        match client.pull_library(&session, idx) {
            Ok(library) => state.lock().unwrap().library = library,
            Err(e) => {
                network_failed |= e == CoreError::Network;
                session_invalid |= e == CoreError::SessionInvalid;
                failures.push("المكتبة");
                // Never retain another profile's library on failure.
                state.lock().unwrap().library.clear();
            }
        }
        if stale(generation) {
            return;
        }
        match client.pull_progress(&session, idx) {
            Ok(progress) => state.lock().unwrap().progress = progress,
            Err(e) => {
                network_failed |= e == CoreError::Network;
                session_invalid |= e == CoreError::SessionInvalid;
                failures.push("تقدم المشاهدة");
                state.lock().unwrap().progress.clear();
            }
        }
        if session_invalid {
            // One refresh-and-retry, else back to login (no retry loop
            // against a dead session showing Empty forever).
            if ensure_fresh_session(&state) && !stale(generation) {
                // Session was refreshed or kept; if it is still the
                // same token, treat as expired.
                let same = client_and_session(&state)
                    .map(|(_, s2)| s2.access_token.expose() == session.access_token.expose())
                    .unwrap_or(true);
                if !same {
                    spawn_sync(state, weak);
                    return;
                }
            }
            let state2 = state.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    force_login(&ui, &state2, "انتهت الجلسة. سجّل الدخول مجددًا");
                }
            });
            return;
        }
        // Watched + provider presence: read for status, values of
        // credentials are never retained (presence names only).
        let watched_count = client.pull_watched(&session, idx).map(|w| w.len()).unwrap_or(0);
        let providers = client
            .pull_provider_presence(&session, idx)
            .unwrap_or_default();

        // Manifests for enabled addons (configured URLs stay secret).
        let mut addons: Vec<Addon> = Vec::new();
        let mut manifest_failed = false;
        for row in addon_rows.iter().filter(|r| r.enabled).take(24) {
            if stale(generation) {
                return;
            }
            match core::fetch_addon(row) {
                Ok(addon) => addons.push(addon),
                Err(e) => {
                    network_failed |= e == CoreError::Network;
                    manifest_failed = true;
                }
            }
        }
        if manifest_failed {
            failures.push("بيانات بعض الإضافات");
        }
        state.lock().unwrap().addons = addons.clone();

        // Catalog first pages, bounded parallelism (6 workers).
        let library_ids: Vec<String> = state
            .lock()
            .unwrap()
            .library
            .iter()
            .map(|i| i.content_id.clone())
            .collect();
        let mut jobs: Vec<(usize, usize)> = Vec::new(); // (addon, catalog)
        for (ai, addon) in addons.iter().enumerate() {
            for (ci, decl) in addon.manifest.catalogs.iter().enumerate() {
                if decl.browsable() {
                    jobs.push((ai, ci));
                }
            }
        }
        // Only MAX_ROWS rows are kept; cap fetched catalogs so sync
        // stays bounded with many addons.
        jobs.truncate(24);
        let job_count = jobs.len();
        let catalog_failures = Arc::new(AtomicU64::new(0));
        let catalog_network = Arc::new(AtomicU64::new(0));
        let next = Arc::new(AtomicU64::new(0));
        let results: Arc<Mutex<Vec<(usize, String, String, Vec<Title>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let jobs = Arc::new(jobs);
        let addons = Arc::new(addons);
        let library_ids = Arc::new(library_ids);
        let mut handles = Vec::new();
        for _ in 0..6.min(job_count.max(1)) {
            let next = next.clone();
            let results = results.clone();
            let jobs = jobs.clone();
            let addons = addons.clone();
            let library_ids = library_ids.clone();
            let catalog_failures = catalog_failures.clone();
            let catalog_network = catalog_network.clone();
            handles.push(std::thread::spawn(move || loop {
                let i = next.fetch_add(1, Ordering::SeqCst) as usize;
                if i >= jobs.len() {
                    break;
                }
                let (ai, ci) = jobs[i];
                let addon = &addons[ai];
                let decl = &addon.manifest.catalogs[ci];
                match core::fetch_catalog(addon, decl, 0, None) {
                    Ok(items) => {
                    let titles: Vec<Title> = items
                        .iter()
                        .take(MAX_ROW_ITEMS)
                        .map(|p| Title::from_preview(p, &library_ids))
                        .collect();
                    results.lock().unwrap().push((
                        i,
                        format!("{}/{}/{}", addon.manifest.id, decl.kind, decl.id),
                        decl.arabic_label(),
                        titles,
                    ));
                    }
                    Err(e) => {
                        catalog_failures.fetch_add(1, Ordering::SeqCst);
                        if e == CoreError::Network {
                            catalog_network.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
        if SYNC_GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        if catalog_failures.load(Ordering::SeqCst) > 0 {
            failures.push("بعض الكتالوجات");
            if catalog_network.load(Ordering::SeqCst) > 0 {
                network_failed = true;
            }
        }
        let mut catalog_rows = results.lock().unwrap().clone();
        catalog_rows.sort_by_key(|(i, _, _, _)| *i);
        let catalog_rows: Vec<(String, String, Vec<Title>)> = catalog_rows
            .into_iter()
            .map(|(_, id, label, titles)| (id, label, titles))
            .collect();

        {
            let mut s = state.lock().unwrap();
            s.offline = network_failed;
            s.sync_status = if failures.is_empty() {
                format!(
                    "آخر مزامنة: الآن • {} إضافة • {} في المكتبة • شوهد {watched_count}{}",
                    s.addons.len(),
                    s.library.len(),
                    if providers.is_empty() {
                        String::new()
                    } else {
                        format!(" • مزودون متصلون: {}", providers.len())
                    }
                )
            } else {
                format!("مزامنة جزئية — تعذّر جلب: {}", failures.join("، "))
            };
        }
        compose_rows(&state, catalog_rows);
        bridge::stage("player-sync-done");
        let state2 = state.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                refresh_home_models(&ui, &state2);
                // Only navigate when still on the loading home; never
                // yank the user out of Library/Settings/Title.
                if ui.get_screen() == Screen::Home {
                    set_screen(&ui, &state2, Screen::Home);
                    let first = {
                        let s = state2.lock().unwrap();
                        if s.focused_key.is_some() {
                            None
                        } else {
                            s.rows.iter().find_map(|(_, _, _, items)| {
                                items.first().map(|t| t.key.clone())
                            })
                        }
                    };
                    if let Some(key) = first {
                        focus_title(&ui, &state2, &key);
                    }
                }
            }
        });
        spawn_poster_loading(state, generation);
    });
}

fn force_login(ui: &PlayerWindow, state: &Shared, message: &str) {
    clear_image_cache();
    bridge::secure_store_delete("session");
    {
        let mut s = state.lock().unwrap();
        s.auth_generation += 1;
        s.device_generation += 1;
        s.session = None;
        s.profile = None;
        s.profiles.clear();
        s.login_in_flight = false;
        s.restoring = false;
        clear_profile_state(&mut s);
    }
    SYNC_GENERATION.fetch_add(1, Ordering::SeqCst);
    clear_content_ui(ui);
    ui.set_login_busy(false);
    ui.set_login_password(SharedString::default());
    ui.set_login_error(message.into());
    ui.set_pin_visible(false);
    set_screen(ui, state, Screen::Login);
}

fn after_login(state: Shared, weak: slint::Weak<PlayerWindow>) {
    let generation = {
        let mut s = state.lock().unwrap();
        s.restoring = false;
        s.login_in_flight = false;
        s.auth_generation
    };
    std::thread::spawn(move || {
        let Some((client, session)) = client_and_session(&state) else {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_login_busy(false);
                    ui.set_login_error("تعذّر بدء الجلسة. حاول مجددًا".into());
                }
            });
            return;
        };
        match client.pull_profiles(&session) {
            Ok(profiles) => {
                if state.lock().unwrap().auth_generation != generation {
                    return;
                }
                state.lock().unwrap().profiles = profiles;
                let state2 = state.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_login_busy(false);
                        ui.set_login_error(SharedString::default());
                        show_profiles(&ui, &state2);
                    }
                });
            }
            Err(e) => {
                if state.lock().unwrap().auth_generation != generation {
                    return;
                }
                let message = e.arabic();
                let state2 = state.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_login_busy(false);
                        if e == CoreError::SessionInvalid {
                            force_login(&ui, &state2, &message);
                        } else {
                            ui.set_login_error(message.into());
                        }
                    }
                });
            }
        }
    });
}

fn enter_profile(ui: &PlayerWindow, state: &Shared, profile: Profile) {
    clear_image_cache();
    {
        let mut s = state.lock().unwrap();
        clear_profile_state(&mut s);
        s.profile = Some(profile.clone());
        s.prefs.profile_index = Some(profile.profile_index);
    }
    SYNC_GENERATION.fetch_add(1, Ordering::SeqCst);
    clear_content_ui(ui);
    // Prefs save off the UI thread (Keystore JNI).
    {
        let state = state.clone();
        std::thread::spawn(move || save_prefs(&state));
    }
    ui.set_pin_visible(false);
    ui.set_pin_busy(false);
    ui.set_home_state(LoadState::Loading);
    ui.set_library_state(LoadState::Loading);
    set_screen(ui, state, Screen::Home);
    refresh_settings(ui, state);
    spawn_sync(state.clone(), ui.as_weak());
}

// ------------------------------------------------------- focus / title

fn load_backdrop(state: Shared, weak: slint::Weak<PlayerWindow>, key: String, url: String) {
    let generation = images::next_generation();
    std::thread::spawn(move || {
        let dir = artwork_dir();
        let resized = core::tmdb_resize(&url, "w1280");
        let Some(img) = images::load_artwork(&dir, &resized, 1600, 900) else {
            return;
        };
        if !images::generation_current(generation) {
            return;
        }
        if state.lock().unwrap().focused_key.as_deref() != Some(key.as_str()) {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                // Two-background protocol: next + fade; promotion in
                // on_bg_fade_finished frees the old decode. If a fade
                // already completed (fade==1, no `changed` would fire
                // again), promote the pending next first.
                if ui.get_bg_fade() >= 0.999 {
                    let pending = ui.get_bg_next();
                    ui.set_bg_current(pending);
                    ui.set_has_bg_current(true);
                    ui.set_bg_fade(0.0);
                }
                ui.set_bg_next(img.to_slint());
                ui.set_bg_fade(1.0);
            }
        });
    });
}

fn load_logo_and_cycle(
    state: Shared,
    weak: slint::Weak<PlayerWindow>,
    title: Title,
    artwork: Option<ArtworkSet>,
) {
    std::thread::spawn(move || {
        let dir = artwork_dir();
        let logo_url = artwork
            .as_ref()
            .and_then(|a| a.logo.clone())
            .or_else(|| title.logo.clone());
        let logo = logo_url
            .as_deref()
            .and_then(|u| images::load_artwork(&dir, u, 800, 267));
        // Poster cycle set: TMDB alternates (Arabic first) or the
        // single addon poster. Background never cycles.
        let mut cycle_urls: Vec<String> = Vec::new();
        if let Some(set) = &artwork {
            if set.has_arabic_poster {
                cycle_urls = set.posters.clone();
            } else {
                if let Some(p) = &title.poster {
                    cycle_urls.push(core::tmdb_resize(p, "w500"));
                }
                cycle_urls.extend(set.posters.iter().cloned());
            }
        } else if let Some(p) = &title.poster {
            cycle_urls.push(core::tmdb_resize(p, "w500"));
        }
        let mut cycle: Vec<DecodedImage> = Vec::new();
        for url in cycle_urls.iter().take(4) {
            if let Some(img) = images::load_artwork(&dir, &core::tmdb_resize(url, "w500"), 500, 750) {
                cycle.push(img);
            }
        }
        {
            let mut s = state.lock().unwrap();
            if s.focused_key.as_deref() != Some(title.key.as_str()) {
                return;
            }
            s.focused_logo = logo;
            s.cycle_posters = cycle;
            s.cycle_index = 0;
            s.cycle_front_a = true;
        }
        let state2 = state.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let s = state2.lock().unwrap();
                if s.focused_key.as_deref() != Some(title.key.as_str()) {
                    return;
                }
                ui.set_focused_meta(title.to_meta(s.focused_logo.as_ref()));
                if let Some(first) = s.cycle_posters.first() {
                    ui.set_cycle_a(first.to_slint());
                    ui.set_cycle_front_a(true);
                }
                ui.set_cycling(s.cycle_posters.len() > 1);
            }
        });
    });
}

fn enrich_artwork(state: Shared, weak: slint::Weak<PlayerWindow>, title: Title) {
    // Source A immediately; source B (TMDB) after focus settles.
    load_logo_and_cycle(state.clone(), weak.clone(), title.clone(), None);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        if state.lock().unwrap().focused_key.as_deref() != Some(title.key.as_str()) {
            return;
        }
        let Some(key_bytes) = bridge::secure_store_get("tmdb") else {
            return;
        };
        let key = Secret::new(String::from_utf8_lossy(&key_bytes).to_string());
        if key.is_empty() {
            return;
        }
        let mut cache = state.lock().unwrap().tmdb_id_cache.clone();
        let result = core::tmdb_artwork(&key, &title.kind, &title.id, &mut cache);
        state.lock().unwrap().tmdb_id_cache = cache;
        match result {
            Ok(set) => {
                if let Some(backdrop) = &set.backdrop {
                    load_backdrop(state.clone(), weak.clone(), title.key.clone(), backdrop.clone());
                }
                load_logo_and_cycle(state, weak, title, Some(set));
            }
            Err(CoreError::SessionInvalid) => {
                // Mark key invalid in Settings, fall back silently.
                {
                    let mut s = state.lock().unwrap();
                    s.tmdb_status = TmdbState::Invalid;
                    s.tmdb_masked.clear();
                    s.prefs.tmdb_status = "invalid".into();
                }
                save_prefs(&state);
                let state2 = state.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        refresh_settings(&ui, &state2);
                    }
                });
            }
            Err(_) => {}
        }
    });
}

fn focus_title(ui: &PlayerWindow, state: &Shared, key: &str) {
    let title = {
        let mut s = state.lock().unwrap();
        s.focused_key = Some(key.to_string());
        s.focused_logo = None;
        s.cycle_posters.clear();
        s.titles.get(key).cloned()
    };
    let Some(title) = title else { return };
    ui.set_focused_id(key.into());
    ui.set_has_focus(true);
    ui.set_focused_meta(title.to_meta(None));
    ui.set_cycling(false);
    if let Some(background) = title
        .background
        .clone()
        .or_else(|| title.poster.clone().map(|p| core::tmdb_resize(&p, "w1280")))
    {
        load_backdrop(state.clone(), ui.as_weak(), key.to_string(), background);
    } else {
        // No artwork: never keep the previous title's backdrop.
        images::next_generation();
        ui.set_bg_current(slint::Image::default());
        ui.set_bg_next(slint::Image::default());
        ui.set_has_bg_current(false);
        ui.set_bg_fade(0.0);
    }
    enrich_artwork(state.clone(), ui.as_weak(), title);
}

fn open_title(ui: &PlayerWindow, state: &Shared, key: &str) {
    let title = state.lock().unwrap().titles.get(key).cloned();
    let Some(title) = title else { return };
    {
        let mut s = state.lock().unwrap();
        s.title_key = Some(key.to_string());
        s.title_detail = None;
    }
    ui.set_title_meta(title.to_meta(state.lock().unwrap().focused_logo.as_ref()));
    ui.set_title_seasons(ModelRc::new(VecModel::from(Vec::<SeasonGroup>::new())));
    ui.set_title_state(LoadState::Loading);
    set_screen(ui, state, Screen::Title);
    focus_title(ui, state, key);

    let state2 = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let addons = state2.lock().unwrap().addons.clone();
        match core::fetch_meta(&addons, &title.kind, &title.id) {
            Ok(detail) => {
                let mut merged = title.clone();
                let p = &detail.preview;
                if !p.name.is_empty() {
                    merged.name = p.name.clone();
                }
                if p.background.is_some() {
                    merged.background = p.background.clone();
                }
                if p.logo.is_some() {
                    merged.logo = p.logo.clone();
                }
                if let Some(desc) = &p.description {
                    merged.overview = desc.clone();
                }
                if !detail.cast.is_empty() || !detail.director.is_empty() {
                    // cast line composed below from detail
                }
                let seasons = build_seasons(&detail, &state2);
                {
                    let mut s = state2.lock().unwrap();
                    s.title_detail = Some(detail.clone());
                    s.titles.insert(merged.key.clone(), merged.clone());
                }
                if let Some(background) = &merged.background {
                    load_backdrop(
                        state2.clone(),
                        weak.clone(),
                        merged.key.clone(),
                        background.clone(),
                    );
                }
                let cast_line = {
                    let mut parts = Vec::new();
                    if !detail.director.is_empty() {
                        parts.push(format!("إخراج: {}", detail.director.join("، ")));
                    }
                    if !detail.cast.is_empty() {
                        parts.push(detail.cast.iter().take(8).cloned().collect::<Vec<_>>().join("، "));
                    }
                    parts.join(" • ")
                };
                let state3 = state2.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        if state3.lock().unwrap().title_key.as_deref()
                            != Some(merged.key.as_str())
                        {
                            return;
                        }
                        let mut meta =
                            merged.to_meta(state3.lock().unwrap().focused_logo.as_ref());
                        meta.cast_line = cast_line.into();
                        ui.set_title_meta(meta);
                        let season_groups: Vec<SeasonGroup> = seasons
                            .into_iter()
                            .map(|g| SeasonGroup {
                                id: g.id.into(),
                                title: g.title.into(),
                                episodes: ModelRc::new(VecModel::from(
                                    g.episodes
                                        .into_iter()
                                        .map(|ep| EpisodeItem {
                                            id: ep.id.into(),
                                            number_label: ep.number_label.into(),
                                            title: ep.title.into(),
                                            meta_line: ep.meta_line.into(),
                                            overview: ep.overview.into(),
                                            still: ep
                                                .still
                                                .as_ref()
                                                .map(|i| i.to_slint())
                                                .unwrap_or_default(),
                                            has_still: ep.still.is_some(),
                                            progress: ep.progress,
                                        })
                                        .collect::<Vec<_>>(),
                                )),
                            })
                            .collect();
                        ui.set_title_seasons(ModelRc::new(VecModel::from(season_groups)));
                        ui.set_title_state(LoadState::Ready);
                    }
                });
            }
            Err(_) => {
                let has_preview = !title.overview.is_empty();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        // Preview data renders; without it, surface a
                        // real error state with retry.
                        ui.set_title_state(if has_preview {
                            LoadState::Ready
                        } else {
                            LoadState::Error
                        });
                    }
                });
            }
        }
    });
}

struct EpisodeData {
    id: String,
    number_label: String,
    title: String,
    meta_line: String,
    overview: String,
    still: Option<DecodedImage>,
    progress: f32,
}
struct SeasonData {
    id: String,
    title: String,
    episodes: Vec<EpisodeData>,
}

fn build_seasons(detail: &MetaDetail, state: &Shared) -> Vec<SeasonData> {
    let progress = state.lock().unwrap().progress.clone();
    let dir = artwork_dir();
    let mut groups = Vec::new();
    let mut still_budget = 30usize;
    for (season, episodes) in core::group_episodes(&detail.videos) {
        let title = match season {
            Some(0) => "حلقات خاصة".to_string(),
            Some(1) => "الموسم الأول".to_string(),
            Some(2) => "الموسم الثاني".to_string(),
            Some(n) => format!("الموسم {n}"),
            None => "الحلقات".to_string(),
        };
        let mut items = Vec::new();
        for ep in episodes.iter().take(200) {
            let record = progress.iter().find(|r| {
                r.video_id == ep.id
                    || (r.content_id == detail.preview.id
                        && r.season == ep.season.map(|s| s as i64)
                        && r.episode == ep.episode.map(|e| e as i64))
            });
            let still = if still_budget > 0 {
                ep.thumbnail.as_deref().and_then(|u| {
                    still_budget -= 1;
                    images::load_artwork(&dir, &core::tmdb_resize(u, "w300"), 500, 281)
                })
            } else {
                None
            };
            let mut meta_parts: Vec<String> = Vec::new();
            if let Some(released) = &ep.released {
                meta_parts.push(released.chars().take(10).collect());
            }
            if let Some(runtime) = &ep.runtime {
                meta_parts.push(runtime.clone());
            }
            items.push(EpisodeData {
                id: ep.id.clone(),
                number_label: ep
                    .episode
                    .map(|e| format!("الحلقة {e}"))
                    .unwrap_or_default(),
                title: ep.title.clone(),
                meta_line: meta_parts.join(" • "),
                overview: ep.overview.clone().unwrap_or_default(),
                still,
                progress: record.map(|r| r.fraction()).unwrap_or(-1.0),
            });
        }
        groups.push(SeasonData {
            id: format!("season-{}", season.map(|s| s.to_string()).unwrap_or_else(|| "x".into())),
            title,
            episodes: items,
        });
    }
    groups
}

fn tap_title(ui: &PlayerWindow, state: &Shared, key: &str) {
    let focused = state.lock().unwrap().focused_key.clone();
    if focused.as_deref() == Some(key) {
        open_title(ui, state, key);
    } else {
        focus_title(ui, state, key);
    }
}

// ------------------------------------------------------------- main UI

pub fn run_player() {
    bridge::stage("player-run-ui-start");
    let ui = PlayerWindow::new().expect("failed to create PlayerWindow");
    let state: Shared = Arc::new(Mutex::new(AppState::default()));

    let icon = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        include_bytes!("../assets/ember-icon-256.rgba"),
        256,
        256,
    );
    ui.set_splash_icon(slint::Image::from_rgba8(icon));
    ui.set_screen(Screen::Login);
    ui.set_login_busy(true); // restoring stored session
    bridge::set_secure_window(true);
    ui.set_home_state(LoadState::Loading);
    ui.set_library_state(LoadState::Loading);
    refresh_settings(&ui, &state);

    // Splash fade.
    let splash_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        splash_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(900), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_splash_visible(false);
            }
        });
    }

    // Poster model refresh (batched) + poster cycle timer.
    let tick_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let mut ticks = 0u64;
        tick_timer.start(slint::TimerMode::Repeated, Duration::from_millis(500), move || {
            ticks += 1;
            let Some(ui) = weak.upgrade() else { return };
            let dirty = {
                let mut s = state.lock().unwrap();
                let d = s.posters_dirty;
                s.posters_dirty = false;
                d
            };
            if dirty && matches!(ui.get_screen(), Screen::Home | Screen::Library) {
                refresh_home_models(&ui, &state);
            }
            // Cycle every 4s, paused while scrolling recently / title open.
            if ticks % 8 == 0 && ui.get_screen() == Screen::Home {
                let next = {
                    let mut s = state.lock().unwrap();
                    let scrolling = s
                        .last_scroll
                        .map(|t| t.elapsed() < Duration::from_secs(2))
                        .unwrap_or(false);
                    if scrolling || s.cycle_posters.len() < 2 {
                        None
                    } else {
                        s.cycle_index = (s.cycle_index + 1) % s.cycle_posters.len();
                        s.cycle_front_a = !s.cycle_front_a;
                        Some((
                            s.cycle_posters[s.cycle_index].clone(),
                            s.cycle_front_a,
                        ))
                    }
                };
                if let Some((img, front_a)) = next {
                    if front_a {
                        ui.set_cycle_a(img.to_slint());
                    } else {
                        ui.set_cycle_b(img.to_slint());
                    }
                    ui.set_cycle_front_a(front_a);
                    ui.set_cycling(true);
                }
            }
        });
    }

    wire_callbacks(&ui, &state);
    restore_session(&ui, &state);

    bridge::stage("player-event-loop-start");
    ui.run().expect("Slint event loop failed");
    bridge::stage("player-event-loop-exited");
    drop(splash_timer);
    drop(tick_timer);
}

fn restore_session(ui: &PlayerWindow, state: &Shared) {
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        images::evict_to_budget(&artwork_dir());
        state.lock().unwrap().cache_label = cache_size_label();
        let config: Option<ServerConfig> = Some(load_slot_json("server").unwrap_or_else(ServerConfig::default_config));
        let session: Option<Session> = load_slot_json("session");
        let prefs: Prefs = load_slot_json("prefs").unwrap_or_default();
        let tmdb_key = bridge::secure_store_get("tmdb")
            .map(|b| Secret::new(String::from_utf8_lossy(&b).to_string()))
            .filter(|k| !k.is_empty());
        {
            let mut s = state.lock().unwrap();
            s.config = config.clone();
            s.session = session.clone();
            s.prefs = prefs.clone();
            if let Some(key) = &tmdb_key {
                s.tmdb_masked = key.masked_hint();
                s.tmdb_status = match prefs.tmdb_status.as_str() {
                    "valid" => TmdbState::Valid,
                    "invalid" => TmdbState::Invalid,
                    _ => TmdbState::Unreachable,
                };
            }
        }
        let configured = config.as_ref().map(|c| c.is_configured()).unwrap_or(false);
        let session_email = session.as_ref().and_then(|s| s.email.clone());
        let state2 = state.clone();
        let weak2 = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() {
                ui.set_server_configured(configured);
                let stored_url = state2
                    .lock()
                    .unwrap()
                    .config
                    .as_ref()
                    .map(|c| c.base_url.clone())
                    .unwrap_or_else(|| core::DEFAULT_SERVER_URL.to_string());
                ui.set_server_url(stored_url.into());
                if let Some(email) = &session_email {
                    ui.set_login_email(email.clone().into());
                }
                refresh_settings(&ui, &state2);
            }
        });
        if config.is_none() || session.is_none() {
            state.lock().unwrap().restoring = false;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_login_busy(false);
                }
            });
            return;
        }
        if !ensure_fresh_session(&state) {
            let state2 = state.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    force_login(&ui, &state2, "انتهت الجلسة. سجّل الدخول مجددًا");
                }
            });
            return;
        }
        // Validate once; network failure keeps the stored session.
        if let Some((client, session)) = client_and_session(&state) {
            match client.validate_session(&session) {
                Ok(()) => {}
                Err(CoreError::SessionInvalid) => {
                    let state2 = state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            force_login(&ui, &state2, "انتهت الجلسة. سجّل الدخول مجددًا");
                        }
                    });
                    return;
                }
                Err(_) => {}
            }
        }
        after_login(state, weak);
    });
}

fn ensure_config_from_ui(
    ui: &PlayerWindow,
    state: &Shared,
) -> Option<ServerConfig> {
    let url = ui.get_server_url().to_string();
    let key = ui.get_server_key().to_string();
    if let Some(config) = state.lock().unwrap().config.clone() {
        if config.is_configured() {
            let url_edited = !url.trim().is_empty()
                && url.trim().trim_end_matches('/') != config.base_url;
            let key_edited = !key.trim().is_empty()
                && key.trim() != config.publishable_key.expose();
            if !url_edited && !key_edited {
                return Some(config);
            }
            // Edited advanced fields: validate + save the new server.
            let new_url = if url_edited { url.as_str() } else { &config.base_url };
            let new_key = if key_edited {
                key.as_str()
            } else {
                config.publishable_key.expose()
            };
            return match ServerConfig::new(new_url, new_key) {
                Ok(new_config) => {
                    save_slot_json("server", &new_config);
                    state.lock().unwrap().config = Some(new_config.clone());
                    ui.set_server_key(SharedString::default());
                    ui.set_server_configured(true);
                    Some(new_config)
                }
                Err(_) => {
                    ui.set_login_error(
                        "إعداد الخادم غير مكتمل. تحقق من الإعدادات المتقدمة".into(),
                    );
                    None
                }
            };
        }
    }
    if key.trim().is_empty()
        && (url.trim().is_empty() || url.trim().trim_end_matches('/') == core::DEFAULT_SERVER_URL)
    {
        let config = ServerConfig::default_config();
        state.lock().unwrap().config = Some(config.clone());
        ui.set_server_configured(true);
        return Some(config);
    }
    match ServerConfig::new(&url, &key) {
        Ok(config) => {
            save_slot_json("server", &config);
            state.lock().unwrap().config = Some(config.clone());
            ui.set_server_configured(true);
            ui.set_server_key(SharedString::default());
            Some(config)
        }
        Err(_) => {
            ui.set_login_error(
                "إعداد الخادم غير مكتمل. تحقق من الإعدادات المتقدمة".into(),
            );
            None
        }
    }
}

fn start_device_link(state: Shared, weak: slint::Weak<PlayerWindow>) {
    let generation = {
        let mut s = state.lock().unwrap();
        s.device_generation += 1;
        s.device_generation
    };
    std::thread::spawn(move || {
        let config = state.lock().unwrap().config.clone().unwrap_or_else(ServerConfig::default_config);
        let config = Some(config);
        let Some(config) = config else {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_login_error(
                        "إعداد الخادم غير مكتمل. تحقق من الإعدادات المتقدمة"
                            .into(),
                    );
                    ui.set_device_expired(true);
                }
            });
            return;
        };
        let client = NuvioClient::new(config);
        let start: DeviceLinkStart = match client.device_link_start("EMBER") {
            Ok(start) => start,
            Err(e) => {
                let message = e.arabic();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_login_error(message.into());
                        ui.set_device_expired(true);
                    }
                });
                return;
            }
        };
        let code = start.user_code.clone();
        let verification_uri = start.verification_uri.clone();
        let weak2 = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() {
                ui.set_device_code(code.into());
                ui.set_device_url(verification_uri.into());
                ui.set_device_expired(false);
                ui.set_login_error(SharedString::default());
            }
        });
        let mut failures = 0;
        let mut network_gave_up = false;
        // Bound polling to ~10 minutes regardless of interval.
        let max_polls = (600 / start.poll_interval_secs.max(1)).min(200);
        for _ in 0..max_polls {
            std::thread::sleep(Duration::from_secs(start.poll_interval_secs));
            if state.lock().unwrap().device_generation != generation {
                return;
            }
            match client.device_link_poll(&start) {
                Ok(DeviceLinkStatus::Pending) => failures = 0,
                Ok(DeviceLinkStatus::Approved) => {
                    match client.device_link_exchange(&start) {
                        Ok(session) => {
                            // Mode may have changed during exchange:
                            // never overwrite a password session.
                            if state.lock().unwrap().device_generation != generation {
                                return;
                            }
                            save_slot_json("session", &session);
                            state.lock().unwrap().session = Some(session);
                            after_login(state, weak);
                        }
                        Err(e) => {
                            let message = e.arabic();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak.upgrade() {
                                    ui.set_login_error(message.into());
                                    ui.set_device_expired(true);
                                }
                            });
                        }
                    }
                    return;
                }
                Ok(DeviceLinkStatus::Expired) => break,
                Err(e) => {
                    failures += 1;
                    if failures >= 3 {
                        network_gave_up = e == CoreError::Network;
                        break;
                    }
                }
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                if network_gave_up {
                    ui.set_login_error(
                        "تعذّر الاتصال بالخادم. تحقق من الاتصال ثم اطلب رمزًا جديدًا"
                            .into(),
                    );
                }
                ui.set_device_expired(true);
            }
        });
    });
}


// ------------------------------------------------- native text entry
// Slint TextInput never receives IME letters through GameActivity on
// the owner's tablet, so every field opens the native Android
// EditText sheet (TextEntryOverlay.kt) and the result lands here.

fn request_text_edit(ui: &PlayerWindow, field_id: &str) {
    match field_id {
        "email" => bridge::show_text_entry(
            "email",
            "البريد الإلكتروني",
            &ui.get_login_email(),
            "email",
            "name@example.com",
            "التالي",
        ),
        "password" => bridge::show_text_entry(
            "password",
            "كلمة المرور",
            &ui.get_login_password(),
            "password",
            "أدخل كلمة المرور",
            "دخول",
        ),
        "server-url" => bridge::show_text_entry(
            "server-url",
            "رابط الخادم",
            &ui.get_server_url(),
            "url",
            "https://…",
            "تم",
        ),
        "server-key" => bridge::show_text_entry(
            "server-key",
            "المفتاح العام للخادم",
            &ui.get_server_key(),
            "key",
            "اتركه فارغًا للافتراضي",
            "تم",
        ),
        "tmdb-key" => {
            bridge::set_secure_window(true);
            bridge::show_text_entry(
                "tmdb-key",
                "مفتاح TMDB",
                &ui.get_tmdb_input(),
                "key",
                "الصق المفتاح هنا",
                "حفظ والتحقق",
            );
        }
        _ => {}
    }
}

fn apply_text_result(
    ui: &PlayerWindow,
    state: &Shared,
    field_id: &str,
    value: String,
    accepted: bool,
) {
    if !accepted {
        if field_id == "tmdb-key" {
            bridge::set_secure_window(false);
        }
        return;
    }
    match field_id {
        "email" => {
            ui.set_login_email(value.trim().into());
            // Chain straight into the password sheet.
            request_text_edit(ui, "password");
        }
        "password" => {
            ui.set_login_password(value.into());
            let email = ui.get_login_email();
            let password = ui.get_login_password();
            ui.invoke_login_submit(email, password);
        }
        "server-url" => ui.set_server_url(value.trim().into()),
        "server-key" => ui.set_server_key(value.trim().into()),
        "tmdb-key" => {
            bridge::set_secure_window(false);
            ui.set_tmdb_input(value.trim().into());
            let key = ui.get_tmdb_input();
            if key.trim().is_empty() {
                ui.set_tmdb_state(TmdbState::None);
                refresh_settings(ui, state);
            } else {
                ui.invoke_tmdb_save(key);
            }
        }
        _ => {}
    }
}

fn wire_callbacks(ui: &PlayerWindow, state: &Shared) {

    // Native text entry: Slint tap -> Kotlin EditText sheet -> result.
    {
        let weak = ui.as_weak();
        ui.on_text_edit_requested(move |field_id| {
            if let Some(ui) = weak.upgrade() {
                request_text_edit(&ui, &field_id);
            }
        });
        let weak = ui.as_weak();
        let state = state.clone();
        bridge::set_text_result_handler(Box::new(move |field_id, value, accepted| {
            let weak = weak.clone();
            let state = state.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    apply_text_result(&ui, &state, &field_id, value, accepted);
                }
            });
        }));
    }
    // Navigation / back.
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_nav_selected(move |screen| {
            if let Some(ui) = weak.upgrade() {
                set_screen(&ui, &state, screen);
                if screen == Screen::Settings {
                    refresh_settings(&ui, &state);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_back_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_pin_visible() {
                ui.set_pin_visible(false);
                {
                    let mut s = state.lock().unwrap();
                    s.pin_digits.clear();
                    s.pin_error_count = 0;
                    s.auth_generation += 1;
                }
                ui.set_pin_error_count(0);
                bridge::set_secure_window(true); // profiles screen
                return;
            }
            match ui.get_screen() {
                Screen::Title => {
                    let previous = {
                        let mut s = state.lock().unwrap();
                        s.screen_stack.pop();
                        s.screen_stack
                            .iter()
                            .rev()
                            .find(|sc| **sc != Screen::Title)
                            .copied()
                            .unwrap_or(Screen::Home)
                    };
                    ui.set_screen(previous);
                    bridge::set_secure_window(matches!(
                        previous,
                        Screen::Login | Screen::Profiles
                    ));
                }
                Screen::Library | Screen::Settings => {
                    set_screen(&ui, &state, Screen::Home);
                }
                _ => {}
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_bg_fade_finished(move || {
            if let Some(ui) = weak.upgrade() {
                let next = ui.get_bg_next();
                ui.set_bg_current(next);
                ui.set_has_bg_current(true);
                ui.set_bg_next(slint::Image::default());
                ui.set_bg_fade(0.0);
            }
        });
    }

    // Login (email/password).
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_login_submit(move |email, password| {
            let Some(ui) = weak.upgrade() else { return };
            {
                let mut s = state.lock().unwrap();
                if s.restoring || s.login_in_flight {
                    return;
                }
                s.login_in_flight = true;
                s.device_generation += 1;
            }
            if email.trim().is_empty() || password.is_empty() {
                state.lock().unwrap().login_in_flight = false;
                ui.set_login_error("أدخل البريد الإلكتروني وكلمة المرور".into());
                return;
            }
            let Some(config) = ensure_config_from_ui(&ui, &state) else {
                state.lock().unwrap().login_in_flight = false;
                return;
            };
            ui.set_login_busy(true);
            ui.set_login_error(SharedString::default());
            let email = email.to_string();
            let mut password = password.to_string();
            let state = state.clone();
            let weak = ui.as_weak();
            std::thread::spawn(move || {
                let client = NuvioClient::new(config);
                let result = client.sign_in_email(&email, &password);
                // Wipe our copy; the Slint field is cleared on success.
                for b in unsafe { password.as_bytes_mut() } {
                    *b = 0;
                }
                match result {
                    Ok(session) => {
                        let saved = save_slot_json("session", &session);
                        state.lock().unwrap().session = Some(session);
                        if !saved {
                            bridge::stage("session-save-failed");
                        }
                        let weak2 = weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak2.upgrade() {
                                ui.set_login_password(SharedString::default());
                            }
                        });
                        after_login(state, weak);
                    }
                    Err(e) => {
                        state.lock().unwrap().login_in_flight = false;
                        let message = e.arabic();
                        bridge::stage("player-auth-login-failed");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_login_busy(false);
                                ui.set_login_error(message.into());
                            }
                        });
                    }
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_login_mode_changed(move |mode| {
            let Some(ui) = weak.upgrade() else { return };
            if state.lock().unwrap().restoring {
                return;
            }
            match mode {
                LoginMode::DeviceCode => {
                    if ensure_config_from_ui(&ui, &state).is_some() {
                        ui.set_device_code("…".into());
                        ui.set_device_expired(false);
                        start_device_link(state.clone(), ui.as_weak());
                    } else {
                        ui.set_device_expired(true);
                    }
                }
                LoginMode::Password => {
                    state.lock().unwrap().device_generation += 1;
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_refresh_device_code(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_device_code("…".into());
                ui.set_device_expired(false);
                start_device_link(state.clone(), ui.as_weak());
            }
        });
    }

    // Profiles + PIN (server-verified, never stored).
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_profile_selected(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let index: u8 = id.parse().unwrap_or(0);
            let profile = state
                .lock()
                .unwrap()
                .profiles
                .iter()
                .find(|p| p.profile_index == index)
                .cloned();
            let Some(profile) = profile else { return };
            if profile.pin_enabled {
                {
                    let mut s = state.lock().unwrap();
                    s.pin_profile = Some(profile.clone());
                    s.pin_digits.clear();
                    s.pin_error_count = 0;
                    s.pin_busy = false;
                }
                ui.set_pin_profile_name(profile.name.clone().into());
                ui.set_pin_length(4);
                ui.set_pin_entered(0);
                ui.set_pin_error_count(0);
                ui.set_pin_busy(false);
                ui.set_pin_error_text(SharedString::default());
                ui.set_pin_visible(true);
                bridge::set_secure_window(true);
            } else {
                enter_profile(&ui, &state, profile);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_profiles_retry(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_login_busy(true);
                after_login(state.clone(), ui.as_weak());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_profiles_sign_out(move || {
            if let Some(ui) = weak.upgrade() {
                let session = state.lock().unwrap().session.clone();
                let config = state.lock().unwrap().config.clone();
                std::thread::spawn(move || {
                    if let (Some(config), Some(session)) = (config, session) {
                        NuvioClient::new(config).sign_out(&session);
                    }
                });
                force_login(&ui, &state, "");
                ui.set_login_error(SharedString::default());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_pin_digit(move |digit| {
            let Some(ui) = weak.upgrade() else { return };
            let (digits, profile) = {
                let mut s = state.lock().unwrap();
                if s.pin_busy {
                    return;
                }
                if s.pin_digits.len() < 4 {
                    s.pin_digits.push_str(&digit);
                }
                (s.pin_digits.clone(), s.pin_profile.clone())
            };
            ui.set_pin_entered(digits.len() as i32);
            if digits.len() < 4 {
                return;
            }
            let Some(profile) = profile else {
                state.lock().unwrap().pin_digits.clear();
                ui.set_pin_entered(0);
                ui.set_pin_error_text("اختر الملف الشخصي مجددًا".into());
                return;
            };
            let generation = {
                let mut s = state.lock().unwrap();
                s.pin_busy = true;
                s.auth_generation
            };
            ui.set_pin_busy(true);
            let state = state.clone();
            let weak = ui.as_weak();
            std::thread::spawn(move || {
                let result = client_and_session(&state).map(|(client, session)| {
                    client.verify_pin(&session, profile.profile_index, &digits)
                });
                let state2 = state.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    ui.set_pin_busy(false);
                    {
                        let mut s = state2.lock().unwrap();
                        s.pin_busy = false;
                        if s.auth_generation != generation {
                            return; // cancelled/switched meanwhile
                        }
                    }
                    match result {
                        Some(Ok(verify)) if verify.unlocked => {
                            enter_profile(&ui, &state2, profile);
                        }
                        Some(Err(CoreError::SessionInvalid)) => {
                            force_login(
                                &ui,
                                &state2,
                                "انتهت الجلسة. سجّل الدخول مجددًا",
                            );
                        }
                        Some(Err(e)) => {
                            let mut s = state2.lock().unwrap();
                            s.pin_digits.clear();
                            s.pin_error_count += 1;
                            let count = s.pin_error_count;
                            drop(s);
                            ui.set_pin_entered(0);
                            ui.set_pin_error_count(count);
                            ui.set_pin_error_text(e.arabic().into());
                        }
                        Some(Ok(_)) => {
                            let mut s = state2.lock().unwrap();
                            s.pin_digits.clear();
                            s.pin_error_count += 1;
                            let count = s.pin_error_count;
                            drop(s);
                            ui.set_pin_entered(0);
                            ui.set_pin_error_count(count);
                            ui.set_pin_error_text(
                                "رمز PIN غير صحيح، حاول مجددًا".into(),
                            );
                        }
                        None => {
                            state2.lock().unwrap().pin_digits.clear();
                            ui.set_pin_entered(0);
                            ui.set_pin_error_text(
                                "انتهت الجلسة. سجّل الدخول مجددًا".into(),
                            );
                        }
                    }
                });
            });
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_pin_backspace(move || {
            if let Some(ui) = weak.upgrade() {
                let len = {
                    let mut s = state.lock().unwrap();
                    if s.pin_busy {
                        return;
                    }
                    s.pin_digits.pop();
                    s.pin_digits.len()
                };
                ui.set_pin_entered(len as i32);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_pin_cancelled(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_pin_visible(false);
                ui.set_pin_busy(false);
                {
                    let mut s = state.lock().unwrap();
                    s.pin_digits.clear();
                    s.pin_error_count = 0;
                    s.pin_busy = false;
                    s.auth_generation += 1;
                }
                ui.set_pin_error_count(0);
                ui.set_pin_entered(0);
            }
        });
    }

    // Home / library / title.
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_poster_tapped(move |_row, item| {
            if let Some(ui) = weak.upgrade() {
                tap_title(&ui, &state, &item);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_library_poster_tapped(move |item| {
            if let Some(ui) = weak.upgrade() {
                tap_title(&ui, &state, &item);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_open_details(move |item| {
            if let Some(ui) = weak.upgrade() {
                open_title(&ui, &state, &item);
            }
        });
    }
    {
        let state = state.clone();
        ui.on_row_scrolled(move |_row| {
            state.lock().unwrap().last_scroll = Some(Instant::now());
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_home_retry(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_home_state(LoadState::Loading);
                spawn_sync(state.clone(), ui.as_weak());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_library_retry(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_library_state(LoadState::Loading);
                spawn_sync(state.clone(), ui.as_weak());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_title_retry(move || {
            if let Some(ui) = weak.upgrade() {
                if let Some(key) = state.lock().unwrap().title_key.clone() {
                    open_title(&ui, &state, &key);
                }
            }
        });
    }

    // Settings.
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_switch_profile(move || {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    s.auth_generation += 1;
                    s.profile = None;
                    clear_profile_state(&mut s);
                }
                SYNC_GENERATION.fetch_add(1, Ordering::SeqCst);
                clear_content_ui(&ui);
                show_profiles(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_sign_out(move || {
            let Some(ui) = weak.upgrade() else { return };
            let session = state.lock().unwrap().session.clone();
            let config = state.lock().unwrap().config.clone();
            std::thread::spawn(move || {
                if let (Some(config), Some(session)) = (config, session) {
                    NuvioClient::new(config).sign_out(&session);
                }
            });
            force_login(&ui, &state, "");
            ui.set_login_error(SharedString::default());
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_tmdb_save(move |key| {
            let Some(ui) = weak.upgrade() else { return };
            let key = key.trim().to_string();
            if key.is_empty() {
                ui.set_tmdb_state(TmdbState::Invalid);
                return;
            }
            let generation = {
                let mut s = state.lock().unwrap();
                s.tmdb_generation += 1;
                s.tmdb_generation
            };
            ui.set_tmdb_state(TmdbState::Checking);
            ui.set_tmdb_input(SharedString::default());
            let state = state.clone();
            let weak = ui.as_weak();
            std::thread::spawn(move || {
                let secret = Secret::new(key);
                let status = core::tmdb_validate(&secret);
                let (ui_state, stored) = match status {
                    TmdbKeyStatus::Valid => (TmdbState::Valid, true),
                    TmdbKeyStatus::Unreachable => (TmdbState::Unreachable, true),
                    TmdbKeyStatus::Invalid => (TmdbState::Invalid, false),
                };
                if state.lock().unwrap().tmdb_generation != generation {
                    return; // removed/replaced while checking
                }
                if stored {
                    bridge::secure_store_put("tmdb", secret.expose().as_bytes());
                } else {
                    // Invalid key must not leave a previous key stored.
                    bridge::secure_store_delete("tmdb");
                }
                {
                    let mut s = state.lock().unwrap();
                    s.tmdb_status = ui_state;
                    s.tmdb_masked = if stored { secret.masked_hint() } else { String::new() };
                    s.prefs.tmdb_status = match ui_state {
                        TmdbState::Valid => "valid".into(),
                        TmdbState::Invalid => "invalid".into(),
                        _ => "unreachable".into(),
                    };
                }
                save_prefs(&state);
                let state2 = state.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        refresh_settings(&ui, &state2);
                    }
                });
            });
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_tmdb_remove(move || {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    s.tmdb_generation += 1;
                    s.tmdb_status = TmdbState::None;
                    s.tmdb_masked.clear();
                    s.prefs.tmdb_status.clear();
                }
                refresh_settings(&ui, &state);
                let state = state.clone();
                std::thread::spawn(move || {
                    bridge::secure_store_delete("tmdb");
                    save_prefs(&state);
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_tmdb_prompt_open(move || {
            if let Some(ui) = weak.upgrade() {
                set_screen(&ui, &state, Screen::Settings);
                refresh_settings(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_tmdb_prompt_dismiss(move || {
            if let Some(ui) = weak.upgrade() {
                state.lock().unwrap().prefs.tmdb_prompt_dismissed = true;
                save_prefs(&state);
                ui.set_show_tmdb_prompt(false);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_clear_cache(move || {
            let weak = weak.clone();
            let state = state.clone();
            std::thread::spawn(move || {
                images::clear_cache(&artwork_dir());
                {
                    let mut s = state.lock().unwrap();
                    s.posters.clear();
                    s.poster_order.clear();
                    s.cache_label = cache_size_label();
                }
                let state2 = state.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        refresh_settings(&ui, &state2);
                    }
                });
            });
        });
    }
    ui.on_export_log(bridge::export_log);
    ui.on_open_bench(bridge::open_bench);
    ui.on_open_diagnostics(bridge::open_diagnostics);
    // Local-file playback lives in the bench activity (full mpv
    // controls proven in Phase 0a) inside this same APK.
    ui.on_play_local(bridge::open_bench);
}
