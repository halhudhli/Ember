//! Phase 1 player shell wiring: Slint UI <-> core (Nuvio read-only
//! sync, catalogs, TMDB artwork) with all network/decode work on
//! worker threads. Results return via invoke_from_event_loop and are
//! generation-checked so stale responses never paint over new state.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::bridge;
use crate::core::{
    self, Addon, ArtworkSet, CoreError, DeviceLinkStart, DeviceLinkStatus, LibraryItem,
    MetaDetail, MetaPreview, NuvioClient, Profile, ProgressRecord, Secret, ServerConfig,
    SourceClass, StreamSource,
    Session, TmdbKeyStatus,
};
use crate::images::{self, DecodedImage};
use crate::details::{self, RatingSet, TmdbDetails, TmdbTitle};
use crate::{
    CatalogRow, EpisodeItem, LinkItem, LiveShelf, LoadState, LoginMode, PlayerWindow, PosterItem, ProgrammeItem,
    ProfileItem, SourceItem, RowKind, Screen, SeasonGroup, TileItem, TitleMeta, TmdbState,
};

const MAX_ROWS: usize = 32;
/// No per-row item cap (owner directive): full catalog page streams
/// in; rendering stays virtualized so display cost is viewport-bound.
/// Resume poster work 220ms after scrolling stops (mawj value).
const SCROLL_QUIET: Duration = Duration::from_millis(220);
/// Focus backdrop/logo/cycle settle debounce (single load path).
const FOCUS_DEBOUNCE: Duration = Duration::from_millis(80);
/// 240 single-copy posters ≈ <120MB (perf-lab target).
const MAX_POSTERS: usize = 240;
const MAX_LIBRARY_ITEMS: usize = 300;
/// Live channels published to the Slint model per page. A 20k-channel
/// Xtream list must never become a 20k-row model: the window grows
/// by this much per "load more" tap and resets on group/query/
/// playlist change.
const LIVE_PAGE_SIZE: usize = 200;
/// Logo completions repaint the channel model at most this often
/// (or once when the in-flight batch drains).
const LIVE_LOGO_PUBLISH_INTERVAL: Duration = Duration::from_millis(300);
/// Decoded channel logos kept in memory; beyond this a logo is
/// treated as failed for the session instead of resubmitting it on
/// every publish forever.
const MAX_LIVE_LOGOS: usize = 300;
/// Logo jobs submitted per publish (the rest follow in later batches
/// as earlier ones land, so the scheduler is never flooded).
const LIVE_LOGO_BATCH: usize = 60;
/// Group shelves published per page (recents shelf always first)
/// and logo cards per shelf; «عرض الكل» opens the full group list.
const LIVE_SHELF_PAGE: usize = 24;
const LIVE_SHELF_ITEMS: usize = 12;
/// Global search fan-out caps: one slow addon gives up at 8s, the
/// whole search settles by 9s with whatever already arrived.
const SEARCH_CATALOG_TIMEOUT_SECS: u64 = 8;
const SEARCH_DEADLINE: Duration = Duration::from_secs(9);
const MAX_SEARCH_CATALOGS: usize = 24;
const MAX_SEARCH_RESULTS: usize = 300;
const MAX_SEARCH_PER_CATALOG: usize = 100;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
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
    fn from_tmdb(t: &TmdbTitle, library_ids: &[String]) -> Self {
        Title {
            key: format!("{}/{}", t.kind, t.id),
            kind: t.kind.clone(),
            id: t.id.clone(),
            name: t.name.clone(),
            poster: t.poster.clone(),
            background: t.background.clone(),
            logo: None,
            overview: t.overview.clone(),
            year: t.year.clone(),
            rating: t.rating,
            genres: Vec::new(),
            runtime: String::new(),
            in_library: library_ids.iter().any(|id| id == &t.id),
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
            ratings_line: SharedString::default(),
            extra_line: SharedString::default(),
            time_left_line: SharedString::default(),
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

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Prefs {
    profile_index: Option<u8>,
    tmdb_prompt_dismissed: bool,
    tmdb_status: String,
    #[serde(default)]
    reconnect_trial: bool,
    #[serde(default)]
    mdblist_status: String,
    #[serde(default)]
    omdb_status: String,
    #[serde(default = "default_true")]
    live_enabled: bool,
    #[serde(default)]
    health_enabled: bool,
    /// Catch-up archive playback (default on; only ever offered
    /// where the provider declares an archive).
    #[serde(default = "default_true")]
    catchup_enabled: bool,
    /// Saving archive programmes to the device (default on, but
    /// strictly manual: nothing records without a tap).
    #[serde(default = "default_true")]
    recording_enabled: bool,
    /// Channel order: "provider" | "number" | "name".
    #[serde(default)]
    live_sort: String,
    /// Movies/series sections from the same playlist (default on).
    #[serde(default = "default_true")]
    vod_enabled: bool,
    /// Record the live stream while it plays (mpv stream-record).
    /// Default off; strictly manual arming per playback session.
    #[serde(default)]
    live_record_armed: bool,
    #[serde(default)]
    notify_enabled: bool,
    #[serde(default)]
    followed_actors: Vec<i64>,
    #[serde(default)]
    notified: HashMap<String, i64>,
}
fn default_true() -> bool { true }
impl Default for Prefs {
    fn default() -> Self {
        Prefs { profile_index: None, tmdb_prompt_dismissed: false, tmdb_status: String::new(),
            reconnect_trial: false, mdblist_status: String::new(), omdb_status: String::new(),
            live_enabled: true, health_enabled: false, notify_enabled: false,
            catchup_enabled: true, recording_enabled: true, live_sort: String::new(),
            vod_enabled: true, live_record_armed: false,
            followed_actors: Vec::new(), notified: HashMap::new() }
    }
}

/// Per-title personal data, local only (files_dir JSON, atomic):
/// notes, watched-elsewhere, my rating, local save. Never written
/// to Nuvio (write-back stays locked) and never in the cache dir.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct LocalTitleData {
    #[serde(default)]
    note: String,
    #[serde(default)]
    watched_elsewhere: bool,
    #[serde(default)]
    my_rating: i32,
    #[serde(default)]
    saved_local: bool,
    #[serde(default)]
    updated: i64,
}

/// Local playback progress written by the :bench player process
/// (shared files_dir JSON); merged into continue/unfinished rows.
/// No Nuvio write-back: this is the honest local continue path.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct LocalProgress {
    #[serde(default)]
    profile: u8,
    #[serde(default)]
    key: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    poster: Option<String>,
    #[serde(default)]
    background: Option<String>,
    #[serde(default)]
    position_ms: i64,
    #[serde(default)]
    duration_ms: i64,
    #[serde(default)]
    updated: i64,
    #[serde(default)]
    finished: bool,
    #[serde(default)]
    episode_label: String,
}

#[derive(Clone, PartialEq)]
struct NavEntry {
    screen: Screen,
    /// Title key / "actor:9" / "company:7" for back restoration.
    key: String,
}

/// One recently played channel (persisted plain: ids + name only,
/// never a stream URL).
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct RecentChannel {
    playlist_id: String,
    channel_id: String,
    name: String,
}

/// Filtered live-channel indices cached across publishes. The key
/// is everything the filter depends on; `fav_version` is folded to
/// 0 when favourites-only is off so starring a channel does not
/// invalidate a plain group/query listing.
struct LiveFilterCache {
    playlist_gen: u64,
    group: String,
    query: String,
    favorites_only: bool,
    archive_only: bool,
    fav_version: u64,
    sort: String,
    indices: Vec<usize>,
}

/// One fetched VOD section kept for the current playlist.
struct VodCache {
    playlist_id: String,
    groups: Vec<crate::iptv::Group>,
    items: Vec<crate::iptv::VodItem>,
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
    /// Storage keys ("key" or "key#wide") whose poster arrived and
    /// still needs its single card updated in the persistent model.
    dirty_posters: VecDeque<String>,
    focus_generation: u64,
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
    /// LRU stamps: key -> sequence (HashMap, no linear retain).
    poster_order: HashMap<String, u64>,
    poster_seq: u64,
    cache_label: String,
    tmdb_status: TmdbState,
    tmdb_masked: String,
    mdblist_status: TmdbState,
    mdblist_masked: String,
    omdb_status: TmdbState,
    omdb_masked: String,
    prefs: Prefs,
    sync_status: String,
    offline: bool,
    screen_stack: Vec<NavEntry>,
    title_key: Option<String>,
    title_detail: Option<MetaDetail>,
    /// Bumped on every open_title; every partial publish (meta,
    /// details, ratings, seasons, images) checks it first.
    title_generation: u64,
    title_details: Option<TmdbDetails>,
    title_ratings: RatingSet,
    title_collection: Vec<Title>,
    title_seasons_data: Vec<SeasonData>,
    /// Title-page image memory (cast/company/media/provider/still),
    /// separate from home posters, cleared on title/profile switch.
    title_images: HashMap<String, DecodedImage>,
    title_images_dirty: bool,
    title_media: Vec<(String, String, String)>, // (full, caption, thumb)
    title_local_map: HashMap<String, LocalTitleData>,
    details_note: String,
    season_ratings_spawned_gen: u64,
    detail_generation: u64,
    detail_key: String,
    detail_title: String,
    detail_subtitle: String,
    detail_overview: String,
    detail_image_url: Option<String>,
    detail_link_url: String,
    detail_items: Vec<Title>,
    detail_state: LoadState,
    viewer_items: Vec<(String, String)>,
    viewer_index: usize,
    watched: Vec<core::WatchedItem>,
    local_progress: Vec<LocalProgress>,
    extra_rows: Vec<(String, String, RowKind, Vec<Title>)>,
    catalog_rows_cache: Vec<(String, String, Vec<Title>)>,
    because_generation: u64,
    sources: Vec<StreamSource>,
    sources_for: String,
    sources_generation: u64,
    sources_diag: String,
    /// Batch C panel filter: addon tab ("all" or addon name) and
    /// class ("all"|"debrid"|"cloud"|"p2p"); classes never mix.
    source_tab: String,
    source_class: String,
    /// Per-addon failures for the panel note (Arabic reason tags).
    sources_errors: Vec<String>,
    /// Mood compass selection ("tonight"|"calm"|…).
    mood_selected: String,
    /// Epoch ms of the last source tap; 0 = not opening. Drives the
    /// opening overlay + tap→first-frame perf counter.
    opening_since_ms: u64,
    tmdb_id_cache: HashMap<String, (String, i64)>,
    /// Play-best pressed while sources still loading: play the
    /// first excellent debrid source the moment it lands.
    autoplay_armed: bool,
    // Phase 4
    playlists: Vec<crate::phase4::PlaylistConfig>,
    live_current: String,
    live_playlist: Option<crate::iptv::Playlist>,
    live_guide: crate::phase4::EpgGuide,
    live_group: String,
    live_query: String,
    live_favorites: crate::iptv::Favorites,
    live_favorites_only: bool,
    /// Archive-only filter (channels declaring catch-up).
    live_archive_only: bool,
    live_state: LoadState,
    live_note: String,
    live_generation: u64,
    live_loaded: bool,
    /// Bumped whenever `live_playlist` is replaced (fetch landed,
    /// snapshot installed, playlist removed). Keys the filter and
    /// now/next label caches so a same-generation replacement can
    /// never serve stale rows.
    live_playlist_gen: u64,
    /// True while the shown channels come from the on-disk snapshot
    /// and the background fetch has not landed yet: rows render and
    /// Xtream taps resolve from the stream id, but M3U/Stalker taps
    /// and health checks wait for real URLs/cmds.
    live_snapshot_only: bool,
    /// Channel window size published to the model (pagination).
    live_limit: usize,
    /// Group shelves published so far (shelves mode pagination).
    live_shelf_limit: usize,
    /// Shelf buckets per playlist generation: (shelf id, title,
    /// first channel indices) + channel-id index for recents, so
    /// logo-batch republishes never rescan 20k channels.
    live_shelf_cache: Option<(
        u64,
        Vec<(String, String, Vec<usize>)>,
        HashMap<String, usize>,
    )>,
    /// Bumped on every favourite toggle; part of the filter-cache
    /// key only while favourites-only filtering is on.
    live_fav_version: u64,
    /// Cached filtered channel indices (into `live_playlist.channels`)
    /// so logo-batch republishes never re-filter 20k channels.
    live_filter_cache: Option<LiveFilterCache>,
    /// Now/next labels for the published window only, keyed by
    /// channel id, invalidated per playlist generation + minute.
    live_label_gen: u64,
    live_label_minute: i64,
    live_labels: HashMap<String, String>,
    /// Decoded logos keyed by `playlist_id\u{1}channel_id` (channel
    /// ids collide across providers).
    live_logos: HashMap<String, DecodedImage>,
    /// Insertion order of `live_logos` for LRU eviction: a full
    /// cache evicts the oldest logo instead of refusing new ones
    /// for the rest of the session.
    live_logo_order: VecDeque<String>,
    /// Logo keys queued/loading right now — never submitted twice.
    live_logo_inflight: HashSet<String>,
    /// Logo keys that failed (or overflowed the cache) this session
    /// — never resubmitted on later publishes.
    live_logo_failed: HashSet<String>,
    /// A logo landed since the last publish and wants a repaint.
    live_logo_dirty: bool,
    /// The published window still has logos beyond the per-publish
    /// batch cap; submit the next batch when in-flight drains
    /// (even if every logo so far failed, so nothing stalls).
    live_logo_more_pending: bool,
    /// A delayed logo repaint timer is already running.
    live_logo_publish_scheduled: bool,
    live_logo_last_publish: Option<Instant>,
    live_account_line: String,
    live_panel_offset_secs: i64,
    live_recents: Vec<RecentChannel>,
    live_recordings: Vec<crate::phase4::RecordingMeta>,
    guide_open: bool,
    guide_channel_id: String,
    guide_channel_name: String,
    guide_programmes: Vec<crate::iptv::EpgProgram>,
    guide_state: LoadState,
    guide_note: String,
    guide_detail: String,
    guide_generation: u64,
    recording_note: String,
    recording_busy: bool,
    recording_cancel: Arc<AtomicBool>,
    // Transfer (0.5.4): sections, VOD, options, mapping.
    live_section: String,
    live_stage_line: String,
    live_guide_names: HashMap<String, String>,
    live_catchup_channel: String,
    live_options_open: bool,
    guide_mapping_open: bool,
    vod_movies: Option<VodCache>,
    vod_series: Option<VodCache>,
    vod_state: LoadState,
    vod_note: String,
    vod_group: String,
    vod_limit: usize,
    vod_generation_movie: u64,
    vod_generation_series: u64,
    vod_filter_key: String,
    vod_filter_indices: Vec<usize>,
    vod_detail_open: bool,
    vod_detail_item: Option<crate::iptv::VodItem>,
    vod_detail_episodes: Vec<crate::iptv::Episode>,
    vod_detail_state: LoadState,
    vod_detail_note: String,
    vod_detail_generation: u64,
    pending_playlist_kind: String,
    pending_playlist_url: String,
    pending_playlist_user: String,
    // Global search (addon search catalogs, streamed per addon).
    search_query: String,
    search_results: Vec<Title>,
    search_state: LoadState,
    search_note: String,
    /// Bumped on every query/clear/profile switch: stale addon
    /// replies must never paint over a newer search.
    search_generation: u64,
    upcoming_items: Vec<crate::upcoming::CountdownItem>,
    upcoming_anime: Vec<crate::upcoming::AnilistTitle>,
    upcoming_state: LoadState,
    upcoming_note: String,
    upcoming_generation: u64,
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
            dirty_posters: VecDeque::new(),
            focus_generation: 0,
            pin_profile: None,
            pin_digits: String::new(),
            pin_error_count: 0,
            pin_busy: false,
            device_generation: 0,
            auth_generation: 0,
            tmdb_generation: 0,
            restoring: true,
            login_in_flight: false,
            poster_order: HashMap::new(),
            poster_seq: 0,
            cache_label: "فارغة".into(),
            tmdb_status: TmdbState::None,
            tmdb_masked: String::new(),
            mdblist_status: TmdbState::None,
            mdblist_masked: String::new(),
            omdb_status: TmdbState::None,
            omdb_masked: String::new(),
            prefs: Prefs::default(),
            sync_status: "لم تتم المزامنة بعد".into(),
            offline: false,
            screen_stack: vec![NavEntry { screen: Screen::Login, key: String::new() }],
            title_key: None,
            title_detail: None,
            title_generation: 0,
            title_details: None,
            title_ratings: RatingSet::default(),
            title_collection: Vec::new(),
            title_seasons_data: Vec::new(),
            title_images: HashMap::new(),
            title_images_dirty: false,
            title_media: Vec::new(),
            title_local_map: HashMap::new(),
            details_note: String::new(),
            season_ratings_spawned_gen: 0,
            detail_generation: 0,
            detail_key: String::new(),
            detail_title: String::new(),
            detail_subtitle: String::new(),
            detail_overview: String::new(),
            detail_image_url: None,
            detail_link_url: String::new(),
            detail_items: Vec::new(),
            detail_state: LoadState::Loading,
            viewer_items: Vec::new(),
            viewer_index: 0,
            watched: Vec::new(),
            local_progress: Vec::new(),
            extra_rows: Vec::new(),
            catalog_rows_cache: Vec::new(),
            because_generation: 0,
            sources: Vec::new(),
            sources_for: String::new(),
            sources_generation: 0,
            sources_diag: String::new(),
            source_tab: "all".into(),
            source_class: "debrid".into(),
            sources_errors: Vec::new(),
            mood_selected: "tonight".into(),
            opening_since_ms: 0,
            tmdb_id_cache: HashMap::new(),
            autoplay_armed: false,
            playlists: Vec::new(), live_current: String::new(), live_playlist: None,
            live_guide: HashMap::new(), live_group: String::new(), live_query: String::new(),
            live_favorites: crate::iptv::Favorites::default(), live_favorites_only: false,
            live_archive_only: false,
            live_state: LoadState::Empty, live_note: String::new(), live_generation: 0,
            live_loaded: false, live_playlist_gen: 0, live_snapshot_only: false,
            live_limit: LIVE_PAGE_SIZE, live_shelf_limit: LIVE_SHELF_PAGE,
            live_shelf_cache: None, live_fav_version: 0, live_filter_cache: None,
            live_label_gen: 0, live_label_minute: 0, live_labels: HashMap::new(),
            live_logos: HashMap::new(), live_logo_order: VecDeque::new(),
            live_logo_inflight: HashSet::new(),
            live_logo_failed: HashSet::new(), live_logo_dirty: false,
            live_logo_more_pending: false,
            live_logo_publish_scheduled: false, live_logo_last_publish: None,
            live_account_line: String::new(), live_panel_offset_secs: 0,
            live_recents: Vec::new(), live_recordings: Vec::new(),
            guide_open: false, guide_channel_id: String::new(), guide_channel_name: String::new(),
            guide_programmes: Vec::new(), guide_state: LoadState::Empty,
            guide_note: String::new(), guide_detail: String::new(), guide_generation: 0,
            recording_note: String::new(), recording_busy: false,
            recording_cancel: Arc::new(AtomicBool::new(false)),
            live_section: "live".into(), live_stage_line: String::new(),
            live_guide_names: HashMap::new(), live_catchup_channel: String::new(),
            live_options_open: false, guide_mapping_open: false,
            vod_movies: None, vod_series: None, vod_state: LoadState::Empty,
            vod_note: String::new(), vod_group: String::new(),
            vod_limit: LIVE_PAGE_SIZE, vod_generation_movie: 0, vod_generation_series: 0,
            vod_filter_key: String::new(), vod_filter_indices: Vec::new(),
            vod_detail_open: false, vod_detail_item: None,
            vod_detail_episodes: Vec::new(), vod_detail_state: LoadState::Ready,
            vod_detail_note: String::new(), vod_detail_generation: 0,
            pending_playlist_kind: String::new(), pending_playlist_url: String::new(),
            pending_playlist_user: String::new(),
            search_query: String::new(), search_results: Vec::new(),
            search_state: LoadState::Empty, search_note: String::new(),
            search_generation: 0,
            upcoming_items: Vec::new(), upcoming_anime: Vec::new(),
            upcoming_state: LoadState::Empty, upcoming_note: String::new(), upcoming_generation: 0,
        }
    }
}

type Shared = Arc<Mutex<AppState>>;
static SYNC_GENERATION: AtomicU64 = AtomicU64::new(1);
/// URLs currently queued/loading across incremental poster spawns,
/// so streaming rows never double-download the same poster.
static SYNC_STARTED: Mutex<Option<Instant>> = Mutex::new(None);
static FIRST_POSTER_MS: AtomicU64 = AtomicU64::new(0);
static FIRST_ROW_MS: AtomicU64 = AtomicU64::new(0);
static CATALOG_DONE_MS: AtomicU64 = AtomicU64::new(0);
static SOURCE_FIRST_MS: AtomicU64 = AtomicU64::new(0);
/// Last source-tap → first-frame (file-loaded) ms, batch C.
static FIRST_FRAME_TAP_MS: AtomicU64 = AtomicU64::new(0);
fn mark_timing(cell: &AtomicU64, label: &str) {
    if cell.load(Ordering::SeqCst) == 0 {
        if let Some(t0) = *SYNC_STARTED.lock().unwrap_or_else(|e| e.into_inner()) {
            let ms = t0.elapsed().as_millis() as u64;
            if cell.compare_exchange(0, ms, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                bridge::stage(&format!("{label}-ms-{ms}"));
            }
        }
    }
}

/// Last scroll time as perf-clock ms. Atomic, outside AppState:
/// the rendering notifier reads it every frame and must never
/// lock state that poster workers hold (Claude batch B).
static LAST_SCROLL_MS: AtomicU64 = AtomicU64::new(0);
/// Row index nearest the viewport (poster scheduler priority).
static VISIBLE_ROW: AtomicU64 = AtomicU64::new(0);
/// Posters arrived this sync (first-screen 90% perf mark).
static POSTERS_ARRIVED: AtomicU64 = AtomicU64::new(0);

fn scrolling_recently(window: Duration) -> bool {
    let last = LAST_SCROLL_MS.load(Ordering::SeqCst);
    last > 0 && crate::perf::elapsed_ms().saturating_sub(last) < window.as_millis() as u64
}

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
    s.dirty_posters.clear();
    s.focus_generation += 1;
    s.title_key = None;
    s.title_detail = None;
    s.title_generation += 1;
    s.title_details = None;
    s.title_ratings = RatingSet::default();
    s.title_collection.clear();
    s.title_seasons_data.clear();
    s.title_images.clear();
    s.title_media.clear();
    s.title_local_map.clear();
    s.details_note.clear();
    s.detail_generation += 1;
    s.detail_items.clear();
    s.viewer_items.clear();
    s.watched.clear();
    s.local_progress.clear();
    s.extra_rows.clear();
    s.catalog_rows_cache.clear();
    s.pin_profile = None;
    s.pin_digits.clear();
    s.pin_error_count = 0;
    s.pin_busy = false;
    s.offline = false;
    s.autoplay_armed = false;
    s.search_query.clear();
    s.search_results.clear();
    s.search_state = LoadState::Empty;
    s.search_note.clear();
    s.search_generation += 1;
    s.upcoming_items.clear();
    s.upcoming_anime.clear();
    s.upcoming_generation += 1;
    s.sync_status = "لم تتم المزامنة بعد".into();
}

fn clear_content_ui(ui: &PlayerWindow) {
    reset_ui_models();
    ui.set_home_rows(ModelRc::new(VecModel::from(Vec::<CatalogRow>::new())));
    ui.set_library_items(ModelRc::new(VecModel::from(Vec::<PosterItem>::new())));
    ui.set_search_items(ModelRc::new(VecModel::from(Vec::<PosterItem>::new())));
    ui.set_search_query(SharedString::default());
    ui.set_search_note(SharedString::default());
    ui.set_search_state(LoadState::Empty);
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
    set_screen_key(ui, state, screen, "");
}

/// Push a nav entry (title/actor/company/viewer carry their key so
/// back restores the exact previous page, even title -> title).
fn set_screen_key(ui: &PlayerWindow, state: &Shared, screen: Screen, key: &str) {
    {
        let mut s = state.lock().unwrap();
        let entry = NavEntry { screen, key: key.to_string() };
        if s.screen_stack.last() != Some(&entry) {
            s.screen_stack.push(entry);
        }
        if s.screen_stack.len() > 24 {
            s.screen_stack.remove(0);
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
    /// of copying ~0.5MB per poster on every model refresh. LRU
    /// eviction (never clear-all, which re-decoded visible posters).
    static IMAGE_CACHE: std::cell::RefCell<(
        HashMap<String, slint::Image>,
        VecDeque<String>,
    )> = std::cell::RefCell::new((HashMap::new(), VecDeque::new()));
}

fn cached_slint_image(key: &str, img: &DecodedImage) -> slint::Image {
    // Sample checksum guards against a changed poster under same key.
    let sample: u64 = img.rgba_bytes().iter().step_by(4099).map(|&b| b as u64).sum();
    let cache_key = format!("{key}:{}x{}:{sample}", img.width, img.height);
    IMAGE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let (map, order) = &mut *cache;
        if let Some(hit) = map.get(&cache_key) {
            let hit = hit.clone();
            lru_touch(order, &cache_key);
            return hit;
        }
        while map.len() >= 512 {
            match order.pop_front() {
                Some(old) => {
                    map.remove(&old);
                }
                None => break,
            }
        }
        let image = img.to_slint();
        map.insert(cache_key.clone(), image.clone());
        order.push_back(cache_key);
        image
    })
}

fn clear_image_cache() {
    IMAGE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.0.clear();
        cache.1.clear();
    });
}

/// Move `key` to the most-recently-used end of an LRU order list.
fn lru_touch(order: &mut VecDeque<String>, key: &str) {
    if let Some(pos) = order.iter().position(|k| k == key) {
        order.remove(pos);
    }
    order.push_back(key.to_string());
}

/// Stamp a poster key as most-recently used (O(1)).
fn poster_touch(s: &mut AppState, key: &str) {
    s.poster_seq += 1;
    let seq = s.poster_seq;
    s.poster_order.insert(key.to_string(), seq);
}

/// Oldest evictable key by LRU stamp, skipping protected keys.
fn lru_victim(
    order: &HashMap<String, u64>,
    protected: &HashSet<String>,
) -> Option<String> {
    order
        .iter()
        .filter(|(k, _)| !protected.contains(*k))
        .min_by_key(|(_, seq)| **seq)
        .map(|(k, _)| k.clone())
}

fn poster_storage_key(title_key: &str, wide: bool) -> String {
    if wide {
        format!("{title_key}#wide")
    } else {
        title_key.to_string()
    }
}

fn poster_for<'a>(s: &'a AppState, title: &Title, wide: bool) -> Option<&'a DecodedImage> {
    s.posters.get(&poster_storage_key(&title.key, wide))
}

/// Keys that must survive poster-cache eviction: the focused title
/// and the first screenful of every row / the library.
fn protected_poster_keys(s: &AppState) -> HashSet<String> {
    let mut protected = HashSet::new();
    if let Some(focused) = &s.focused_key {
        protected.insert(focused.clone());
        protected.insert(poster_storage_key(focused, true));
    }
    for (_, _, kind, items) in &s.rows {
        let wide = *kind == RowKind::ContinueWatching;
        for t in items.iter().take(8) {
            protected.insert(poster_storage_key(&t.key, wide));
        }
    }
    for t in s.library_titles.iter().take(24) {
        protected.insert(t.key.clone());
    }
    for t in s.search_results.iter().take(24) {
        protected.insert(t.key.clone());
    }
    protected
}

// ------------------------------------------------ persistent models
// mawj keeps stable keys + lazy lists so scroll position and card
// identity survive data arrival. Equivalent here: the home/library
// VecModels are created once per structure (row/item id signature)
// and poster arrivals update single rows via set_row_data — the
// model is never rebuilt and Flickable content-x/y never reset
// while posters load.

#[derive(Default)]
struct UiModels {
    home: Option<Rc<VecModel<CatalogRow>>>,
    row_items: Vec<Rc<VecModel<PosterItem>>>,
    home_signature: Vec<(String, String, RowKind, Vec<String>)>,
    library: Option<Rc<VecModel<PosterItem>>>,
    library_signature: Vec<String>,
    search: Option<Rc<VecModel<PosterItem>>>,
    search_signature: Vec<String>,
}

thread_local! {
    static UI_MODELS: std::cell::RefCell<UiModels> =
        std::cell::RefCell::new(UiModels::default());
}

fn reset_ui_models() {
    UI_MODELS.with(|m| *m.borrow_mut() = UiModels::default());
}

fn poster_item_changed(a: &PosterItem, b: &PosterItem) -> bool {
    a.id != b.id
        || a.title != b.title
        || a.has_poster != b.has_poster
        || a.in_library != b.in_library
        || a.progress != b.progress
        || a.progress_label != b.progress_label
        || a.year != b.year
        || a.rating != b.rating
}

/// Mood compass (batch C): genre keywords per mood, matched against
/// the existing catalog/library genres (English or Arabic as synced).
fn mood_keywords(mood: &str) -> &'static [&'static str] {
    match mood {
        "calm" => &["drama", "romance", "دراما", "رومانسي"],
        "thrilling" => &["thriller", "mystery", "crime", "إثارة", "غموض", "جريمة"],
        "funny" => &["comedy", "كوميديا"],
        "family" => &["family", "animation", "عائلي", "رسوم", "أنيميشن"],
        "moving" => &["romance", "drama", "رومانسي", "دراما"],
        "adventure" => &["action", "adventure", "sci-fi", "science fiction", "أكشن", "مغامرة", "خيال علمي"],
        _ => &[],
    }
}

fn mood_label(mood: &str) -> &'static str {
    match mood {
        "calm" => "هادئ",
        "thrilling" => "مشوّق",
        "funny" => "يضحك",
        "family" => "عائلي",
        "moving" => "مؤثر",
        "adventure" => "مغامرة",
        _ => "الليلة",
    }
}

/// Tonight pick: highest-rated match for the mood (library first),
/// rotating nightly among the top matches so it is stable all
/// evening and changes tomorrow. No match -> honest fallback note.
fn publish_mood(ui: &PlayerWindow, state: &Shared) {
    let (selected, pick, reason) = {
        let s = state.lock().unwrap();
        let selected = s.mood_selected.clone();
        let keywords = mood_keywords(&selected);
        let mut seen: HashSet<String> = HashSet::new();
        let mut all: Vec<Title> = Vec::new();
        for t in s
            .library_titles
            .iter()
            .chain(s.rows.iter().flat_map(|(_, _, _, items)| items.iter()))
        {
            if seen.insert(t.key.clone()) {
                all.push(t.clone());
            }
        }
        let matches = |t: &Title| {
            keywords.is_empty()
                || t.genres.iter().any(|g| {
                    let g = g.to_lowercase();
                    keywords.iter().any(|k| g.contains(k))
                })
        };
        let mut pool: Vec<Title> = all.iter().filter(|t| matches(t)).cloned().collect();
        let fell_back = pool.is_empty() && !all.is_empty();
        if fell_back {
            pool = all.clone();
        }
        pool.sort_by(|a, b| {
            b.in_library
                .cmp(&a.in_library)
                .then(
                    b.rating
                        .unwrap_or(0.0)
                        .partial_cmp(&a.rating.unwrap_or(0.0))
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
                .then(a.name.cmp(&b.name))
        });
        // Rotate within the top 5 by day, stable for the evening.
        let pick = if pool.is_empty() {
            None
        } else {
            let top = pool.len().min(5);
            let day = (epoch_ms() / 86_400_000) as usize;
            Some(pool[day % top].clone())
        };
        let reason = pick.as_ref().map(|t| {
            let mut parts: Vec<String> = Vec::new();
            if fell_back {
                parts.push("لا عمل مطابق للمزاج في الكتالوج الحالي — يُعرض الأعلى تقييمًا".into());
            } else if selected != "tonight" {
                parts.push(format!("مزاج {}", mood_label(&selected)));
            }
            if t.in_library {
                parts.push("من المكتبة".into());
            }
            if let Some(r) = t.rating {
                parts.push(format!("تقييم {r:.1}"));
            }
            if !t.genres.is_empty() {
                parts.push(t.genres.join(" • "));
            }
            parts.join(" • ")
        });
        let pick = pick.map(|t| {
            let item = t.to_poster(poster_for(&s, &t, false), false);
            item
        });
        (selected, pick, reason.unwrap_or_default())
    };
    ui.set_mood_selected(selected.into());
    ui.set_has_tonight(pick.is_some());
    if let Some(item) = pick {
        ui.set_tonight_item(item);
    }
    ui.set_tonight_reason(reason.into());
}

fn refresh_home_models(ui: &PlayerWindow, state: &Shared) {
    // Snapshot under lock; model writes happen after (UI thread).
    let (rows_snapshot, library_items, library_state, home_state, offline) = {
        let mut s = state.lock().unwrap();
        // This snapshot already includes every arrived poster.
        s.dirty_posters.clear();
        let rows: Vec<(String, String, RowKind, Vec<PosterItem>)> = s
            .rows
            .iter()
            .map(|(id, title, kind, items)| {
                let wide = *kind == RowKind::ContinueWatching;
                (
                    id.clone(),
                    title.clone(),
                    *kind,
                    items
                        .iter()
                        .map(|t| t.to_poster(poster_for(&s, t, wide), wide))
                        .collect(),
                )
            })
            .collect();
        let library_items: Vec<PosterItem> = s
            .library_titles
            .iter()
            .map(|t| t.to_poster(poster_for(&s, t, false), false))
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
        (rows, library_items, library_state, home_state, s.offline)
    };

    let home_signature: Vec<(String, String, RowKind, Vec<String>)> =
        rows_snapshot
            .iter()
            .map(|(id, title, kind, items)| {
                (
                    id.clone(),
                    title.clone(),
                    *kind,
                    items.iter().map(|i| i.id.to_string()).collect(),
                )
            })
            .collect();
    let library_signature: Vec<String> =
        library_items.iter().map(|i| i.id.to_string()).collect();

    UI_MODELS.with(|models| {
        let mut models = models.borrow_mut();
        if models.home.is_some() && models.home_signature == home_signature {
            // Same structure: update only changed cards in place.
            for (row_idx, (_, _, _, items)) in rows_snapshot.iter().enumerate() {
                if let Some(model) = models.row_items.get(row_idx) {
                    for (idx, item) in items.iter().enumerate() {
                        let changed = model
                            .row_data(idx)
                            .map(|old| poster_item_changed(&old, item))
                            .unwrap_or(true);
                        if changed {
                            model.set_row_data(idx, item.clone());
                        }
                    }
                }
            }
        } else {
            let mut row_items = Vec::new();
            let rows: Vec<CatalogRow> = rows_snapshot
                .into_iter()
                .map(|(id, title, kind, items)| {
                    let model = Rc::new(VecModel::from(items));
                    row_items.push(model.clone());
                    CatalogRow {
                        id: id.into(),
                        title: title.into(),
                        kind,
                        items: ModelRc::from(model),
                    }
                })
                .collect();
            let home = Rc::new(VecModel::from(rows));
            ui.set_home_rows(ModelRc::from(home.clone()));
            models.home = Some(home);
            models.row_items = row_items;
            models.home_signature = home_signature;
        }

        if models.library.is_some()
            && models.library_signature == library_signature
        {
            if let Some(model) = &models.library {
                for (idx, item) in library_items.iter().enumerate() {
                    let changed = model
                        .row_data(idx)
                        .map(|old| poster_item_changed(&old, item))
                        .unwrap_or(true);
                    if changed {
                        model.set_row_data(idx, item.clone());
                    }
                }
            }
        } else {
            let library = Rc::new(VecModel::from(library_items));
            ui.set_library_items(ModelRc::from(library.clone()));
            models.library = Some(library);
            models.library_signature = library_signature;
        }
    });
    ui.set_library_state(library_state);
    ui.set_home_state(home_state);
    ui.set_offline(offline);
    publish_mood(ui, state);
    refresh_settings(ui, state);
}

/// Apply up to `budget` arrived posters to their single cards.
/// Returns how many remain queued (deferred to the next tick so a
/// burst of arrivals never janks a frame).
fn apply_dirty_posters(state: &Shared, budget: usize) -> usize {
    let keys: Vec<String> = {
        let mut s = state.lock().unwrap();
        let n = budget.min(s.dirty_posters.len());
        let taken: Vec<String> = s.dirty_posters.drain(..n).collect();
        for key in &taken {
            poster_touch(&mut s, key);
        }
        taken
    };
    if keys.is_empty() {
        return 0;
    }
    // Resolve each key to (row, index, item) / (library index, item).
    let mut row_updates: Vec<(usize, usize, PosterItem)> = Vec::new();
    let mut library_updates: Vec<(usize, PosterItem)> = Vec::new();
    let mut search_updates: Vec<(usize, PosterItem)> = Vec::new();
    {
        let s = state.lock().unwrap();
        for storage_key in &keys {
            let wide = storage_key.ends_with("#wide");
            let title_key = storage_key.strip_suffix("#wide").unwrap_or(storage_key);
            for (row_idx, (_, _, kind, items)) in s.rows.iter().enumerate() {
                let row_wide = *kind == RowKind::ContinueWatching;
                if row_wide != wide {
                    continue;
                }
                if let Some(idx) = items.iter().position(|t| t.key == title_key) {
                    row_updates.push((
                        row_idx,
                        idx,
                        items[idx].to_poster(poster_for(&s, &items[idx], wide), wide),
                    ));
                }
            }
            if !wide {
                if let Some(idx) =
                    s.library_titles.iter().position(|t| t.key == title_key)
                {
                    library_updates.push((
                        idx,
                        s.library_titles[idx].to_poster(
                            poster_for(&s, &s.library_titles[idx], false),
                            false,
                        ),
                    ));
                }
                if let Some(idx) =
                    s.search_results.iter().position(|t| t.key == title_key)
                {
                    search_updates.push((
                        idx,
                        s.search_results[idx].to_poster(
                            poster_for(&s, &s.search_results[idx], false),
                            false,
                        ),
                    ));
                }
            }
        }
    }
    UI_MODELS.with(|models| {
        let models = models.borrow();
        for (row_idx, idx, item) in row_updates {
            if let Some(model) = models.row_items.get(row_idx) {
                model.set_row_data(idx, item);
            }
        }
        if let Some(model) = &models.library {
            for (idx, item) in library_updates {
                model.set_row_data(idx, item);
            }
        }
        if let Some(model) = &models.search {
            for (idx, item) in search_updates {
                model.set_row_data(idx, item);
            }
        }
    });
    state.lock().unwrap().dirty_posters.len()
}

/// Perf-lab report (Claude diagnosis): timeline, counters and
/// targets, shareable as text from Settings. No URLs/secrets:
/// addon display names + timings only.
fn perf_report(state: &Shared) -> String {
    let (sources_diag, poster_bytes, poster_count, sync_status) = {
        let s = state.lock().unwrap();
        (
            s.sources_diag.clone(),
            s.posters.values().map(|i| i.byte_len()).sum::<usize>(),
            s.posters.len(),
            s.sync_status.clone(),
        )
    };
    let (decode_p50, decode_p95) = images::decode_percentiles();
    let playback = bridge::files_dir_path()
        .and_then(|d| std::fs::read_to_string(d.join("perf-playback.txt")).ok())
        .unwrap_or_else(|| "لا تشغيل بعد".into());
    let mut out = String::from("EMBER — مختبر الأداء\n");
    out.push_str(&format!("الإصدار: {}\n", core::VERSION));
    out.push_str(&format!("المزامنة: {sync_status}\n\nالخط الزمني (من فتح التطبيق):\n"));
    for line in crate::perf::timeline_lines() {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(&format!(
        "\nأول صف {}ms • أول بوستر {}ms • كتالوجات {}ms • أول مصدر {}ms\n",
        FIRST_ROW_MS.load(Ordering::SeqCst),
        FIRST_POSTER_MS.load(Ordering::SeqCst),
        CATALOG_DONE_MS.load(Ordering::SeqCst),
        SOURCE_FIRST_MS.load(Ordering::SeqCst),
    ));
    out.push_str(&format!("{}\n", images::stats_line()));
    out.push_str(&format!("{}\n", crate::poster_sched::stats_line()));
    out.push_str(&format!(
        "ذروة طلبات HTTP المتزامنة: {} • فك البوستر p50 {}ms p95 {}ms\n",
        crate::perf::HTTP_PEAK.load(Ordering::SeqCst),
        decode_p50,
        decode_p95,
    ));
    out.push_str(&format!(
        "أطول انتظار لقفل الحالة: {}ms • ذاكرة البوسترات: {}MB ({} بوستر)\n",
        crate::perf::LOCK_WAIT_MAX_MS.load(Ordering::SeqCst),
        poster_bytes / (1024 * 1024),
        poster_count,
    ));
    out.push_str(&format!("{}\n", frame_stats_line()));
    if !sources_diag.is_empty() {
        out.push_str(&format!("{sources_diag}\n"));
    }
    out.push_str(&format!("التشغيل (loadfile ← أول إطار): {}\n", playback.trim()));
    out.push_str(&format!(
        "ضغط المصدر ← أول إطار: {}ms\n",
        FIRST_FRAME_TAP_MS.load(Ordering::SeqCst)
    ));
    out.push_str(
        "\nالأهداف: أول صف دافئ <400ms • بارد <2.5s • 90% بوسترات الشاشة الأولى دافئ <800ms • إطار تمرير p95 <8.3ms • أول مصدر <3s • ضغط المصدر ← أول إطار <2.5s • ذاكرة بوسترات <120MB\n",
    );
    out.push_str("البروتوكول: إيقاف قسري ثم فتح ×3 (بارد)، خروج للرئيسية وفتح ×3 (دافئ)، تمرير للآخر ×2، فتح نفس 3 أعمال وتشغيل أول مصدر، ثم مشاركة التقرير.\n");
    out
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
    ui.set_mdblist_state(s.mdblist_status);
    ui.set_mdblist_masked(s.mdblist_masked.clone().into());
    ui.set_omdb_state(s.omdb_status);
    ui.set_omdb_masked(s.omdb_masked.clone().into());
    ui.set_show_tmdb_prompt(
        s.tmdb_status == TmdbState::None && !s.prefs.tmdb_prompt_dismissed,
    );
    ui.set_settings_cache_size(format!("{} • {} • أول صف {}ms • أول بوستر {}ms • كتالوجات {}ms • أول مصدر {}ms", s.cache_label, images::stats_line(), FIRST_ROW_MS.load(Ordering::SeqCst), FIRST_POSTER_MS.load(Ordering::SeqCst), CATALOG_DONE_MS.load(Ordering::SeqCst), SOURCE_FIRST_MS.load(Ordering::SeqCst)).into());
    ui.set_settings_frame_stats(frame_stats_line().into());
    ui.set_settings_sources_diag(s.sources_diag.clone().into());
    ui.set_settings_reconnect(s.prefs.reconnect_trial);
    drop(s);
    ui.set_settings_perf_report(perf_report(state).into());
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

/// Poster jobs in visible-first order: priority is (distance of
/// the row from the visible row, index inside the row), coalesced
/// by URL so duplicates download once. Continue-watching cards are
/// wide: backdrop image (16:9) under a "#wide" key.
fn poster_jobs(state: &Shared) -> Vec<(usize, usize, String, Vec<String>, bool)> {
    // Snapshot candidates under lock (cheap clones only), dedupe
    // outside the lock — no linear find under the state lock.
    let candidates: Vec<(usize, usize, String, String, bool)> = {
        let s = state.lock().unwrap();
        let mut out = Vec::new();
        for (row_idx, (_, _, kind, items)) in s.rows.iter().enumerate() {
            let wide = *kind == RowKind::ContinueWatching;
            for (idx, t) in items.iter().enumerate() {
                let storage_key = poster_storage_key(&t.key, wide);
                if s.posters.contains_key(&storage_key) {
                    continue;
                }
                let url = if wide {
                    t.background
                        .as_ref()
                        .map(|u| core::tmdb_resize(u, "w780"))
                        .or_else(|| t.poster.clone())
                } else {
                    t.poster.as_ref().map(|u| core::tmdb_resize(u, "w342"))
                };
                if let Some(url) = url {
                    out.push((row_idx, idx, storage_key, url, wide));
                }
            }
        }
        let library_row = s.rows.len();
        for (idx, t) in s.library_titles.iter().enumerate() {
            if s.posters.contains_key(&t.key) {
                continue;
            }
            if let Some(url) = &t.poster {
                out.push((library_row, idx, t.key.clone(), core::tmdb_resize(url, "w342"), false));
            }
        }
        out
    };
    let visible = VISIBLE_ROW.load(Ordering::SeqCst) as usize;
    let mut by_url: HashMap<(String, bool), usize> = HashMap::new();
    let mut jobs: Vec<(usize, usize, String, Vec<String>, bool)> = Vec::new();
    for (row_idx, idx, storage_key, url, wide) in candidates {
        let distance = row_idx.abs_diff(visible);
        match by_url.get(&(url.clone(), wide)) {
            Some(&i) => {
                if !jobs[i].3.contains(&storage_key) {
                    jobs[i].3.push(storage_key);
                }
                jobs[i].0 = jobs[i].0.min(distance);
                jobs[i].1 = jobs[i].1.min(idx);
            }
            None => {
                by_url.insert((url.clone(), wide), jobs.len());
                jobs.push((distance, idx, url, vec![storage_key], wide));
            }
        }
    }
    jobs
}

/// Enqueue poster work on the single fixed-thread scheduler.
/// Cheap to call on every row arrival: dedupe lives in the
/// scheduler, priority puts visible rows first, at most 6
/// concurrent requests (per-host cap) for the whole app.
fn spawn_poster_loading(state: Shared, generation: u64) {
    let jobs = poster_jobs(&state);
    if jobs.is_empty() {
        return;
    }
    // Instant cached posters (mawj/Coil memory+disk hit feel):
    // thumbnail-cache hits must never queue behind network
    // downloads on the 6 scheduler workers. One short thread
    // walks the visible-first jobs, paints every cache hit, and
    // only misses go to the scheduler below via dedupe-safe
    // re-check (posters map) at insert time.
    {
        let state = state.clone();
        let jobs = jobs.clone();
        std::thread::spawn(move || {
            let dir = artwork_dir();
            let mut sorted = jobs;
            sorted.sort_by_key(|(distance, idx, _, _, _)| (*distance, *idx));
            for (_, _, url, keys, wide) in sorted {
                if SYNC_GENERATION.load(Ordering::SeqCst) != generation {
                    return;
                }
                let (bucket_w, bucket_h) = if wide { (640, 360) } else { (280, 420) };
                let Some(img) = images::cached_thumb(&dir, &url, bucket_w, bucket_h) else {
                    continue;
                };
                let mut s = state.lock().unwrap();
                for key in &keys {
                    if !s.posters.contains_key(key) {
                        s.posters.insert(key.clone(), img.clone());
                        poster_touch(&mut s, key);
                        if !s.dirty_posters.contains(key) {
                            s.dirty_posters.push_back(key.clone());
                        }
                    }
                }
            }
        });
    }
    bridge::stage(&format!("posters-queued-{}", jobs.len()));
    for (distance, idx, url, keys, wide) in jobs {
        let state = state.clone();
        let dedupe_key = format!("{url}|{wide}");
        crate::poster_sched::submit(distance, idx, dedupe_key, move || {
            if SYNC_GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            // Decode at card size (portrait 280x420, wide 640x360);
            // thumbnail disk cache makes warm starts decode-free.
            let (bucket_w, bucket_h) = if wide { (640, 360) } else { (280, 420) };
            let dir = artwork_dir();
            let Some(img) = images::load_artwork(&dir, &url, bucket_w, bucket_h) else {
                return;
            };
            if SYNC_GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            let lock_started = Instant::now();
            let mut s = state.lock().unwrap();
            crate::perf::note_lock_wait(lock_started.elapsed().as_millis() as u64);
            for key in &keys {
                s.posters.insert(key.clone(), img.clone());
                poster_touch(&mut s, key);
                if !s.dirty_posters.contains(key) {
                    s.dirty_posters.push_back(key.clone());
                }
            }
            let arrived = POSTERS_ARRIVED.fetch_add(1, Ordering::SeqCst) + 1;
            if arrived == 22 {
                // ~90% of a first screenful (24 cards).
                crate::perf::mark_once("posters-first-screen-90pct");
            }
            if FIRST_POSTER_MS.load(Ordering::SeqCst) == 0 {
                if let Some(t0) = *SYNC_STARTED.lock().unwrap_or_else(|e| e.into_inner()) {
                    let ms = t0.elapsed().as_millis() as u64;
                    if FIRST_POSTER_MS
                        .compare_exchange(0, ms, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        bridge::stage(&format!("first-poster-ms-{ms}"));
                        crate::perf::mark_once("first-poster");
                    }
                }
            }
            // LRU eviction: protected set computed once per batch,
            // HashMap stamps (no linear retain per poster).
            if s.posters.len() > MAX_POSTERS {
                let protected = protected_poster_keys(&s);
                while s.posters.len() > MAX_POSTERS {
                    match lru_victim(&s.poster_order, &protected) {
                        Some(old) => {
                            s.posters.remove(&old);
                            s.poster_order.remove(&old);
                            s.dirty_posters.retain(|k| k != &old);
                        }
                        None => break,
                    }
                }
            }
        });
    }
}

// Persisted home store (store.rs, stale-while-revalidate): rows,
// library and progress render instantly on cold start, then the
// streaming sync refreshes them. Catalog metadata only — no addon
// URLs, tokens or source links ever land on disk here.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct HomeSnapshot {
    #[serde(default)]
    saved_at_unix: i64,
    #[serde(default)]
    profile: Option<Profile>,
    rows: Vec<(String, String, String, Vec<Title>)>,
    library_titles: Vec<Title>,
    #[serde(default)]
    library: Vec<core::LibraryItem>,
    #[serde(default)]
    progress: Vec<core::ProgressRecord>,
}
fn snapshot_path(profile_index: u8) -> PathBuf {
    crate::store::sibling(&artwork_dir(), &format!("home-snapshot-{profile_index}.json"))
}
fn save_home_snapshot(state: &Shared) {
    let (profile_index, snap) = {
        let s = state.lock().unwrap();
        let Some(profile) = &s.profile else { return };
        let rows = s
            .rows
            .iter()
            .map(|(id, label, kind, items)| {
                let kind = match kind {
                    RowKind::ContinueWatching => "continue",
                    RowKind::Library => "library",
                    RowKind::Catalog => "catalog",
                };
                (id.clone(), label.clone(), kind.to_string(), items.clone())
            })
            .collect();
        (
            profile.profile_index,
            HomeSnapshot {
                saved_at_unix: core::now_unix(),
                profile: Some(profile.clone()),
                rows,
                library_titles: s.library_titles.clone(),
                library: s.library.clone(),
                progress: s.progress.clone(),
            },
        )
    };
    if snap.rows.is_empty() {
        return;
    }
    crate::store::save_json_atomic(&snapshot_path(profile_index), &snap);
}
fn load_home_snapshot(state: &Shared, profile_index: u8) -> bool {
    let Some(snap) = crate::store::load_json::<HomeSnapshot>(&snapshot_path(profile_index))
    else {
        return false;
    };
    if snap.rows.is_empty() {
        return false;
    }
    let mut s = state.lock().unwrap();
    s.library = snap.library;
    s.progress = snap.progress;
    s.library_titles = snap.library_titles;
    s.rows = snap
        .rows
        .into_iter()
        .map(|(id, label, kind, items)| {
            let kind = match kind.as_str() {
                "continue" => RowKind::ContinueWatching,
                "library" => RowKind::Library,
                _ => RowKind::Catalog,
            };
            (id, label, kind, items)
        })
        .collect();
    s.titles.clear();
    let row_titles: Vec<Title> = s
        .rows
        .iter()
        .flat_map(|(_, _, _, items)| items.iter().cloned())
        .collect();
    for t in row_titles {
        s.titles.insert(t.key.clone(), t);
    }
    for t in s.library_titles.clone() {
        s.titles.entry(t.key.clone()).or_insert(t);
    }
    true
}

/// Stored profile for instant warm start (verified in background;
/// PIN profiles are never auto-entered).
fn stored_profile(profile_index: u8) -> Option<Profile> {
    crate::store::load_json::<HomeSnapshot>(&snapshot_path(profile_index))
        .and_then(|snap| snap.profile)
        .filter(|p| p.profile_index == profile_index && !p.pin_enabled)
}

// Manifest cache: parsed manifests keyed by hash of the configured
// URL (the URL itself never touches disk). Fresh (<24h) manifests
// are used with zero network wait; refresh runs in background.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct ManifestCache {
    entries: Vec<(String, i64, core::Manifest)>,
}
fn manifest_cache_path(profile_index: u8) -> PathBuf {
    crate::store::sibling(&artwork_dir(), &format!("manifests-{profile_index}.json"))
}
fn load_manifest_cache(profile_index: u8) -> HashMap<String, (i64, core::Manifest)> {
    crate::store::load_json::<ManifestCache>(&manifest_cache_path(profile_index))
        .map(|cache| {
            cache
                .entries
                .into_iter()
                .map(|(key, saved_at, manifest)| (key, (saved_at, manifest)))
                .collect()
        })
        .unwrap_or_default()
}
fn save_manifest_cache(
    profile_index: u8,
    entries: &HashMap<String, (i64, core::Manifest)>,
) {
    let cache = ManifestCache {
        entries: entries
            .iter()
            .map(|(k, (saved_at, manifest))| (k.clone(), *saved_at, manifest.clone()))
            .collect(),
    };
    crate::store::save_json_atomic(&manifest_cache_path(profile_index), &cache);
}

fn local_title_path(profile_index: u8) -> Option<PathBuf> {
    bridge::files_dir_path().map(|d| d.join(format!("title-local-{profile_index}.json")))
}
fn load_local_title_map(profile_index: u8) -> HashMap<String, LocalTitleData> {
    local_title_path(profile_index)
        .and_then(|path| crate::store::load_json(&path))
        .unwrap_or_default()
}
fn save_local_title_map(profile_index: u8, map: &HashMap<String, LocalTitleData>) {
    if let Some(path) = local_title_path(profile_index) {
        crate::store::save_json_atomic(&path, map);
    }
}
/// Local progress shared with the :bench player (files_dir, not
/// cache): finished entries seed because-you-watched, unfinished
/// ones join continue/unfinished. Filtered to this profile.
fn load_local_progress(profile_index: u8) -> Vec<LocalProgress> {
    let Some(dir) = bridge::files_dir_path() else { return Vec::new() };
    let all: Vec<LocalProgress> =
        crate::store::load_json(&dir.join("local-progress.json")).unwrap_or_default();
    all.into_iter().filter(|r| r.profile == profile_index).collect()
}

fn compose_rows(state: &Shared, catalog_rows: Vec<(String, String, Vec<Title>)>) {
    let mut s = state.lock().unwrap();
    s.catalog_rows_cache = catalog_rows.clone();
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
    // Local playback progress (this device, :bench player): joins
    // continue watching when Nuvio has no newer record for it.
    let local_progress = s.local_progress.clone();
    for record in local_progress.iter().filter(|r| !r.finished && r.duration_ms > 0) {
        let fraction = (record.position_ms as f32 / record.duration_ms as f32).clamp(0.0, 1.0);
        if !(0.02..0.97).contains(&fraction) {
            continue;
        }
        if continue_items.iter().any(|t| t.key == record.key) {
            continue;
        }
        let mut title = s.titles.get(&record.key).cloned().unwrap_or_else(|| Title {
            key: record.key.clone(),
            kind: if record.kind.is_empty() { "movie".into() } else { record.kind.clone() },
            id: record.id.clone(),
            name: if record.name.is_empty() { "عمل قيد المشاهدة".into() } else { record.name.clone() },
            poster: record.poster.clone(),
            background: record.background.clone(),
            in_library: library_ids.iter().any(|id| id == &record.id),
            ..Default::default()
        });
        title.progress = fraction;
        title.progress_label = if record.episode_label.is_empty() {
            remaining_label(record.position_ms, record.duration_ms)
        } else {
            format!("{} • {}", record.episode_label, remaining_label(record.position_ms, record.duration_ms))
        };
        continue_items.push(title);
    }
    // Unfinished: older mid-progress titles beyond the recent
    // continue-watching head — started, never finished, buried.
    let unfinished_items: Vec<Title> = continue_items.iter().skip(12).cloned().collect();
    let continue_items: Vec<Title> = continue_items.into_iter().take(24).collect();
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
            s.library_titles.clone(),
        ));
    }
    // Phase 3 home rows (because-you-watched) + unfinished, inside
    // the same MAX_ROWS budget as catalogs.
    for extra in s.extra_rows.clone() {
        if rows.len() >= MAX_ROWS {
            break;
        }
        if !extra.3.is_empty() {
            rows.push(extra);
        }
    }
    if !unfinished_items.is_empty() && rows.len() < MAX_ROWS {
        rows.push((
            "unfinished".into(),
            "بدأتها ولم تُكملها".into(),
            RowKind::ContinueWatching,
            unfinished_items,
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
    *SYNC_STARTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    FIRST_POSTER_MS.store(0, Ordering::SeqCst);
    FIRST_ROW_MS.store(0, Ordering::SeqCst);
    CATALOG_DONE_MS.store(0, Ordering::SeqCst);
    POSTERS_ARRIVED.store(0, Ordering::SeqCst);
    crate::perf::mark("sync-start");
    std::thread::spawn(move || {
        crate::perf::mark("session-restored");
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

        // De-sequenced startup (speed overhaul): NOTHING join-alls.
        // Addons -> each manifest -> its catalogs stream as events;
        // library/progress publish whenever they land; a dead addon
        // (20s timeout) delays only its own rows. Snapshot rows are
        // already on screen from enter_profile.
        enum SyncEvent {
            Library(Result<Vec<LibraryItem>, CoreError>),
            Progress(Result<Vec<ProgressRecord>, CoreError>),
            AddonRows(Result<Vec<core::AddonRow>, CoreError>),
            /// (result, manifest-cache key, served-from-cache)
            Manifest(Result<Addon, CoreError>, String, bool),
            Row(usize, String, String, Vec<Title>),
            CatalogFailed(bool),
        }
        let manifest_cache: Arc<Mutex<HashMap<String, (i64, core::Manifest)>>> =
            Arc::new(Mutex::new(load_manifest_cache(idx)));
        let (ev_tx, ev_rx) = std::sync::mpsc::channel::<SyncEvent>();
        // Preconnect account + image hosts while pulls run.
        core::preconnect_urls(
            [
                state.lock().unwrap().config.as_ref().map(|c| c.base_url.clone()).unwrap_or_default(),
                "https://image.tmdb.org".to_string(),
            ]
            .iter()
            .map(|s| s.as_str()),
        );
        {
            let tx = ev_tx.clone();
            let client2 = NuvioClient::new(client.config.clone());
            let session2 = session.clone();
            std::thread::spawn(move || {
                let _ = tx.send(SyncEvent::Library(client2.pull_library(&session2, idx)));
            });
            let tx = ev_tx.clone();
            let client2 = NuvioClient::new(client.config.clone());
            let session2 = session.clone();
            std::thread::spawn(move || {
                let _ = tx.send(SyncEvent::Progress(client2.pull_progress(&session2, idx)));
            });
            let tx = ev_tx.clone();
            let session2 = session.clone();
            std::thread::spawn(move || {
                let _ = tx.send(SyncEvent::AddonRows(client.pull_addons(&session2, effective)));
            });
        }
        // Watched + provider presence: status-only, background.
        {
            let state_bg = state.clone();
            let client_bg = NuvioClient::new(
                state.lock().unwrap().config.clone().unwrap_or_else(|| ServerConfig {
                    base_url: String::new(),
                    publishable_key: Secret::new(String::new()),
                    fallback_url: None,
                }),
            );
            let session_bg = session.clone();
            let weak_bg = weak.clone();
            std::thread::spawn(move || {
                let watched_items = client_bg.pull_watched(&session_bg, idx).unwrap_or_default();
                let watched = watched_items.len();
                let prov = client_bg.pull_provider_presence(&session_bg, idx).unwrap_or_default();
                if SYNC_GENERATION.load(Ordering::SeqCst) == generation {
                    {
                        let mut s = state_bg.lock().unwrap();
                        s.watched = watched_items;
                        if !s.sync_status.is_empty() && !s.sync_status.contains("شوهد") {
                            s.sync_status = format!(
                                "{} • شوهد {watched} • مزودون متصلون: {}",
                                s.sync_status,
                                prov.len()
                            );
                        }
                    }
                    spawn_because_row(state_bg, weak_bg, generation);
                }
            });
        }
        // Catalog worker pool fed per-manifest as they arrive.
        let (job_tx_raw, job_rx) =
            std::sync::mpsc::channel::<(usize, Addon, core::CatalogDecl)>();
        let mut job_tx = Some(job_tx_raw);
        let job_rx = Arc::new(Mutex::new(job_rx));
        for _ in 0..16 {
            let job_rx = job_rx.clone();
            let ev_tx = ev_tx.clone();
            let state_w = state.clone();
            std::thread::spawn(move || loop {
                let job = {
                    let rx = job_rx.lock().unwrap_or_else(|e| e.into_inner());
                    rx.recv()
                };
                let Ok((order, addon, decl)) = job else { break };
                match core::fetch_catalog(&addon, &decl, 0, None) {
                    Ok(items) => {
                        let library_ids: Vec<String> = state_w
                            .lock()
                            .unwrap()
                            .library
                            .iter()
                            .map(|i| i.content_id.clone())
                            .collect();
                        let titles: Vec<Title> = items
                            .iter()
                            .map(|p| Title::from_preview(p, &library_ids))
                            .collect();
                        let _ = ev_tx.send(SyncEvent::Row(
                            order,
                            format!("{}/{}/{}", addon.manifest.id, decl.kind, decl.id),
                            decl.arabic_label(),
                            titles,
                        ));
                    }
                    Err(e) => {
                        let _ = ev_tx.send(SyncEvent::CatalogFailed(e == CoreError::Network));
                    }
                }
            });
        }
        let mut catalog_rows: Vec<(usize, String, String, Vec<Title>)> = Vec::new();
        let mut addons: Vec<Addon> = Vec::new();
        let mut pending = 3usize; // library + progress + addon rows
        let mut manifests_pending = 0usize;
        let mut catalogs_pending = 0usize;
        let mut catalog_order = 0usize;
        let mut manifest_failed = false;
        let mut catalog_failed = false;
        let publish = |state: &Shared, weak: &slint::Weak<PlayerWindow>,
                       catalog_rows: &Vec<(usize, String, String, Vec<Title>)>| {
            let mut sorted = catalog_rows.clone();
            sorted.sort_by_key(|(i, _, _, _)| *i);
            let snapshot: Vec<(String, String, Vec<Title>)> = sorted
                .into_iter()
                .map(|(_, id, label, titles)| (id, label, titles))
                .collect();
            compose_rows(state, snapshot);
            mark_timing(&FIRST_ROW_MS, "first-row");
            crate::perf::mark_once("first-row");
            let state2 = state.clone();
            let weak2 = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak2.upgrade() {
                    refresh_home_models(&ui, &state2);
                }
            });
            spawn_poster_loading(state.clone(), generation);
        };
        while pending > 0 || manifests_pending > 0 || catalogs_pending > 0 {
            let Ok(event) = ev_rx.recv() else { break };
            if stale(generation) {
                return;
            }
            match event {
                SyncEvent::Library(res) => {
                    pending -= 1;
                    crate::perf::mark("library-arrived");
                    match res {
                        Ok(library) => state.lock().unwrap().library = library,
                        Err(e) => {
                            network_failed |= e == CoreError::Network;
                            session_invalid |= e == CoreError::SessionInvalid;
                            failures.push("المكتبة");
                        }
                    }
                    publish(&state, &weak, &catalog_rows);
                }
                SyncEvent::Progress(res) => {
                    pending -= 1;
                    crate::perf::mark("progress-arrived");
                    match res {
                        Ok(progress) => state.lock().unwrap().progress = progress,
                        Err(e) => {
                            network_failed |= e == CoreError::Network;
                            session_invalid |= e == CoreError::SessionInvalid;
                            failures.push("تقدم المشاهدة");
                        }
                    }
                    publish(&state, &weak, &catalog_rows);
                }
                SyncEvent::AddonRows(res) => {
                    pending -= 1;
                    crate::perf::mark("addon-rows-arrived");
                    match res {
                        Ok(rows) => {
                            let enabled: Vec<_> =
                                rows.into_iter().filter(|r| r.enabled).take(48).collect();
                            core::preconnect_urls(
                                enabled.iter().map(|r| r.manifest_url.expose()),
                            );
                            manifests_pending = enabled.len();
                            if manifests_pending == 0 {
                                job_tx = None;
                            }
                            for row in enabled {
                                let tx = ev_tx.clone();
                                let cache = manifest_cache.clone();
                                let idx = idx;
                                std::thread::spawn(move || {
                                    let started = Instant::now();
                                    let key =
                                        crate::store::hash_key(row.manifest_url.expose());
                                    let cached = cache
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .get(&key)
                                        .cloned();
                                    let fresh = cached
                                        .as_ref()
                                        .map(|(saved_at, _)| {
                                            core::now_unix() - saved_at < 24 * 3600
                                        })
                                        .unwrap_or(false);
                                    if fresh {
                                        if let Some((_, manifest)) = cached {
                                            // Zero-wait: catalogs queue now,
                                            // manifest refreshes in background.
                                            let name = manifest.name.clone();
                                            let addon = core::addon_from_cached_manifest(
                                                &row, manifest,
                                            );
                                            crate::perf::mark(&format!(
                                                "manifest-cached {name} {}ms",
                                                started.elapsed().as_millis()
                                            ));
                                            let _ = tx.send(SyncEvent::Manifest(
                                                addon, key.clone(), true,
                                            ));
                                            if let Ok(fresh_addon) =
                                                core::fetch_addon(&row)
                                            {
                                                let mut cache = cache
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                cache.insert(
                                                    key,
                                                    (
                                                        core::now_unix(),
                                                        fresh_addon.manifest,
                                                    ),
                                                );
                                                save_manifest_cache(idx, &cache);
                                            }
                                            return;
                                        }
                                    }
                                    let result = core::fetch_addon(&row);
                                    match &result {
                                        Ok(addon) => crate::perf::mark(&format!(
                                            "manifest {} {}ms",
                                            addon.manifest.name,
                                            started.elapsed().as_millis()
                                        )),
                                        Err(_) => crate::perf::mark(&format!(
                                            "manifest-failed {}ms",
                                            started.elapsed().as_millis()
                                        )),
                                    }
                                    let _ = tx.send(SyncEvent::Manifest(result, key, false));
                                });
                            }
                        }
                        Err(e) => {
                            network_failed |= e == CoreError::Network;
                            session_invalid |= e == CoreError::SessionInvalid;
                            failures.push("الإضافات");
                        }
                    }
                }
                SyncEvent::Manifest(res, cache_key, from_cache) => {
                    manifests_pending -= 1;
                    match res {
                        Ok(addon) => {
                            if !from_cache {
                                let mut cache = manifest_cache
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                cache.insert(
                                    cache_key,
                                    (core::now_unix(), addon.manifest.clone()),
                                );
                                save_manifest_cache(idx, &cache);
                            }
                            addons.push(addon.clone());
                            state.lock().unwrap().addons = addons.clone();
                            for decl in addon.manifest.catalogs.iter().filter(|d| d.browsable()) {
                                if catalog_order >= 48 {
                                    break;
                                }
                                catalogs_pending += 1;
                                if let Some(tx) = &job_tx {
                                    let _ = tx.send((catalog_order, addon.clone(), decl.clone()));
                                }
                                catalog_order += 1;
                            }
                        }
                        Err(e) => {
                            network_failed |= e == CoreError::Network;
                            manifest_failed = true;
                        }
                    }
                    if manifests_pending == 0 {
                        job_tx = None; // close catalog pool
                    }
                }
                SyncEvent::Row(order, id, label, titles) => {
                    catalogs_pending -= 1;
                    catalog_rows.push((order, id, label, titles));
                    publish(&state, &weak, &catalog_rows);
                }
                SyncEvent::CatalogFailed(is_network) => {
                    catalogs_pending -= 1;
                    catalog_failed = true;
                    network_failed |= is_network;
                }
            }
        }
        if stale(generation) {
            return;
        }
        if session_invalid && catalog_rows.is_empty() {
            if ensure_fresh_session(&state) && !stale(generation) {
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
        if manifest_failed {
            failures.push("بيانات بعض الإضافات");
        }
        if catalog_failed {
            failures.push("بعض الكتالوجات");
        }
        mark_timing(&CATALOG_DONE_MS, "catalogs-done");
        crate::perf::mark("catalogs-done");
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
                    "آخر مزامنة: الآن • {} إضافة • {} في المكتبة",
                    s.addons.len(),
                    s.library.len()
                )
            } else {
                format!("مزامنة جزئية — تعذّر جلب: {}", failures.join("، "))
            };
        }
        compose_rows(&state, catalog_rows);
        save_home_snapshot(&state);
        bridge::stage("player-sync-done");
        let state2 = state.clone();
        let weak2 = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() {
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
        spawn_poster_loading(state.clone(), generation);
        spawn_because_row(state, weak, generation);
    });
}

/// Because-you-watched row: seeds from watched history, then
/// library/progress; TMDB recommendations per seed, disk-cached
/// 24h, deduped against library/watched/progress. No TMDB key ->
/// row simply absent (app fully works without it).
fn spawn_because_row(state: Shared, weak: slint::Weak<PlayerWindow>, generation: u64) {
    {
        let mut s = state.lock().unwrap();
        if s.because_generation == generation {
            return;
        }
        s.because_generation = generation;
    }
    std::thread::spawn(move || {
        let started = Instant::now();
        let (profile_index, seeds, exclude_ids) = {
            let s = state.lock().unwrap();
            let Some(profile) = &s.profile else { return };
            let mut seeds: Vec<(String, String, String)> = Vec::new(); // kind,id,name
            let push_seed = |kind: &str, id: &str, name: &str, seeds: &mut Vec<(String, String, String)>| {
                let kind = if kind == "series" || kind == "tv" { "series" } else { "movie" };
                if !id.is_empty() && seeds.len() < 3
                    && !seeds.iter().any(|(k, i, _)| k == kind && i == id) {
                    seeds.push((kind.to_string(), id.to_string(), name.to_string()));
                }
            };
            for w in s.watched.iter().take(12) {
                push_seed(&w.content_type, &w.content_id, &w.title, &mut seeds);
            }
            for item in s.library.iter().take(6) {
                push_seed(&item.content_type, &item.content_id, &item.name, &mut seeds);
            }
            for record in s.progress.iter().take(6) {
                push_seed(&record.content_type, &record.content_id, "", &mut seeds);
            }
            for record in s.local_progress.iter().filter(|r| r.finished).take(6) {
                push_seed(&record.kind, &record.id, &record.name, &mut seeds);
            }
            let mut exclude: HashSet<String> = HashSet::new();
            for item in &s.library { exclude.insert(item.content_id.clone()); }
            for w in &s.watched { exclude.insert(w.content_id.clone()); }
            for record in &s.progress { exclude.insert(record.content_id.clone()); }
            (profile.profile_index, seeds, exclude)
        };
        if seeds.is_empty() {
            return;
        }
        let Some(tmdb_key) = bridge::secure_store_get("tmdb")
            .map(|b| Secret::new(String::from_utf8_lossy(&b).to_string()))
            .filter(|k| !k.is_empty())
        else {
            return;
        };
        // Disk cache (cache dir, TTL 24h): seed -> recommendations.
        let cache_path = crate::store::sibling(
            &artwork_dir(),
            &format!("recommendations-{profile_index}.json"),
        );
        let mut cache: HashMap<String, (i64, Vec<TmdbTitle>)> =
            crate::store::load_json(&cache_path).unwrap_or_default();
        let mut merged: Vec<TmdbTitle> = Vec::new();
        let mut id_cache = state.lock().unwrap().tmdb_id_cache.clone();
        for (kind, id, _name) in &seeds {
            let cache_key = format!("{kind}/{id}");
            let fresh = cache.get(&cache_key)
                .filter(|(saved_at, _)| core::now_unix() - saved_at < 24 * 3600)
                .map(|(_, items)| items.clone());
            let items = match fresh {
                Some(items) => items,
                None => match details::tmdb_recommendations(&tmdb_key, kind, id, &mut id_cache) {
                    Ok(items) => {
                        cache.insert(cache_key, (core::now_unix(), items.clone()));
                        items
                    }
                    Err(_) => Vec::new(),
                },
            };
            for item in items {
                if exclude_ids.contains(&item.id)
                    || merged.iter().any(|m: &TmdbTitle| m.kind == item.kind && m.id == item.id)
                {
                    continue;
                }
                merged.push(item);
            }
        }
        crate::store::save_json_atomic(&cache_path, &cache);
        state.lock().unwrap().tmdb_id_cache = id_cache;
        if merged.is_empty() || SYNC_GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        merged.truncate(24);
        let library_ids: Vec<String> = state.lock().unwrap()
            .library.iter().map(|i| i.content_id.clone()).collect();
        let titles: Vec<Title> = merged.iter().map(|t| Title::from_tmdb(t, &library_ids)).collect();
        let seed_name = seeds.iter().map(|(_, _, n)| n.clone()).find(|n| !n.is_empty());
        let label = match seed_name {
            Some(name) => format!("لأنك شاهدت «{name}»"),
            None => "لأنك شاهدت أعمالًا مشابهة".to_string(),
        };
        {
            let mut s = state.lock().unwrap();
            if SYNC_GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            s.extra_rows.retain(|(id, _, _, _)| id != "because");
            s.extra_rows.push(("because".into(), label, RowKind::Catalog, titles));
        }
        crate::perf::mark(&format!("because-row {}ms", started.elapsed().as_millis()));
        let catalog = state.lock().unwrap().catalog_rows_cache.clone();
        compose_rows(&state, catalog);
        let state2 = state.clone();
        let weak2 = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() {
                refresh_home_models(&ui, &state2);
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
    // Warm start: enter the stored profile immediately (snapshot
    // home renders now); pull_profiles below verifies in the
    // background and only surfaces if the profile vanished.
    let stored = state
        .lock()
        .unwrap()
        .prefs
        .profile_index
        .and_then(stored_profile);
    if let Some(profile) = stored {
        let state2 = state.clone();
        let weak2 = weak.clone();
        let entered = profile.profile_index;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() {
                if state2.lock().unwrap().auth_generation == generation {
                    ui.set_login_busy(false);
                    ui.set_login_error(SharedString::default());
                    enter_profile(&ui, &state2, profile);
                }
            }
        });
        std::thread::spawn(move || {
            let Some((client, session)) = client_and_session(&state) else { return };
            match client.pull_profiles(&session) {
                Ok(profiles) => {
                    if state.lock().unwrap().auth_generation != generation {
                        return;
                    }
                    crate::perf::mark("profiles-verified");
                    let still_valid = profiles
                        .iter()
                        .any(|p| p.profile_index == entered && !p.pin_enabled);
                    state.lock().unwrap().profiles = profiles;
                    if !still_valid {
                        let state2 = state.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                show_profiles(&ui, &state2);
                            }
                        });
                    }
                }
                Err(CoreError::SessionInvalid) => {
                    let state2 = state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            force_login(&ui, &state2, "انتهت الجلسة. سجّل الدخول مجددًا");
                        }
                    });
                }
                Err(_) => {} // offline: snapshot home stays usable
            }
        });
        return;
    }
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
    let generation = SYNC_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    clear_content_ui(ui);
    // Instant home from persisted snapshot; sync refreshes streaming.
    {
        let mut s = state.lock().unwrap();
        s.title_local_map = load_local_title_map(profile.profile_index);
        s.local_progress = load_local_progress(profile.profile_index);
    }
    let snapshot_loaded = load_home_snapshot(state, profile.profile_index);
    // Prefs save off the UI thread (Keystore JNI).
    {
        let state = state.clone();
        std::thread::spawn(move || save_prefs(&state));
    }
    ui.set_pin_visible(false);
    ui.set_pin_busy(false);
    ui.set_home_state(if snapshot_loaded { LoadState::Ready } else { LoadState::Loading });
    ui.set_library_state(if snapshot_loaded { LoadState::Ready } else { LoadState::Loading });
    set_screen(ui, state, Screen::Home);
    crate::perf::mark("profile-entered");
    if snapshot_loaded {
        refresh_home_models(ui, state);
        crate::perf::mark_once("first-row-snapshot");
        spawn_poster_loading(state.clone(), generation);
    }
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
                    cycle_urls.push(core::tmdb_resize(p, "w342"));
                }
                cycle_urls.extend(set.posters.iter().cloned());
            }
        } else if let Some(p) = &title.poster {
            cycle_urls.push(core::tmdb_resize(p, "w342"));
        }
        let mut cycle: Vec<DecodedImage> = Vec::new();
        for url in cycle_urls.iter().take(4) {
            if let Some(img) = images::load_artwork(&dir, &core::tmdb_resize(url, "w342"), 300, 450) {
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

/// Single-path focus enrichment after a 230ms settle debounce:
/// rapid tapping across posters starts no backdrop/logo/cycle work
/// at all, and the previous backdrop stays up while pending.
/// Backdrop source is chosen once — TMDB Arabic-first backdrop when
/// a key is configured and TMDB has one, otherwise the addon
/// background — never addon-then-TMDB double load.
fn enrich_artwork(
    state: Shared,
    weak: slint::Weak<PlayerWindow>,
    title: Title,
    generation: u64,
) {
    std::thread::spawn(move || {
        std::thread::sleep(FOCUS_DEBOUNCE);
        {
            let s = state.lock().unwrap();
            if s.focus_generation != generation
                || s.focused_key.as_deref() != Some(title.key.as_str())
            {
                return;
            }
        }
        let addon_backdrop = title
            .background
            .clone()
            .or_else(|| title.poster.clone().map(|p| core::tmdb_resize(&p, "w1280")));
        let tmdb_key = bridge::secure_store_get("tmdb")
            .map(|b| Secret::new(String::from_utf8_lossy(&b).to_string()))
            .filter(|k| !k.is_empty());
        let mut artwork: Option<ArtworkSet> = None;
        if let Some(key) = tmdb_key {
            let mut cache = state.lock().unwrap().tmdb_id_cache.clone();
            let result = core::tmdb_artwork(&key, &title.kind, &title.id, &mut cache);
            state.lock().unwrap().tmdb_id_cache = cache;
            match result {
                Ok(set) => artwork = Some(set),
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
                    let weak2 = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak2.upgrade() {
                            refresh_settings(&ui, &state2);
                        }
                    });
                }
                Err(_) => {}
            }
        }
        // Focus may have moved during the TMDB fetch.
        {
            let s = state.lock().unwrap();
            if s.focus_generation != generation
                || s.focused_key.as_deref() != Some(title.key.as_str())
            {
                return;
            }
        }
        let backdrop = artwork
            .as_ref()
            .and_then(|set| set.backdrop.clone())
            .or(addon_backdrop);
        match backdrop {
            Some(url) => {
                load_backdrop(state.clone(), weak.clone(), title.key.clone(), url)
            }
            None => {
                // No artwork anywhere: never keep the previous
                // title's backdrop (cleared only after debounce).
                images::next_generation();
                let state2 = state.clone();
                let key = title.key.clone();
                let weak2 = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if state2.lock().unwrap().focused_key.as_deref()
                        != Some(key.as_str())
                    {
                        return;
                    }
                    if let Some(ui) = weak2.upgrade() {
                        ui.set_bg_current(slint::Image::default());
                        ui.set_bg_next(slint::Image::default());
                        ui.set_has_bg_current(false);
                        ui.set_bg_fade(0.0);
                    }
                });
            }
        }
        load_logo_and_cycle(state, weak, title, artwork);
    });
}

fn focus_title(ui: &PlayerWindow, state: &Shared, key: &str) {
    let (title, generation) = {
        let mut s = state.lock().unwrap();
        s.focused_key = Some(key.to_string());
        s.focused_logo = None;
        s.cycle_posters.clear();
        s.focus_generation += 1;
        // Focused poster is protected from LRU eviction.
        poster_touch(&mut s, key);
        let wide_key = poster_storage_key(key, true);
        poster_touch(&mut s, &wide_key);
        (s.titles.get(key).cloned(), s.focus_generation)
    };
    let Some(title) = title else { return };
    ui.set_focused_id(key.into());
    ui.set_has_focus(true);
    ui.set_focused_meta(title.to_meta(None));
    ui.set_cycling(false);
    // Previous backdrop stays during the debounce (no flash, no
    // double load); enrich_artwork picks the single source.
    enrich_artwork(state.clone(), ui.as_weak(), title, generation);
}

fn class_label(class: SourceClass) -> &'static str {
    match class {
        SourceClass::Debrid => "ديبريد ⚡",
        SourceClass::Cloud => "سحابي",
        SourceClass::P2p => "P2P",
    }
}

fn source_label(src: &StreamSource) -> String {
    let mut parts: Vec<String> = vec![src.addon_name.clone()];
    if !src.quality.is_empty() {
        parts.push(src.quality.clone());
    }
    if !src.codec.is_empty() {
        parts.push(src.codec.clone());
    }
    if !src.audio.is_empty() {
        parts.push(src.audio.clone());
    }
    if let Some(bytes) = src.size_bytes {
        if bytes >= 1_000_000_000 {
            parts.push(format!("{:.1} GB", bytes as f64 / 1e9));
        } else {
            parts.push(format!("{} MB", bytes / 1_000_000));
        }
    }
    if let Some(sd) = src.seeders {
        parts.push(format!("👤 {sd}"));
    }
    parts.join(" • ")
}

/// Stable source identity: hash of addon + url/info-hash + title,
/// unchanged when streaming addons reorder rows. Row index was
/// volatile: a tap during loading could play a different source.
fn stable_source_id(src: &StreamSource) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    src.addon_name.hash(&mut h);
    match (&src.url, &src.info_hash) {
        (Some(u), _) => u.expose().hash(&mut h),
        (None, Some(ih)) => ih.hash(&mut h),
        (None, None) => src.title.hash(&mut h),
    }
    src.filename.hash(&mut h);
    format!("src-{:016x}", h.finish())
}

fn class_key(class: SourceClass) -> &'static str {
    match class {
        SourceClass::Debrid => "debrid",
        SourceClass::Cloud => "cloud",
        SourceClass::P2p => "p2p",
    }
}

/// Unified source-card summary (batch C): one comparable line —
/// quality • picture • audio • size (• seeders for P2P only).
fn source_summary(src: &StreamSource) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !src.quality.is_empty() {
        parts.push(src.quality.clone());
    }
    let lower = src.title.to_lowercase();
    let picture = if lower.contains("dolby vision") || lower.contains("dovi") {
        "Dolby Vision"
    } else if lower.contains("hdr10+") {
        "HDR10+"
    } else if lower.contains("hdr") {
        "HDR"
    } else {
        ""
    };
    if !picture.is_empty() {
        parts.push(picture.into());
    }
    if !src.codec.is_empty() {
        parts.push(src.codec.clone());
    }
    if !src.audio.is_empty() {
        parts.push(src.audio.clone());
    }
    if let Some(bytes) = src.size_bytes {
        if bytes >= 1_000_000_000 {
            parts.push(format!("{:.1} GB", bytes as f64 / 1e9));
        } else {
            parts.push(format!("{} MB", bytes / 1_000_000));
        }
    }
    if src.class == SourceClass::P2p {
        if let Some(sd) = src.seeders {
            parts.push(format!("بذور {sd}"));
        }
    }
    if parts.is_empty() {
        "لا مواصفات معلنة".into()
    } else {
        parts.join(" • ")
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Publish the panel view: filtered cards + addon tabs + class
/// counts. Debrid/cloud/P2P stay separate (counts always visible,
/// P2P listed but never playable while its toggle is off).
fn publish_sources(ui: &PlayerWindow, state: &Shared, done: bool, pending: usize) {
    let (items, tabs, debrid, cloud, p2p, note, tab, class) = {
        let s = state.lock().unwrap();
        let count = |c: SourceClass| s.sources.iter().filter(|x| x.class == c).count();
        let (debrid, cloud, p2p) = (
            count(SourceClass::Debrid),
            count(SourceClass::Cloud),
            count(SourceClass::P2p),
        );
        // Tabs: الكل + one per addon that answered, first-seen order.
        let mut tabs: Vec<LinkItem> = vec![LinkItem {
            id: "all".into(),
            label: "الكل".into(),
            detail: s.sources.len().to_string().into(),
        }];
        for src in &s.sources {
            if !tabs.iter().any(|t| t.id.as_str() == src.addon_name) {
                tabs.push(LinkItem {
                    id: src.addon_name.clone().into(),
                    label: src.addon_name.clone().into(),
                    detail: s
                        .sources
                        .iter()
                        .filter(|x| x.addon_name == src.addon_name)
                        .count()
                        .to_string()
                        .into(),
                });
            }
        }
        // RTL: Slint lays tabs left-to-right, so publish reversed
        // and «الكل» lands at the right (start) edge.
        tabs.reverse();
        let items: Vec<SourceItem> = s
            .sources
            .iter()
            .filter(|src| s.source_tab == "all" || src.addon_name == s.source_tab)
            .filter(|src| s.source_class == "all" || class_key(src.class) == s.source_class)
            .map(|src| SourceItem {
                id: stable_source_id(src).into(),
                label: source_label(src).into(),
                detail: if !src.filename.is_empty() {
                    src.filename.clone()
                } else {
                    src.title.lines().next().unwrap_or_default().to_string()
                }
                .into(),
                class_label: class_label(src.class).into(),
                addon: src.addon_name.clone().into(),
                class_key: class_key(src.class).into(),
                summary: source_summary(src).into(),
                quality: src.quality.clone().into(),
                playable: src.class != SourceClass::P2p && src.url.is_some() && !src.not_ready,
            })
            .collect();
        let mut note = format!("ديبريد {debrid} • سحابة {cloud} • P2P {p2p} (مطفأ)");
        if !s.sources_errors.is_empty() {
            note.push_str(&format!(" • تعذّر: {}", s.sources_errors.join("، ")));
        }
        (
            items,
            tabs,
            debrid,
            cloud,
            p2p,
            note,
            s.source_tab.clone(),
            s.source_class.clone(),
        )
    };
    ui.set_title_sources(ModelRc::new(VecModel::from(items)));
    ui.set_source_tabs(ModelRc::new(VecModel::from(tabs)));
    ui.set_source_tab(tab.into());
    ui.set_source_class(class.into());
    ui.set_sources_debrid_count(debrid as i32);
    ui.set_sources_cloud_count(cloud as i32);
    ui.set_sources_p2p_count(p2p as i32);
    ui.set_sources_pending(pending as i32);
    if done {
        ui.set_sources_state(if debrid + cloud + p2p > 0 {
            LoadState::Ready
        } else {
            LoadState::Empty
        });
        ui.set_sources_note(note.into());
    } else if debrid + cloud + p2p > 0 {
        // Sources already visible while slower addons still answer.
        ui.set_sources_state(LoadState::Ready);
        ui.set_sources_note(note.into());
    }
}

/// Fetch streams mawj-style: all addons in parallel, each addon's
/// sources appear the moment they land, P2P excluded while the
/// toggle is off (default), stale fetches never overwrite newer.
fn next_episode_label(season: u32, episode: u32) -> String {
    format!("الحلقة القادمة: الموسم {season} الحلقة {episode}")
}

/// Next episode after `current_id` in (season, episode) order:
/// (next_id, label). None when current is last/unknown.
fn next_series_episode(
    videos: &[core::Video],
    current_id: &str,
) -> Option<(String, String)> {
    let mut sorted: Vec<&core::Video> = videos.iter().filter(|v| !v.id.is_empty()).collect();
    sorted.sort_by_key(|v| (v.season.unwrap_or(0), v.episode.unwrap_or(0)));
    let pos = sorted.iter().position(|v| v.id == current_id)?;
    let next = sorted.get(pos + 1)?;
    Some((
        next.id.clone(),
        next_episode_label(next.season.unwrap_or(0), next.episode.unwrap_or(0)),
    ))
}

fn fetch_sources(
    state: Shared,
    weak: slint::Weak<PlayerWindow>,
    kind: String,
    item_id: String,
    autoplay: bool,
) {
    let generation = {
        let mut s = state.lock().unwrap();
        s.sources_generation += 1;
        s.sources.clear();
        s.autoplay_armed = autoplay;
        s.sources_for = item_id.clone();
        s.sources_diag.clear();
        s.sources_errors.clear();
        s.source_tab = "all".into();
        s.source_class = "debrid".into();
        SOURCE_FIRST_MS.store(0, Ordering::SeqCst);
        s.sources_generation
    };
    {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_title_sources(ModelRc::new(VecModel::from(Vec::<SourceItem>::new())));
                ui.set_source_tabs(ModelRc::new(VecModel::from(vec![LinkItem {
                    id: "all".into(),
                    label: "الكل".into(),
                    detail: "0".into(),
                }])));
                ui.set_source_tab("all".into());
                ui.set_source_class("debrid".into());
                ui.set_sources_debrid_count(0);
                ui.set_sources_cloud_count(0);
                ui.set_sources_p2p_count(0);
                ui.set_sources_pending(1);
            }
        });
    }
    std::thread::spawn(move || {
        let addons = state.lock().unwrap().addons.clone();
        let total = addons
            .iter()
            .filter(|a| a.manifest.resources.iter().any(|r| r.name == "stream"))
            .count();
        let mut arrived = 0usize;
        let mut diag_lines: Vec<String> = Vec::new();
        let started = Instant::now();
        core::fetch_streams_streaming(&addons, &kind, &item_id, |diag, sources| {
            arrived += 1;
            if !sources.is_empty() && SOURCE_FIRST_MS.load(Ordering::SeqCst) == 0 {
                SOURCE_FIRST_MS.store(started.elapsed().as_millis() as u64, Ordering::SeqCst);
                crate::perf::mark("first-source");
            }
            diag_lines.push(match &diag.error {
                Some(e) => format!("{}: {e} ({}ms)", diag.addon_name, diag.ms),
                None => format!("{}: {} مصدر ({}ms)", diag.addon_name, diag.count, diag.ms),
            });
            let pending = total.saturating_sub(arrived);
            let done = pending == 0;
            {
                let mut s = state.lock().unwrap();
                if s.sources_generation != generation {
                    return;
                }
                if let Some(e) = &diag.error {
                    s.sources_errors
                        .push(format!("{} ({e})", diag.addon_name));
                }
                // P2P stays listed under its own class (batch C
                // separation); playable=false keeps it unplayable.
                s.sources.extend(
                    sources
                        .into_iter()
                        .filter(|src| src.url.is_some() || src.info_hash.is_some()),
                );
                let merged = core::dedupe_streams(std::mem::take(&mut s.sources));
                let clean: Vec<StreamSource> = merged
                    .iter()
                    .filter(|src| !core::is_dirty_copy(&src.name, &src.title))
                    .cloned()
                    .collect();
                s.sources = if clean.is_empty() { merged } else { clean };
                s.sources.sort_by(|a, b| {
                    let rank = |c: SourceClass| match c {
                        SourceClass::Debrid => 0,
                        SourceClass::Cloud => 1,
                        SourceClass::P2p => 2,
                    };
                    rank(a.class)
                        .cmp(&rank(b.class))
                        .then(b.score.cmp(&a.score))
                });
                s.sources_diag = format!(
                    "مصادر: {}ms إجمالي • {}",
                    started.elapsed().as_millis(),
                    diag_lines.join(" • ")
                );
            }
            let state2 = state.clone();
            let weak2 = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if state2.lock().unwrap().sources_generation != generation {
                    return;
                }
                if let Some(ui) = weak2.upgrade() {
                    publish_sources(&ui, &state2, done, pending);
                }
            });
            // Autoplay first excellent debrid (Claude batch C):
            // play-best pressed while loading arms this; the first
            // excellent cached source plays without waiting for
            // every addon to answer.
            let should_play = {
                let mut s = state.lock().unwrap();
                if s.autoplay_armed
                    && s.sources_generation == generation
                    && s.sources.iter().any(|src| {
                        src.class == SourceClass::Debrid && !src.not_ready && src.score >= 3400
                    })
                {
                    s.autoplay_armed = false;
                    true
                } else {
                    false
                }
            };
            if should_play {
                crate::perf::mark("autoplay-excellent-debrid");
                play_source(&state, None);
            }
        });
        if total == 0 {
            let state2 = state.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if state2.lock().unwrap().sources_generation != generation {
                    return;
                }
                if let Some(ui) = weak.upgrade() {
                    ui.set_sources_state(LoadState::Empty);
                    ui.set_sources_pending(0);
                    ui.set_sources_note(
                        "لا إضافة مصادر تدعم هذا العمل — يُتحقق من الإضافات في Nuvio".into(),
                    );
                }
            });
        }
    });
}

/// Play one source (mawj method): playback starts immediately;
/// subtitle + intro segment fetch in parallel and arrive as
/// sidecar data, never blocking start or reloading media.
/// Fallbacks (next ranked debrid/cloud sources) ride along so a
/// dead link auto-switches at the same position.
fn play_source(state: &Shared, source_id: Option<&str>) {
    let (source, fallbacks, kind, item_id, title_name, resume_secs, identity_json) = {
        let s = state.lock().unwrap();
        let picked = match source_id {
            Some(id) => s
                .sources
                .iter()
                .find(|x| stable_source_id(x) == id)
                .cloned(),
            None => s
                .sources
                .iter()
                .find(|x| x.class == SourceClass::Debrid && !x.not_ready)
                .or_else(|| {
                    s.sources
                        .iter()
                        .find(|x| x.class == SourceClass::Cloud && !x.not_ready)
                })
                .cloned(),
        };
        let fallbacks: Vec<StreamSource> = s
            .sources
            .iter()
            .filter(|x| x.class != SourceClass::P2p && x.url.is_some())
            .filter(|x| {
                picked
                    .as_ref()
                    .map(|p| x.url.as_ref().map(|u| u.expose()) != p.url.as_ref().map(|u| u.expose()))
                    .unwrap_or(true)
            })
            .take(5)
            .cloned()
            .collect();
        let title = s
            .title_key
            .as_ref()
            .and_then(|k| s.titles.get(k))
            .cloned();
        // Resume from Nuvio progress (ms) when mid-title; local
        // progress (this device) wins when it is further along.
        let nuvio_resume = s
            .progress
            .iter()
            .find(|r| {
                r.video_id == s.sources_for
                    || r.content_id == title.as_ref().map(|t| t.id.clone()).unwrap_or_default()
            })
            .filter(|r| r.duration > 0)
            .map(|r| (r.position as f64 / 1000.0, r.fraction()))
            .filter(|(_, f)| *f > 0.02 && *f < 0.95)
            .map(|(pos, _)| pos)
            .unwrap_or(0.0);
        let local_resume = s
            .local_progress
            .iter()
            .filter(|r| !r.finished && r.duration_ms > 0)
            .find(|r| {
                Some(&r.key) == s.title_key.as_ref()
                    || r.id == s.sources_for
            })
            .map(|r| r.position_ms as f64 / 1000.0)
            .unwrap_or(0.0);
        let resume_secs = nuvio_resume.max(local_resume);
        // Playback identity for :bench (per-series memory + local
        // progress + finished state). No URLs or secrets inside.
        let (season, episode) = {
            let parts: Vec<&str> = s.sources_for.split(':').collect();
            if parts.len() == 3 {
                (
                    parts[1].parse::<i64>().unwrap_or(0),
                    parts[2].parse::<i64>().unwrap_or(0),
                )
            } else {
                (0, 0)
            }
        };
        let (next_id, next_label) = if title.as_ref().map(|t| t.kind.as_str()) == Some("series") {
            s.title_detail
                .as_ref()
                .and_then(|d| next_series_episode(&d.videos, &s.sources_for))
                .unwrap_or_default()
        } else {
            (String::new(), String::new())
        };
        let identity_json = serde_json::json!({
            "next_id": next_id,
            "next_label": next_label,
            "profile": s.profile.as_ref().map(|p| p.profile_index).unwrap_or(0),
            "key": s.title_key.clone().unwrap_or_default(),
            "kind": title.as_ref().map(|t| t.kind.clone()).unwrap_or_default(),
            "id": title.as_ref().map(|t| t.id.clone()).unwrap_or_default(),
            "episode_id": s.sources_for.clone(),
            "season": season,
            "episode": episode,
            "name": title.as_ref().map(|t| t.name.clone()).unwrap_or_default(),
            "poster": title.as_ref().and_then(|t| t.poster.clone()).unwrap_or_default(),
            "background": title.as_ref().and_then(|t| t.background.clone()).unwrap_or_default(),
        })
        .to_string();
        (
            picked,
            fallbacks,
            title.as_ref().map(|t| t.kind.clone()).unwrap_or_default(),
            s.sources_for.clone(),
            title.map(|t| t.name).unwrap_or_else(|| "EMBER".into()),
            resume_secs,
            identity_json,
        )
    };
    let Some(source) = source else { return };
    // P2P never plays while its toggle is off (batch C separation).
    if source.class == SourceClass::P2p {
        return;
    }
    let Some(url) = source.url.clone() else { return };
    // Opening state + tap→first-frame counter (batch C): the tick
    // loop shows the ember overlay until perf-playback.txt lands.
    state.lock().unwrap().opening_since_ms = epoch_ms();
    crate::perf::mark("source-tap");
    let headers_json = serde_json::Value::Object(
        source
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect(),
    )
    .to_string();
    let fallbacks_json = serde_json::Value::Array(
        fallbacks
            .iter()
            .filter_map(|f| {
                f.url.as_ref().map(|u| {
                    serde_json::json!({
                        "url": u.expose(),
                        "headers": f.headers.iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect::<std::collections::HashMap<_, _>>(),
                    })
                })
            })
            .collect(),
    )
    .to_string();
    bridge::clear_sidecar();
    bridge::play_stream(
        url.expose(),
        &title_name,
        "",
        &headers_json,
        &fallbacks_json,
        resume_secs,
        &identity_json,
    );
    // Parallel sidecar: Arabic-first subtitle, delivered to the
    // Slint overlay when ready; playback already running.
    let state = state.clone();
    std::thread::spawn(move || {
        let addons = state.lock().unwrap().addons.clone();
        let subs = core::fetch_subtitles(&addons, &kind, &item_id);
        // Try candidates in order until one downloads and parses.
        for sub in subs.iter().take(4) {
            if let Some(text) = core::download_subtitle_text(sub.url.expose()) {
                bridge::set_subtitle_text(&text, &sub.lang);
                bridge::set_status("ترجمة عربية محملة".into());
                break;
            }
        }
        // Intro segment (IntroDB) for the skip button.
        let parts: Vec<&str> = item_id.split(':').collect();
        if parts.len() == 3 {
            if let (Ok(season), Ok(episode)) =
                (parts[1].parse::<u32>(), parts[2].parse::<u32>())
            {
                if let Some(seg) = core::fetch_intro_segment(parts[0], season, episode) {
                    bridge::set_intro_segment(Some(seg));
                }
            }
        }
    });
}

// ------------------------------------------------ Phase 3 title page
// Preview renders instantly; meta (addon), TMDB details, ratings,
// collection and season ratings stream in parallel, each publish
// generation-checked so a stale title can never paint over a new
// one. All section images go through poster_sched (6 threads) into
// a separate title-image memory cleared on title/profile switch.

fn secret_slot(slot: &str) -> Option<Secret> {
    bridge::secure_store_get(slot)
        .map(|b| Secret::new(String::from_utf8_lossy(&b).to_string()))
        .filter(|k| !k.is_empty())
}

fn queue_title_images(state: &Shared, jobs: Vec<(String, u32, u32)>) {
    if jobs.is_empty() {
        return;
    }
    let generation = state.lock().unwrap().title_generation;
    for (index, (url, w, h)) in jobs.into_iter().enumerate() {
        let state = state.clone();
        let dedupe = format!("titleimg:{url}|{w}x{h}");
        crate::poster_sched::submit(0, index, dedupe, move || {
            if state.lock().unwrap().title_generation != generation {
                return;
            }
            let dir = artwork_dir();
            let Some(img) = images::load_artwork(&dir, &url, w, h) else {
                return;
            };
            let mut s = state.lock().unwrap();
            if s.title_generation != generation {
                return;
            }
            if s.title_images.len() > 120 && !s.title_images.contains_key(&url) {
                // Bounded memory: drop an arbitrary older entry.
                if let Some(old) = s.title_images.keys().next().cloned() {
                    s.title_images.remove(&old);
                }
            }
            s.title_images.insert(url, img);
            s.title_images_dirty = true;
        });
    }
}

fn tile_item(
    id: String,
    title: &str,
    subtitle: &str,
    url: Option<&String>,
    wide: bool,
    images_map: &HashMap<String, DecodedImage>,
    jobs: &mut Vec<(String, u32, u32)>,
) -> TileItem {
    let image = url.and_then(|u| images_map.get(u));
    if image.is_none() {
        if let Some(u) = url {
            jobs.push((u.clone(), if wide { 640 } else { 300 }, if wide { 360 } else { 300 }));
        }
    }
    TileItem {
        id: id.into(),
        title: title.into(),
        subtitle: subtitle.into(),
        image: image.map(|i| i.to_slint()).unwrap_or_default(),
        has_image: image.is_some(),
        wide,
        badge: SharedString::default(),
    }
}

fn poster_row_items(
    titles: &[Title],
    s: &AppState,
    jobs: &mut Vec<(String, u32, u32)>,
) -> Vec<PosterItem> {
    titles
        .iter()
        .map(|t| {
            let image = t
                .poster
                .as_ref()
                .and_then(|u| s.title_images.get(u))
                .or_else(|| s.posters.get(&t.key));
            if image.is_none() {
                if let Some(u) = &t.poster {
                    jobs.push((u.clone(), 280, 420));
                }
            }
            t.to_poster(image, false)
        })
        .collect()
}

fn format_runtime(minutes: i64) -> String {
    if minutes <= 0 {
        return String::new();
    }
    let (h, m) = (minutes / 60, minutes % 60);
    match (h, m) {
        (0, m) => format!("{m} دقيقة"),
        (h, 0) => format!("{h} ساعة"),
        (h, m) => format!("{h} ساعة و{m} دقيقة"),
    }
}
fn format_money(value: i64) -> String {
    if value <= 0 {
        return String::new();
    }
    if value >= 1_000_000 {
        format!("{:.1} مليون دولار", value as f64 / 1_000_000.0)
    } else {
        format!("{value} دولار")
    }
}
fn arabic_status(status: &str) -> String {
    match status {
        "Released" => "صدر".into(),
        "Returning Series" => "مسلسل مستمر".into(),
        "Ended" => "انتهى".into(),
        "Canceled" => "أُلغي".into(),
        "In Production" => "قيد الإنتاج".into(),
        "Post Production" => "ما بعد الإنتاج".into(),
        "Planned" => "مخطط له".into(),
        "Rumored" => "غير مؤكد".into(),
        "Pilot" => "حلقة تجريبية".into(),
        other => other.to_string(),
    }
}
fn offer_label(offer: &str) -> &'static str {
    match offer {
        "flatrate" => "اشتراك",
        "free" => "مجاني",
        "ads" => "مجاني بإعلانات",
        "rent" => "إيجار",
        "buy" => "شراء",
        _ => "",
    }
}

/// Rebuild every title-page model from current state. Called on
/// each streamed arrival (meta/details/ratings/seasons/images);
/// cheap enough at section scale and always generation-consistent
/// because it reads the live state under one lock.
fn publish_title_sections(ui: &PlayerWindow, state: &Shared) {
    let mut jobs: Vec<(String, u32, u32)> = Vec::new();
    let (
        meta, cast, companies, media, providers, trailers, collection,
        collection_title, similar, recommended, seasons, note, more_line,
        local, library_label,
    ) = {
        let s = state.lock().unwrap();
        let Some(title) = s
            .title_key
            .as_ref()
            .and_then(|k| s.titles.get(k))
            .cloned()
        else {
            return;
        };
        let details = s.title_details.clone();
        let mut merged = title.clone();
        if let Some(d) = &details {
            if merged.overview.is_empty() && !d.overview.is_empty() {
                merged.overview = d.overview.clone();
            }
            if !d.genres.is_empty() {
                merged.genres = d.genres.clone();
            }
            if merged.year.is_empty() && !d.year.is_empty() {
                merged.year = d.year.clone();
            }
            if d.runtime_min > 0 {
                merged.runtime = format_runtime(d.runtime_min);
            }
            if merged.rating.is_none() && d.vote_average > 0.0 {
                merged.rating = Some(d.vote_average);
            }
        }
        // Logo: TMDB Arabic-first logo from details, else focus logo.
        let logo_url = details
            .as_ref()
            .and_then(|d| d.logos.first().cloned())
            .or_else(|| merged.logo.clone());
        let logo_image = logo_url
            .as_ref()
            .and_then(|u| s.title_images.get(u).cloned())
            .or_else(|| s.focused_logo.clone());
        if logo_image.is_none() {
            if let Some(u) = &logo_url {
                jobs.push((u.clone(), 800, 267));
            }
        }
        let mut meta = merged.to_meta(logo_image.as_ref());
        if let Some(d) = &details {
            if !d.original_title.is_empty() && d.original_title != merged.name {
                meta.original_title = d.original_title.clone().into();
            }
            if !d.tagline.is_empty() {
                meta.extra_line = d.tagline.clone().into();
            }
        }
        // Ratings chips (missing sources absent, never zero).
        let chips = s.title_ratings.chips();
        if !chips.is_empty() {
            meta.ratings_line = chips.join("  •  ").into();
        }
        // Cast line fallback (addon) when TMDB cast tiles absent.
        if let Some(detail) = &s.title_detail {
            let mut parts = Vec::new();
            if !detail.director.is_empty() {
                parts.push(format!("إخراج: {}", detail.director.join("، ")));
            }
            if details.as_ref().map(|d| d.cast.is_empty()).unwrap_or(true)
                && !detail.cast.is_empty()
            {
                parts.push(detail.cast.iter().take(8).cloned().collect::<Vec<_>>().join("، "));
            }
            meta.cast_line = parts.join(" • ").into();
        }
        // Time left / next episode.
        meta.time_left_line = if !merged.progress_label.is_empty() {
            merged.progress_label.clone().into()
        } else if let Some((date, season, episode)) =
            details.as_ref().and_then(|d| d.next_air.clone())
        {
            format!("الحلقة القادمة: الموسم {season} الحلقة {episode} — {date}").into()
        } else {
            SharedString::default()
        };
        if let Some(d) = &details {
            let mut extra: Vec<String> = Vec::new();
            if !d.status.is_empty() {
                extra.push(arabic_status(&d.status));
            }
            if d.number_of_seasons > 0 {
                extra.push(format!(
                    "{} موسم • {} حلقة",
                    d.number_of_seasons, d.number_of_episodes
                ));
            }
            if !d.languages.is_empty() {
                extra.push(d.languages.join("، "));
            }
            if !extra.is_empty() {
                let tagline = meta.extra_line.to_string();
                meta.extra_line = if tagline.is_empty() {
                    extra.join(" • ").into()
                } else {
                    format!("{tagline}\n{}", extra.join(" • ")).into()
                };
            }
        }

        let cast: Vec<TileItem> = details
            .as_ref()
            .map(|d| {
                d.cast
                    .iter()
                    .map(|c| {
                        tile_item(
                            format!("actor:{}", c.id),
                            &c.name,
                            &c.character,
                            c.profile.as_ref(),
                            false,
                            &s.title_images,
                            &mut jobs,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let companies: Vec<TileItem> = details
            .as_ref()
            .map(|d| {
                d.companies
                    .iter()
                    .map(|c| {
                        tile_item(
                            format!(
                                "{}:{}",
                                if c.is_network { "network" } else { "company" },
                                c.id
                            ),
                            &c.name,
                            if c.is_network { "شبكة" } else { "شركة إنتاج" },
                            c.logo.as_ref(),
                            false,
                            &s.title_images,
                            &mut jobs,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let media: Vec<TileItem> = s
            .title_media
            .iter()
            .enumerate()
            .map(|(idx, (_, caption, thumb))| {
                tile_item(
                    format!("media:{idx}"),
                    caption,
                    "",
                    Some(thumb),
                    true,
                    &s.title_images,
                    &mut jobs,
                )
            })
            .collect();
        let providers: Vec<TileItem> = details
            .as_ref()
            .map(|d| {
                d.providers
                    .iter()
                    .map(|p| {
                        tile_item(
                            format!("provider:{}", p.id),
                            &p.name,
                            offer_label(&p.offer),
                            p.logo.as_ref(),
                            false,
                            &s.title_images,
                            &mut jobs,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let trailers: Vec<LinkItem> = details
            .as_ref()
            .map(|d| {
                d.trailers
                    .iter()
                    .enumerate()
                    .map(|(idx, t)| LinkItem {
                        id: format!("trailer:{idx}").into(),
                        label: t.name.clone().into(),
                        detail: match t.kind.as_str() {
                            "Trailer" => "إعلان رسمي".into(),
                            "Teaser" => "تشويقة".into(),
                            _ => "مقطع".into(),
                        },
                    })
                    .collect()
            })
            .unwrap_or_default();

        let library_ids: Vec<String> =
            s.library.iter().map(|i| i.content_id.clone()).collect();
        let similar_titles: Vec<Title> = details
            .as_ref()
            .map(|d| {
                d.similar.iter().map(|t| Title::from_tmdb(t, &library_ids)).collect()
            })
            .unwrap_or_default();
        let recommended_titles: Vec<Title> = details
            .as_ref()
            .map(|d| {
                d.recommendations
                    .iter()
                    .map(|t| Title::from_tmdb(t, &library_ids))
                    .collect()
            })
            .unwrap_or_default();
        let collection = poster_row_items(&s.title_collection, &s, &mut jobs);
        let collection_title = details
            .as_ref()
            .and_then(|d| d.collection.as_ref().map(|(_, name)| name.clone()))
            .unwrap_or_default();
        let similar = poster_row_items(&similar_titles, &s, &mut jobs);
        let recommended = poster_row_items(&recommended_titles, &s, &mut jobs);

        let seasons: Vec<SeasonGroup> = s
            .title_seasons_data
            .iter()
            .map(|g| SeasonGroup {
                id: g.id.clone().into(),
                title: g.title.clone().into(),
                rating_label: g.rating_label.clone().into(),
                episodes: ModelRc::new(VecModel::from(
                    g.episodes
                        .iter()
                        .map(|ep| {
                            let still = ep
                                .still_url
                                .as_ref()
                                .and_then(|u| s.title_images.get(u));
                            if still.is_none() {
                                if let Some(u) = &ep.still_url {
                                    jobs.push((u.clone(), 500, 281));
                                }
                            }
                            EpisodeItem {
                                id: ep.id.clone().into(),
                                number_label: ep.number_label.clone().into(),
                                title: ep.title.clone().into(),
                                meta_line: ep.meta_line.clone().into(),
                                overview: ep.overview.clone().into(),
                                still: still.map(|i| i.to_slint()).unwrap_or_default(),
                                has_still: still.is_some(),
                                progress: ep.progress,
                                rating_label: ep.rating_label.clone().into(),
                                filler_label: ep.filler_label.clone().into(),
                            }
                        })
                        .collect::<Vec<_>>(),
                )),
            })
            .collect();

        let more_line = details
            .as_ref()
            .map(|d| {
                let mut lines: Vec<String> = Vec::new();
                if !d.directors.is_empty() {
                    lines.push(format!("إخراج: {}", d.directors.join("، ")));
                }
                if !d.keywords.is_empty() {
                    lines.push(format!("كلمات مفتاحية: {}", d.keywords.join("، ")));
                }
                let budget = format_money(d.budget);
                if !budget.is_empty() {
                    lines.push(format!("الميزانية: {budget}"));
                }
                let revenue = format_money(d.revenue);
                if !revenue.is_empty() {
                    lines.push(format!("الإيرادات: {revenue}"));
                }
                if !d.first_air.is_empty() {
                    lines.push(format!(
                        "أول عرض: {}{}",
                        d.first_air,
                        if d.last_air.is_empty() {
                            String::new()
                        } else {
                            format!(" • آخر عرض: {}", d.last_air)
                        }
                    ));
                }
                if d.vote_count > 0 {
                    lines.push(format!("أصوات TMDB: {}", d.vote_count));
                }
                if !d.homepage.is_empty() {
                    lines.push("الموقع الرسمي متاح من زر الرابط في قسم المزيد".into());
                }
                lines.join("\n")
            })
            .unwrap_or_default();

        let local = s
            .title_local_map
            .get(&title.key)
            .cloned()
            .unwrap_or_default();
        let library_label = if title.in_library {
            "في مكتبتك ✓".to_string()
        } else if local.saved_local {
            "محفوظ محليًا ✓".to_string()
        } else {
            "حفظ محليًا".to_string()
        };
        (
            meta, cast, companies, media, providers, trailers, collection,
            collection_title, similar, recommended, seasons,
            s.details_note.clone(), more_line, local, library_label,
        )
    };
    ui.set_title_meta(meta);
    ui.set_title_cast(ModelRc::new(VecModel::from(cast)));
    ui.set_title_companies(ModelRc::new(VecModel::from(companies)));
    ui.set_title_media(ModelRc::new(VecModel::from(media)));
    ui.set_title_providers(ModelRc::new(VecModel::from(providers)));
    ui.set_title_trailers(ModelRc::new(VecModel::from(trailers)));
    ui.set_title_collection(ModelRc::new(VecModel::from(collection)));
    ui.set_title_collection_title(collection_title.into());
    ui.set_title_similar(ModelRc::new(VecModel::from(similar)));
    ui.set_title_recommended(ModelRc::new(VecModel::from(recommended)));
    ui.set_title_seasons(ModelRc::new(VecModel::from(seasons)));
    ui.set_title_details_note(note.into());
    ui.set_title_more_line(more_line.into());
    ui.set_title_note_text(local.note.into());
    ui.set_title_watched_elsewhere(local.watched_elsewhere);
    ui.set_title_my_rating(local.my_rating);
    ui.set_title_library_label(library_label.into());
    ui.set_title_state(LoadState::Ready);
    queue_title_images(state, jobs);
}

fn publish_detail(ui: &PlayerWindow, state: &Shared) {
    let mut jobs: Vec<(String, u32, u32)> = Vec::new();
    let (title, subtitle, overview, image, items, detail_state, link_label) = {
        let s = state.lock().unwrap();
        let image = s
            .detail_image_url
            .as_ref()
            .and_then(|u| s.title_images.get(u).cloned());
        if image.is_none() {
            if let Some(u) = &s.detail_image_url {
                jobs.push((u.clone(), 400, 520));
            }
        }
        let items = poster_row_items(&s.detail_items, &s, &mut jobs);
        (
            s.detail_title.clone(),
            s.detail_subtitle.clone(),
            s.detail_overview.clone(),
            image,
            items,
            s.detail_state,
            if s.detail_key.starts_with("actor:") {
                let id = s.detail_key[6..].parse::<i64>().unwrap_or(0);
                if s.prefs.followed_actors.contains(&id) { "إلغاء متابعة الممثل".to_string() }
                else { "متابعة الممثل للإصدارات".to_string() }
            } else if s.detail_link_url.is_empty() {
                String::new()
            } else {
                "الموقع الرسمي".to_string()
            },
        )
    };
    ui.set_detail_title(title.into());
    ui.set_detail_subtitle(subtitle.into());
    ui.set_detail_overview(overview.into());
    ui.set_detail_has_image(image.is_some());
    ui.set_detail_image(image.map(|i| i.to_slint()).unwrap_or_default());
    ui.set_detail_items(ModelRc::new(VecModel::from(items)));
    ui.set_detail_state(detail_state);
    ui.set_detail_link_label(link_label.into());
    queue_title_images(state, jobs);
}

fn publish_viewer(ui: &PlayerWindow, state: &Shared) {
    let mut jobs: Vec<(String, u32, u32)> = Vec::new();
    let (image, caption, index_label) = {
        let s = state.lock().unwrap();
        if s.viewer_items.is_empty() {
            return;
        }
        let index = s.viewer_index.min(s.viewer_items.len() - 1);
        let (url, caption) = &s.viewer_items[index];
        let image = s.title_images.get(url).cloned();
        if image.is_none() {
            jobs.push((url.clone(), 1920, 1200));
        }
        (
            image,
            caption.clone(),
            format!("{} / {}", index + 1, s.viewer_items.len()),
        )
    };
    ui.set_viewer_has_image(image.is_some());
    ui.set_viewer_image(image.map(|i| i.to_slint()).unwrap_or_default());
    ui.set_viewer_caption(caption.into());
    ui.set_viewer_index_label(index_label.into());
    queue_title_images(state, jobs);
}

// ---------------------------------------------------- global search
// One query fanned out in parallel to every addon catalog that
// declares the Stremio `search` extra (core::select_search_catalogs).
// Results stream in per addon, deduped across addons, and settle by
// SEARCH_DEADLINE with whatever arrived; posters ride the shared
// poster_sched into the same poster memory as home/library, and a
// tap opens the existing title page (results enter `titles` first).

fn publish_search(ui: &PlayerWindow, state: &Shared) {
    let (items, query, search_state, note) = {
        let s = state.lock().unwrap();
        (
            s.search_results
                .iter()
                .map(|t| t.to_poster(poster_for(&s, t, false), false))
                .collect::<Vec<PosterItem>>(),
            s.search_query.clone(),
            s.search_state,
            s.search_note.clone(),
        )
    };
    let signature: Vec<String> = items.iter().map(|i| i.id.to_string()).collect();
    UI_MODELS.with(|models| {
        let mut models = models.borrow_mut();
        if models.search.is_some() && models.search_signature == signature {
            // Same structure: poster arrivals update single cards.
            if let Some(model) = &models.search {
                for (idx, item) in items.iter().enumerate() {
                    let changed = model
                        .row_data(idx)
                        .map(|old| poster_item_changed(&old, item))
                        .unwrap_or(true);
                    if changed {
                        model.set_row_data(idx, item.clone());
                    }
                }
            }
        } else {
            let model = Rc::new(VecModel::from(items));
            ui.set_search_items(ModelRc::from(model.clone()));
            models.search = Some(model);
            models.search_signature = signature;
        }
    });
    ui.set_search_query(query.into());
    ui.set_search_state(search_state);
    ui.set_search_note(note.into());
}

fn clear_search(ui: &PlayerWindow, state: &Shared) {
    {
        let mut s = state.lock().unwrap();
        s.search_generation += 1;
        s.search_query.clear();
        s.search_results.clear();
        s.search_state = LoadState::Empty;
        s.search_note.clear();
    }
    publish_search(ui, state);
}

/// Poster work for the current results on the shared scheduler
/// (same dedupe key as home, so a poster already queued/shown
/// there is never downloaded twice).
fn spawn_search_posters(state: Shared, generation: u64) {
    let candidates: Vec<(usize, String, String)> = {
        let s = state.lock().unwrap();
        if s.search_generation != generation {
            return;
        }
        s.search_results
            .iter()
            .enumerate()
            .filter(|(_, t)| !s.posters.contains_key(&t.key))
            .filter_map(|(idx, t)| {
                t.poster
                    .as_ref()
                    .map(|u| (idx, t.key.clone(), core::tmdb_resize(u, "w342")))
            })
            .collect()
    };
    let mut by_url: HashMap<String, usize> = HashMap::new();
    let mut jobs: Vec<(usize, String, Vec<String>)> = Vec::new();
    for (idx, key, url) in candidates {
        match by_url.get(&url) {
            Some(&i) => {
                if !jobs[i].2.contains(&key) {
                    jobs[i].2.push(key);
                }
                jobs[i].0 = jobs[i].0.min(idx);
            }
            None => {
                by_url.insert(url.clone(), jobs.len());
                jobs.push((idx, url, vec![key]));
            }
        }
    }
    for (idx, url, keys) in jobs {
        let state = state.clone();
        crate::poster_sched::submit(0, idx, format!("{url}|false"), move || {
            if state.lock().unwrap().search_generation != generation {
                return;
            }
            let dir = artwork_dir();
            let Some(img) = images::load_artwork(&dir, &url, 280, 420) else {
                return;
            };
            let mut s = state.lock().unwrap();
            if s.search_generation != generation {
                return;
            }
            for key in &keys {
                s.posters.insert(key.clone(), img.clone());
                poster_touch(&mut s, key);
                if !s.dirty_posters.contains(key) {
                    s.dirty_posters.push_back(key.clone());
                }
            }
            if s.posters.len() > MAX_POSTERS {
                let protected = protected_poster_keys(&s);
                while s.posters.len() > MAX_POSTERS {
                    match lru_victim(&s.poster_order, &protected) {
                        Some(old) => {
                            s.posters.remove(&old);
                            s.poster_order.remove(&old);
                            s.dirty_posters.retain(|k| k != &old);
                        }
                        None => break,
                    }
                }
            }
        });
    }
}

/// Fold the hits gathered so far into state and repaint. Called on
/// every addon arrival (finished=false) and once at the end
/// (finished=true: all replied, or the deadline passed).
#[allow(clippy::too_many_arguments)]
fn publish_search_progress(
    state: &Shared,
    weak: &slint::Weak<PlayerWindow>,
    generation: u64,
    gathered: &[(usize, usize, MetaPreview)],
    failures: usize,
    pending: usize,
    total: usize,
    library_ids: &[String],
    finished: bool,
) {
    // Stable order (catalog order, then position inside it) so
    // cards never jump around as later addons land.
    let mut sorted: Vec<(usize, usize, MetaPreview)> = gathered.to_vec();
    sorted.sort_by_key(|(order, idx, _)| (*order, *idx));
    let previews: Vec<MetaPreview> = sorted.into_iter().map(|(_, _, p)| p).collect();
    let mut titles: Vec<Title> = core::dedupe_search_results(previews)
        .iter()
        .map(|p| Title::from_preview(p, library_ids))
        .collect();
    titles.truncate(MAX_SEARCH_RESULTS);
    {
        let mut s = state.lock().unwrap();
        if s.search_generation != generation {
            return;
        }
        // Results must be openable: enter the title map, filling
        // only what an existing (home/library) copy lacks.
        for title in &titles {
            match s.titles.get_mut(&title.key) {
                Some(existing) => {
                    if existing.poster.is_none() {
                        existing.poster = title.poster.clone();
                    }
                    if existing.background.is_none() {
                        existing.background = title.background.clone();
                    }
                    if existing.logo.is_none() {
                        existing.logo = title.logo.clone();
                    }
                    if existing.overview.is_empty() {
                        existing.overview = title.overview.clone();
                    }
                    if existing.year.is_empty() {
                        existing.year = title.year.clone();
                    }
                    if existing.rating.is_none() {
                        existing.rating = title.rating;
                    }
                    if existing.genres.is_empty() {
                        existing.genres = title.genres.clone();
                    }
                }
                None => {
                    s.titles.insert(title.key.clone(), title.clone());
                }
            }
        }
        let count = titles.len();
        s.search_results = titles;
        if !finished {
            s.search_state = LoadState::Loading;
            s.search_note = format!("جارٍ البحث في الإضافات… (متبقٍّ {pending} من {total})");
        } else if count > 0 {
            s.search_state = LoadState::Ready;
            s.search_note = if failures > 0 || pending > 0 {
                format!("النتائج: {count} • تعذّر رد بعض الإضافات، تُعرض النتائج المتاحة")
            } else {
                format!("النتائج: {count}")
            };
        } else if total - pending - failures > 0 {
            // Some addons answered with nothing; the rest failed or
            // timed out — empty, but say so honestly.
            s.search_state = LoadState::Empty;
            s.search_note = if failures > 0 || pending > 0 {
                "لا نتائج من الإضافات التي ردّت • تعذّر رد الباقي".into()
            } else {
                String::new()
            };
        } else {
            s.search_state = LoadState::Error;
            s.search_note =
                "تعذّر البحث في الإضافات. تحقق من الاتصال ثم حاول مجددًا".into();
        }
    }
    let state2 = state.clone();
    let weak2 = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if state2.lock().unwrap().search_generation != generation {
            return;
        }
        if let Some(ui) = weak2.upgrade() {
            publish_search(&ui, &state2);
        }
        spawn_search_posters(state2, generation);
    });
}

fn run_search(ui: &PlayerWindow, state: &Shared, query: &str) {
    let query = query.trim().to_string();
    if query.is_empty() {
        clear_search(ui, state);
        return;
    }
    let (generation, addons, library_ids) = {
        let mut s = state.lock().unwrap();
        s.search_generation += 1;
        s.search_query = query.clone();
        s.search_results.clear();
        s.search_state = LoadState::Loading;
        s.search_note = "جارٍ البحث في الإضافات…".into();
        (
            s.search_generation,
            s.addons.clone(),
            s.library.iter().map(|i| i.content_id.clone()).collect::<Vec<_>>(),
        )
    };
    publish_search(ui, state);
    let mut selections = core::select_search_catalogs(&addons);
    selections.truncate(MAX_SEARCH_CATALOGS);
    if selections.is_empty() {
        let mut s = state.lock().unwrap();
        if s.search_generation == generation {
            s.search_state = LoadState::Error;
            s.search_note = if addons.is_empty() {
                "لم تُزامَن الإضافات بعد — يُنتظر اكتمال المزامنة ثم تُعاد المحاولة".into()
            } else {
                "لا توجد إضافة لديها كتالوج بحث".into()
            };
        }
        drop(s);
        publish_search(ui, state);
        return;
    }
    let total = selections.len();
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let (tx, rx) =
            std::sync::mpsc::channel::<(usize, Result<Vec<MetaPreview>, CoreError>)>();
        for (order, (addon_index, decl)) in selections.into_iter().enumerate() {
            let addon = addons[addon_index].clone();
            let tx = tx.clone();
            let query = query.clone();
            std::thread::spawn(move || {
                let result = core::fetch_catalog_timeout(
                    &addon,
                    &decl,
                    0,
                    Some(("search", &query)),
                    SEARCH_CATALOG_TIMEOUT_SECS,
                )
                .map(|mut items| {
                    // Some addons omit `type` in metas; the catalog
                    // kind is the truth for those.
                    for item in &mut items {
                        if item.kind.is_empty() {
                            item.kind = decl.kind.clone();
                        }
                    }
                    items.truncate(MAX_SEARCH_PER_CATALOG);
                    items
                });
                let _ = tx.send((order, result));
            });
        }
        drop(tx);
        let deadline = Instant::now() + SEARCH_DEADLINE;
        let mut gathered: Vec<(usize, usize, MetaPreview)> = Vec::new();
        let mut failures = 0usize;
        let mut pending = total;
        while pending > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match rx.recv_timeout(remaining) {
                Ok((order, result)) => {
                    pending -= 1;
                    match result {
                        Ok(items) => gathered.extend(
                            items.into_iter().enumerate().map(|(idx, p)| (order, idx, p)),
                        ),
                        Err(_) => failures += 1,
                    }
                    if state.lock().unwrap().search_generation != generation {
                        return; // superseded / profile switched
                    }
                    publish_search_progress(
                        &state,
                        &weak,
                        generation,
                        &gathered,
                        failures,
                        pending,
                        total,
                        &library_ids,
                        pending == 0,
                    );
                }
                // Deadline (or every sender gone): settle with
                // whatever arrived; late replies die with the channel.
                Err(_) => break,
            }
        }
        if pending > 0 {
            publish_search_progress(
                &state,
                &weak,
                generation,
                &gathered,
                failures,
                pending,
                total,
                &library_ids,
                true,
            );
        }
    });
}

fn open_title(ui: &PlayerWindow, state: &Shared, key: &str) {
    open_title_inner(ui, state, key, true);
}

fn open_title_inner(ui: &PlayerWindow, state: &Shared, key: &str, push: bool) {
    let title = state.lock().unwrap().titles.get(key).cloned();
    let Some(title) = title else { return };
    let started = Instant::now();
    let generation = {
        let mut s = state.lock().unwrap();
        s.title_key = Some(key.to_string());
        s.title_detail = None;
        s.title_generation += 1;
        s.title_details = None;
        s.title_ratings = RatingSet::default();
        s.title_collection.clear();
        s.title_seasons_data.clear();
        s.title_images.clear();
        s.title_images_dirty = false;
        s.title_media.clear();
        s.details_note = "جارٍ جلب تفاصيل العمل…".into();
        s.season_ratings_spawned_gen = 0;
        s.title_generation
    };
    crate::perf::mark("title-preview");
    // Preview instantly: no Loading screen blocking the page.
    ui.set_title_state(LoadState::Ready);
    ui.set_title_sources(ModelRc::new(VecModel::from(Vec::<SourceItem>::new())));
    ui.set_sources_open(false);
    ui.set_sources_pending(0);
    ui.set_sources_state(LoadState::Loading);
    ui.set_sources_note(if title.kind == "series" {
        "اختر حلقة لجلب مصادرها".into()
    } else {
        "".into()
    });
    if push {
        set_screen_key(ui, state, Screen::Title, key);
    } else {
        ui.set_screen(Screen::Title);
    }
    publish_title_sections(ui, state);
    if title.kind != "series" {
        fetch_sources(state.clone(), ui.as_weak(), title.kind.clone(), title.id.clone(), false);
    }
    focus_title(ui, state, key);

    // Addon meta (seasons/cast line) in parallel with TMDB details.
    {
        let state2 = state.clone();
        let weak = ui.as_weak();
        let title2 = title.clone();
        std::thread::spawn(move || {
            let addons = state2.lock().unwrap().addons.clone();
            match core::fetch_meta(&addons, &title2.kind, &title2.id) {
                Ok(detail) => {
                    let seasons = build_seasons(&detail, &state2);
                    {
                        let mut s = state2.lock().unwrap();
                        if s.title_generation != generation {
                            return;
                        }
                        if let Some(existing) = s.titles.get_mut(&title2.key) {
                            let p = &detail.preview;
                            if !p.name.is_empty() {
                                existing.name = p.name.clone();
                            }
                            if p.background.is_some() {
                                existing.background = p.background.clone();
                            }
                            if p.logo.is_some() {
                                existing.logo = p.logo.clone();
                            }
                            if existing.overview.is_empty() {
                                if let Some(desc) = &p.description {
                                    existing.overview = desc.clone();
                                }
                            }
                        }
                        s.title_detail = Some(detail);
                        s.title_seasons_data = seasons;
                    }
                    crate::perf::mark(&format!(
                        "title-meta {}ms",
                        started.elapsed().as_millis()
                    ));
                    let state3 = state2.clone();
                    let weak2 = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if state3.lock().unwrap().title_generation != generation {
                            return;
                        }
                        if let Some(ui) = weak2.upgrade() {
                            publish_title_sections(&ui, &state3);
                        }
                    });
                    maybe_spawn_season_ratings(state2, weak, generation, started);
                }
                Err(_) => {
                    let state3 = state2.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        let mut s = state3.lock().unwrap();
                        if s.title_generation != generation {
                            return;
                        }
                        if s.title_details.is_none() && title2.overview.is_empty() {
                            s.details_note =
                                "تعذّر جلب بيانات الإضافات لهذا العمل — جرّب الرجوع وإعادة الفتح".into();
                        }
                        drop(s);
                        if let Some(ui) = weak.upgrade() {
                            publish_title_sections(&ui, &state3);
                        }
                    });
                }
            }
        });
    }
    spawn_title_details(state.clone(), ui.as_weak(), title, generation, started);
}

fn spawn_title_details(
    state: Shared,
    weak: slint::Weak<PlayerWindow>,
    title: Title,
    generation: u64,
    started: Instant,
) {
    std::thread::spawn(move || {
        let Some(tmdb_key) = secret_slot("tmdb") else {
            // No key: TMDB sections hide, addon cast line remains,
            // ratings still try MDBList/OMDb with the imdb id.
            {
                let mut s = state.lock().unwrap();
                if s.title_generation != generation {
                    return;
                }
                s.details_note =
                    "بدون مفتاح TMDB تُخفى أقسام الطاقم والوسائط والمشابهات — أضفه من الإعدادات (اختياري)".into();
            }
            let state2 = state.clone();
            let weak2 = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if state2.lock().unwrap().title_generation != generation {
                    return;
                }
                if let Some(ui) = weak2.upgrade() {
                    publish_title_sections(&ui, &state2);
                }
            });
            if title.id.starts_with("tt") {
                let imdb = title.id.clone();
                spawn_title_ratings(state, weak, title, generation, imdb, 0.0, started);
            }
            return;
        };
        let mut id_cache = state.lock().unwrap().tmdb_id_cache.clone();
        let result = details::tmdb_details(&tmdb_key, &title.kind, &title.id, &mut id_cache);
        state.lock().unwrap().tmdb_id_cache = id_cache;
        match result {
            Ok(details) => {
                let imdb_id = if !details.imdb_id.is_empty() {
                    details.imdb_id.clone()
                } else if title.id.starts_with("tt") {
                    title.id.clone()
                } else {
                    String::new()
                };
                let tmdb_vote = details.vote_average;
                let collection_id = details.collection.as_ref().map(|(id, _)| *id);
                {
                    let mut s = state.lock().unwrap();
                    if s.title_generation != generation {
                        return;
                    }
                    // Similar/recommended/collection titles enter the
                    // title map before any tap can happen.
                    let library_ids: Vec<String> =
                        s.library.iter().map(|i| i.content_id.clone()).collect();
                    for t in details.similar.iter().chain(details.recommendations.iter()) {
                        let converted = Title::from_tmdb(t, &library_ids);
                        s.titles.entry(converted.key.clone()).or_insert(converted);
                    }
                    // Media centre: backdrops, posters, logos.
                    let mut media: Vec<(String, String, String)> = Vec::new();
                    for url in &details.backdrops {
                        media.push((
                            core::tmdb_resize(url, "w1280"),
                            "خلفية".into(),
                            url.clone(),
                        ));
                    }
                    for url in &details.posters {
                        media.push((
                            core::tmdb_resize(url, "w780"),
                            "ملصق".into(),
                            url.clone(),
                        ));
                    }
                    for url in &details.logos {
                        media.push((url.clone(), "شعار".into(), url.clone()));
                    }
                    s.title_media = media;
                    s.title_details = Some(details);
                    s.details_note.clear();
                }
                crate::perf::mark(&format!(
                    "title-details {}ms",
                    started.elapsed().as_millis()
                ));
                let state2 = state.clone();
                let weak2 = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if state2.lock().unwrap().title_generation != generation {
                        return;
                    }
                    if let Some(ui) = weak2.upgrade() {
                        publish_title_sections(&ui, &state2);
                    }
                });
                if !imdb_id.is_empty() || tmdb_vote > 0.0 {
                    spawn_title_ratings(
                        state.clone(), weak.clone(), title.clone(), generation,
                        imdb_id, tmdb_vote, started,
                    );
                }
                if let Some(collection_id) = collection_id {
                    spawn_collection(state.clone(), weak.clone(), generation, collection_id);
                }
                maybe_spawn_season_ratings(state, weak, generation, started);
            }
            Err(e) => {
                {
                    let mut s = state.lock().unwrap();
                    if s.title_generation != generation {
                        return;
                    }
                    s.details_note = match e {
                        CoreError::RateLimited { .. } => {
                            "TMDB يطلب التمهل الآن — تُخفى أقسامه مؤقتًا".into()
                        }
                        CoreError::SessionInvalid => {
                            "مفتاح TMDB غير صالح — حدّثه من الإعدادات".into()
                        }
                        _ => "تعذّر جلب تفاصيل TMDB — تُعرض بيانات الإضافات".into(),
                    };
                }
                let state2 = state.clone();
                let weak2 = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if state2.lock().unwrap().title_generation != generation {
                        return;
                    }
                    if let Some(ui) = weak2.upgrade() {
                        publish_title_sections(&ui, &state2);
                    }
                });
                if title.id.starts_with("tt") {
                    spawn_title_ratings(state, weak, title.clone(), generation, title.id.clone(), 0.0, started);
                }
            }
        }
    });
}

fn spawn_collection(state: Shared, weak: slint::Weak<PlayerWindow>, generation: u64, collection_id: i64) {
    std::thread::spawn(move || {
        let Some(tmdb_key) = secret_slot("tmdb") else { return };
        let Ok(parts) = details::tmdb_collection(&tmdb_key, collection_id) else {
            return;
        };
        {
            let mut s = state.lock().unwrap();
            if s.title_generation != generation {
                return;
            }
            let library_ids: Vec<String> =
                s.library.iter().map(|i| i.content_id.clone()).collect();
            let titles: Vec<Title> =
                parts.iter().map(|t| Title::from_tmdb(t, &library_ids)).collect();
            for t in &titles {
                s.titles.entry(t.key.clone()).or_insert_with(|| t.clone());
            }
            s.title_collection = titles;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if state.lock().unwrap().title_generation != generation {
                return;
            }
            if let Some(ui) = weak.upgrade() {
                publish_title_sections(&ui, &state);
            }
        });
    });
}

fn spawn_title_ratings(
    state: Shared,
    weak: slint::Weak<PlayerWindow>,
    title: Title,
    generation: u64,
    imdb_id: String,
    tmdb_vote: f64,
    started: Instant,
) {
    std::thread::spawn(move || {
        // Disk cache TTL 7 days (cache dir; ratings are public data).
        let cache_path = crate::store::sibling(&artwork_dir(), "ratings-cache.json");
        let mut cache: HashMap<String, (i64, RatingSet)> =
            crate::store::load_json(&cache_path).unwrap_or_default();
        let cached = if imdb_id.is_empty() {
            None
        } else {
            cache
                .get(&imdb_id)
                .filter(|(saved_at, _)| core::now_unix() - saved_at < 7 * 24 * 3600)
                .map(|(_, r)| r.clone())
        };
        let (mut ratings, rate_limited) = match cached {
            Some(ratings) => (ratings, false),
            None => {
                let mdblist_key = secret_slot("mdblist");
                let omdb_key = secret_slot("omdb");
                if mdblist_key.is_none() && omdb_key.is_none() && tmdb_vote <= 0.0 {
                    return; // nothing configured: chips stay hidden
                }
                let (ratings, limited) = details::fetch_ratings(
                    mdblist_key.as_ref(),
                    omdb_key.as_ref(),
                    &title.kind,
                    &imdb_id,
                    tmdb_vote,
                );
                if !imdb_id.is_empty() && !ratings.is_empty() && !limited {
                    cache.insert(imdb_id.clone(), (core::now_unix(), ratings.clone()));
                    crate::store::save_json_atomic(&cache_path, &cache);
                }
                (ratings, limited)
            }
        };
        if ratings.tmdb.is_none() && tmdb_vote > 0.0 {
            ratings.tmdb = Some(format!("{tmdb_vote:.1}"));
        }
        {
            let mut s = state.lock().unwrap();
            if s.title_generation != generation {
                return;
            }
            if rate_limited {
                // 429: hide the section, say so honestly, no retry loop.
                s.details_note =
                    "خدمة التقييمات تطلب التمهل الآن — تُخفى التقييمات مؤقتًا".into();
            } else {
                s.title_ratings = ratings;
            }
        }
        crate::perf::mark(&format!(
            "title-ratings {}ms",
            started.elapsed().as_millis()
        ));
        let _ = slint::invoke_from_event_loop(move || {
            if state.lock().unwrap().title_generation != generation {
                return;
            }
            if let Some(ui) = weak.upgrade() {
                publish_title_sections(&ui, &state);
            }
        });
    });
}

/// Season/episode TMDB ratings: lazy parallel per season, disk
/// cached 7 days, applied onto the addon episode list. Filler
/// badges stay hidden: no reliable filler source is wired, and we
/// never invent one.
fn maybe_spawn_season_ratings(
    state: Shared,
    weak: slint::Weak<PlayerWindow>,
    generation: u64,
    started: Instant,
) {
    let (tv_id, season_numbers) = {
        let mut s = state.lock().unwrap();
        if s.title_generation != generation
            || s.season_ratings_spawned_gen == generation
        {
            return;
        }
        let (tmdb_kind, tmdb_id) = match &s.title_details {
            Some(d) => (d.tmdb_kind.clone(), d.tmdb_id),
            None => return,
        };
        if tmdb_kind != "tv" || s.title_seasons_data.is_empty() {
            return;
        }
        s.season_ratings_spawned_gen = generation;
        let seasons: Vec<u32> = s
            .title_seasons_data
            .iter()
            .filter_map(|g| g.season_number)
            .take(16)
            .collect();
        (tmdb_id, seasons)
    };
    if season_numbers.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let Some(tmdb_key) = secret_slot("tmdb") else { return };
        let cache_path = crate::store::sibling(&artwork_dir(), "season-ratings.json");
        let cache: std::sync::Arc<Mutex<HashMap<String, (i64, Vec<details::EpisodeRating>)>>> =
            std::sync::Arc::new(Mutex::new(
                crate::store::load_json(&cache_path).unwrap_or_default(),
            ));
        let mut handles = Vec::new();
        for season in season_numbers {
            let state = state.clone();
            let weak = weak.clone();
            let cache = cache.clone();
            let key = Secret::new(tmdb_key.expose().to_string());
            handles.push(std::thread::spawn(move || {
                let cache_key = format!("{tv_id}:{season}");
                let cached = cache
                    .lock()
                    .unwrap()
                    .get(&cache_key)
                    .filter(|(saved_at, _)| core::now_unix() - saved_at < 7 * 24 * 3600)
                    .map(|(_, eps)| eps.clone());
                let episodes = match cached {
                    Some(eps) => eps,
                    None => match details::tmdb_season(&key, tv_id, season) {
                        Ok(eps) => {
                            cache
                                .lock()
                                .unwrap()
                                .insert(cache_key, (core::now_unix(), eps.clone()));
                            eps
                        }
                        Err(_) => return,
                    },
                };
                {
                    let mut s = state.lock().unwrap();
                    if s.title_generation != generation {
                        return;
                    }
                    // Season rating from details seasons list.
                    let season_vote = s
                        .title_details
                        .as_ref()
                        .and_then(|d| {
                            d.seasons
                                .iter()
                                .find(|(n, _, _, _)| *n == season)
                                .map(|(_, _, vote, _)| *vote)
                        })
                        .unwrap_or(0.0);
                    for group in s.title_seasons_data.iter_mut() {
                        if group.season_number != Some(season) {
                            continue;
                        }
                        if season_vote > 0.0 {
                            group.rating_label = format!("TMDB {season_vote:.1}");
                        }
                        for ep in group.episodes.iter_mut() {
                            if let Some(rated) = episodes
                                .iter()
                                .find(|e| Some(e.episode) == ep.episode_number)
                            {
                                if rated.vote > 0.0 {
                                    ep.rating_label = format!("★ {:.1}", rated.vote);
                                }
                                if ep.still_url.is_none() {
                                    ep.still_url = rated.still.clone();
                                }
                                if ep.overview.is_empty() && !rated.overview.is_empty() {
                                    ep.overview = rated.overview.clone();
                                }
                                if ep.meta_line.is_empty() && rated.runtime_min > 0 {
                                    ep.meta_line = format_runtime(rated.runtime_min);
                                }
                            }
                        }
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if state.lock().unwrap().title_generation != generation {
                        return;
                    }
                    if let Some(ui) = weak.upgrade() {
                        publish_title_sections(&ui, &state);
                    }
                });
            }));
        }
        for handle in handles {
            let _ = handle.join();
        }
        let cache = cache.lock().unwrap().clone();
        crate::store::save_json_atomic(&cache_path, &cache);
        crate::perf::mark(&format!(
            "title-seasons {}ms",
            started.elapsed().as_millis()
        ));
    });
}

struct EpisodeData {
    id: String,
    episode_number: Option<u32>,
    number_label: String,
    title: String,
    meta_line: String,
    overview: String,
    still_url: Option<String>,
    progress: f32,
    rating_label: String,
    filler_label: String,
}
struct SeasonData {
    id: String,
    season_number: Option<u32>,
    title: String,
    rating_label: String,
    episodes: Vec<EpisodeData>,
}

/// Build season groups from addon meta WITHOUT loading stills
/// synchronously (the old 30-still sync load blocked the page):
/// still URLs ride along and load via poster_sched at publish.
fn build_seasons(detail: &MetaDetail, state: &Shared) -> Vec<SeasonData> {
    let progress = state.lock().unwrap().progress.clone();
    let mut groups = Vec::new();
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
            let mut meta_parts: Vec<String> = Vec::new();
            if let Some(released) = &ep.released {
                meta_parts.push(released.chars().take(10).collect());
            }
            if let Some(runtime) = &ep.runtime {
                meta_parts.push(runtime.clone());
            }
            items.push(EpisodeData {
                id: ep.id.clone(),
                episode_number: ep.episode,
                number_label: ep
                    .episode
                    .map(|e| format!("الحلقة {e}"))
                    .unwrap_or_default(),
                title: ep.title.clone(),
                meta_line: meta_parts.join(" • "),
                overview: ep.overview.clone().unwrap_or_default(),
                still_url: ep
                    .thumbnail
                    .as_ref()
                    .map(|u| core::tmdb_resize(u, "w300")),
                progress: record.map(|r| r.fraction()).unwrap_or(-1.0),
                rating_label: String::new(),
                filler_label: String::new(),
            });
        }
        groups.push(SeasonData {
            id: format!("season-{}", season.map(|s| s.to_string()).unwrap_or_else(|| "x".into())),
            season_number: season,
            title,
            rating_label: String::new(),
            episodes: items,
        });
    }
    groups
}

fn open_actor_company(ui: &PlayerWindow, state: &Shared, key: &str, push: bool) {
    let Some((kind, id_text)) = key.split_once(':') else { return };
    let Ok(id) = id_text.parse::<i64>() else { return };
    let screen = if kind == "actor" { Screen::Actor } else { Screen::Company };
    let generation = {
        let mut s = state.lock().unwrap();
        s.detail_generation += 1;
        s.detail_key = key.to_string();
        s.detail_title = "جارٍ التحميل…".into();
        s.detail_subtitle.clear();
        s.detail_overview.clear();
        s.detail_image_url = None;
        s.detail_link_url.clear();
        s.detail_items.clear();
        s.detail_state = LoadState::Loading;
        s.detail_generation
    };
    if push {
        set_screen_key(ui, state, screen, key);
    } else {
        ui.set_screen(screen);
    }
    publish_detail(ui, state);
    let state = state.clone();
    let weak = ui.as_weak();
    let kind = kind.to_string();
    std::thread::spawn(move || {
        let Some(tmdb_key) = secret_slot("tmdb") else {
            let mut s = state.lock().unwrap();
            if s.detail_generation == generation {
                s.detail_state = LoadState::Error;
                s.detail_title = "يلزم مفتاح TMDB لهذه الصفحة".into();
            }
            drop(s);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    publish_detail(&ui, &state);
                }
            });
            return;
        };
        let result: Result<
            (String, String, String, Option<String>, String, Vec<TmdbTitle>),
            CoreError,
        > = if kind == "actor" {
            details::tmdb_person(&tmdb_key, id).map(|p| {
                let mut subtitle_parts = Vec::new();
                if !p.department.is_empty() {
                    subtitle_parts.push(match p.department.as_str() {
                        "Acting" => "تمثيل".to_string(),
                        "Directing" => "إخراج".to_string(),
                        "Writing" => "كتابة".to_string(),
                        other => other.to_string(),
                    });
                }
                if !p.birthday.is_empty() {
                    subtitle_parts.push(format!("وُلد: {}", p.birthday));
                }
                if !p.deathday.is_empty() {
                    subtitle_parts.push(format!("توفي: {}", p.deathday));
                }
                if !p.place_of_birth.is_empty() {
                    subtitle_parts.push(p.place_of_birth.clone());
                }
                (
                    p.name,
                    subtitle_parts.join(" • "),
                    p.biography,
                    p.profile,
                    String::new(),
                    p.known_for,
                )
            })
        } else {
            details::tmdb_company(&tmdb_key, id, kind == "network").map(|c| {
                (
                    c.name,
                    c.origin,
                    c.description,
                    c.logo,
                    c.homepage,
                    c.titles,
                )
            })
        };
        {
            let mut s = state.lock().unwrap();
            if s.detail_generation != generation {
                return;
            }
            match result {
                Ok((name, subtitle, overview, image, link, titles)) => {
                    let library_ids: Vec<String> =
                        s.library.iter().map(|i| i.content_id.clone()).collect();
                    let converted: Vec<Title> = titles
                        .iter()
                        .map(|t| Title::from_tmdb(t, &library_ids))
                        .collect();
                    for t in &converted {
                        s.titles.entry(t.key.clone()).or_insert_with(|| t.clone());
                    }
                    s.detail_title = name;
                    s.detail_subtitle = subtitle;
                    s.detail_overview = overview;
                    s.detail_image_url = image;
                    s.detail_link_url = link;
                    s.detail_items = converted;
                    s.detail_state = LoadState::Ready;
                }
                Err(_) => {
                    s.detail_state = LoadState::Error;
                    s.detail_title = "تعذّر تحميل الصفحة".into();
                }
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if state.lock().unwrap().detail_generation != generation {
                return;
            }
            if let Some(ui) = weak.upgrade() {
                publish_detail(&ui, &state);
            }
        });
    });
}

fn open_viewer(ui: &PlayerWindow, state: &Shared, index: usize) {
    {
        let mut s = state.lock().unwrap();
        if s.title_media.is_empty() {
            return;
        }
        s.viewer_items = s
            .title_media
            .iter()
            .map(|(full, caption, _)| (full.clone(), caption.clone()))
            .collect();
        s.viewer_index = index.min(s.viewer_items.len() - 1);
    }
    set_screen_key(ui, state, Screen::Viewer, &index.to_string());
    publish_viewer(ui, state);
}

/// Update this title's local data and persist (atomic, files_dir).
fn update_title_local<F: FnOnce(&mut LocalTitleData)>(state: &Shared, update: F) {
    let (profile_index, map) = {
        let mut s = state.lock().unwrap();
        let Some(key) = s.title_key.clone() else { return };
        let entry = s.title_local_map.entry(key).or_default();
        update(entry);
        entry.updated = core::now_unix();
        (
            s.profile.as_ref().map(|p| p.profile_index).unwrap_or(0),
            s.title_local_map.clone(),
        )
    };
    std::thread::spawn(move || save_local_title_map(profile_index, &map));
}

fn tap_title(ui: &PlayerWindow, state: &Shared, key: &str) {
    let focused = state.lock().unwrap().focused_key.clone();
    if focused.as_deref() == Some(key) {
        open_title(ui, state, key);
    } else {
        focus_title(ui, state, key);
    }
}

// ---------------------------------------------------- frame stats
// Scroll frame intervals measured with the rendering notifier
// (same mechanism as the Phase 0a bench HUD), shown in Settings
// diagnostics and written to breadcrumbs for export.

static FRAME_INTERVALS_MS: Mutex<VecDeque<f64>> = Mutex::new(VecDeque::new());
static LAST_FRAME_AT: Mutex<Option<Instant>> = Mutex::new(None);

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() as f64 * q) as usize).min(sorted.len() - 1)]
}

fn frame_stats() -> (usize, f64, f64) {
    let times = FRAME_INTERVALS_MS.lock().unwrap();
    let mut sorted: Vec<f64> = times.iter().copied().collect();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    (sorted.len(), percentile(&sorted, 0.50), percentile(&sorted, 0.95))
}

fn frame_stats_line() -> String {
    let (count, p50, p95) = frame_stats();
    if count == 0 {
        "إطارات التمرير: لا عيّنات بعد — مرّر في الرئيسية أو المكتبة".into()
    } else {
        format!(
            "إطارات التمرير: p50 {p50:.1}ms • p95 {p95:.1}ms • عيّنات {count}"
        )
    }
}

// ------------------------------------------------------------- main UI

/// VALLEY SHADOWS plates (owner-approved): ten valley scenes behind
/// every shell screen, 20s hold + 7s dissolve, two decoded layers
/// only. Decode happens on this worker thread, never the UI thread.
const VALLEY_PLATES: [&[u8]; 10] = [
    include_bytes!("../assets/valley/01-moon-river.webp"),
    include_bytes!("../assets/valley/02-mist-sea.webp"),
    include_bytes!("../assets/valley/03-riverbank.webp"),
    include_bytes!("../assets/valley/04-pre-dawn.webp"),
    include_bytes!("../assets/valley/05-gorge.webp"),
    include_bytes!("../assets/valley/06-river-close.webp"),
    include_bytes!("../assets/valley/07-mist-crests.webp"),
    include_bytes!("../assets/valley/08-river-gold.webp"),
    include_bytes!("../assets/valley/09-dawn-ridges.webp"),
    include_bytes!("../assets/valley/10-gorge-depth.webp"),
];

fn spawn_valley_plates(weak: slint::Weak<PlayerWindow>) {
    std::thread::spawn(move || {
        let mut index = 0usize;
        let mut front_a = true;
        loop {
            let Some(img) = images::decode_bucket(VALLEY_PLATES[index], 1600, 1000) else {
                index = (index + 1) % VALLEY_PLATES.len();
                continue;
            };
            let weak2 = weak.clone();
            let front = front_a;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak2.upgrade() {
                    if front { ui.set_valley_a(img.to_slint()); } else { ui.set_valley_b(img.to_slint()); }
                    ui.set_valley_front_a(front);
                    ui.set_valley_fade(0.0);
                }
            });
            std::thread::sleep(Duration::from_secs(20));
            // Pre-decode the next plate into the back layer, then
            // dissolve over 7s (Slint animates valley-fade).
            let next = (index + 1) % VALLEY_PLATES.len();
            let Some(next_img) = images::decode_bucket(VALLEY_PLATES[next], 1600, 1000) else {
                index = next;
                continue;
            };
            let weak3 = weak.clone();
            let front = front_a;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak3.upgrade() {
                    if front { ui.set_valley_b(next_img.to_slint()); } else { ui.set_valley_a(next_img.to_slint()); }
                    ui.set_valley_fade(1.0);
                }
            });
            std::thread::sleep(Duration::from_secs(7));
            index = next;
            front_a = !front_a;
        }
    });
}

pub fn run_player() {
    crate::perf::mark("app-start");
    bridge::stage("player-run-ui-start");
    let ui = PlayerWindow::new().expect("failed to create PlayerWindow");
    let state: Shared = Arc::new(Mutex::new(AppState::default()));

    let icon = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        include_bytes!("../assets/ember-icon-256.rgba"),
        256,
        256,
    );
    ui.set_splash_icon(slint::Image::from_rgba8(icon));
    spawn_valley_plates(ui.as_weak());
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

    // Scroll frame-interval measurement (rendering notifier, as in
    // the bench). Only intervals while scrolling recently count;
    // idle gaps between redraws are not frame times.
    {
        // Render thread never locks AppState (Claude batch B):
        // scroll state is an atomic perf-clock timestamp.
        let _ = ui.window().set_rendering_notifier(move |render_state, _api| {
            if !matches!(render_state, slint::RenderingState::BeforeRendering) {
                return;
            }
            let now = Instant::now();
            let previous = LAST_FRAME_AT.lock().unwrap().replace(now);
            let Some(previous) = previous else { return };
            let interval_ms = now.duration_since(previous).as_secs_f64() * 1000.0;
            if !(1.0..=100.0).contains(&interval_ms) {
                return;
            }
            let scrolling = scrolling_recently(Duration::from_millis(600));
            if scrolling {
                let mut times = FRAME_INTERVALS_MS.lock().unwrap();
                times.push_back(interval_ms);
                while times.len() > 600 {
                    times.pop_front();
                }
            }
        });
    }

    // Poster arrivals (per-card, batched, deferred while scrolling)
    // + poster cycle timer. 120ms tick so work resumes ~220ms after
    // scrolling stops instead of up to 500ms later.
    let tick_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let mut ticks = 0u64;
        let mut last_breadcrumb_samples = 0usize;
        tick_timer.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
            ticks += 1;
            let Some(ui) = weak.upgrade() else { return };
            // Batch C opening state: ember overlay from source tap
            // until the player writes perf-playback.txt (first
            // frame), with an Arabic timeout reason after 30s.
            if ticks % 4 == 0 {
                let since = state.lock().unwrap().opening_since_ms;
                if since > 0 {
                    let now = epoch_ms();
                    let first_frame_at = bridge::files_dir_path()
                        .and_then(|d| std::fs::metadata(d.join("perf-playback.txt")).ok())
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    if first_frame_at >= since {
                        FIRST_FRAME_TAP_MS.store(now - since, Ordering::SeqCst);
                        crate::perf::mark("first-frame");
                        state.lock().unwrap().opening_since_ms = 0;
                        ui.set_opening_visible(false);
                        ui.set_opening_timed_out(false);
                    } else if now - since > 30_000 {
                        ui.set_opening_visible(true);
                        ui.set_opening_timed_out(true);
                        ui.set_opening_status(
                            "تجاوز الفتح مهلة ٣٠ ثانية — لم يصل أول إطار؛ يُجرَّب مصدر آخر".into(),
                        );
                    } else {
                        ui.set_opening_visible(true);
                        ui.set_opening_timed_out(false);
                        ui.set_opening_status(
                            format!("يُفتح المصدر… {} ث", (now - since) / 1000).into(),
                        );
                    }
                }
            }
            let scrolling = scrolling_recently(SCROLL_QUIET);
            if matches!(ui.get_screen(), Screen::Home | Screen::Library | Screen::Search) {
                // Ordered arrivals applied immediately, even mid-fling.
                apply_dirty_posters(&state, 128);
            }
            // Title-page section images arrived via poster_sched.
            if matches!(
                ui.get_screen(),
                Screen::Title | Screen::Actor | Screen::Company | Screen::Viewer
            ) {
                let dirty = {
                    let mut s = state.lock().unwrap();
                    let dirty = s.title_images_dirty;
                    s.title_images_dirty = false;
                    dirty
                };
                if dirty {
                    match ui.get_screen() {
                        Screen::Title => publish_title_sections(&ui, &state),
                        Screen::Actor | Screen::Company => publish_detail(&ui, &state),
                        Screen::Viewer => publish_viewer(&ui, &state),
                        _ => {}
                    }
                }
            }
            // Frame stats: live in Settings, breadcrumb every ~10s
            // when new scroll samples arrived (exportable log).
            if ticks % 100 == 0 && ui.get_screen() == Screen::Settings {
                ui.set_settings_perf_report(perf_report(&state).into());
                ui.set_settings_frame_stats(frame_stats_line().into());
    ui.set_settings_sources_diag(state.lock().unwrap().sources_diag.clone().into());
            }
            // Per-playlist auto-refresh: saved data paints first,
            // the network leg runs only when the interval is due.
            if ticks % 12_000 == 0 && ui.get_screen() == Screen::Live {
                if state.lock().unwrap().prefs.live_enabled {
                    refresh_live_mode(&ui, &state, false);
                }
            }
            if ticks % 20 == 0 {
                if let Some(next_id) = bridge::take_next_episode_request() {
                    if let Some(episode_id) = next_id.strip_prefix("vod:") {
                        if !episode_id.is_empty() {
                            play_vod_episode(&state, episode_id);
                        }
                    } else {
                        ui.set_sources_state(LoadState::Loading);
                        ui.set_sources_note("جارٍ جلب مصادر الحلقة القادمة…".into());
                        fetch_sources(
                            state.clone(),
                            ui.as_weak(),
                            "series".into(),
                            next_id,
                            true,
                        );
                    }
                }
            }
            if ticks % 200 == 0 {
                let (count, _, _) = frame_stats();
                if count > 0 && count != last_breadcrumb_samples {
                    last_breadcrumb_samples = count;
                    bridge::stage(&format!("frame-stats {}", frame_stats_line()));
                }
            }
            // Cycle every ~4s, paused while scrolling (resume
            // 220ms after stop) / title open.
            if ticks % 80 == 0 && ui.get_screen() == Screen::Home {
                let next = {
                    let mut s = state.lock().unwrap();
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
        // Cache scan/evict in background: it used to block session
        // restore (and therefore first row) on a full directory walk.
        {
            let state_bg = state.clone();
            std::thread::spawn(move || {
                images::evict_to_budget(&artwork_dir());
                state_bg.lock().unwrap().cache_label = cache_size_label();
            });
        }
        // Secure-store slots in parallel (Keystore JNI each).
        let (config, session, prefs, tmdb_key, mdblist_key, omdb_key) =
            std::thread::scope(|scope| {
            let c = scope.spawn(|| {
                Some(load_slot_json("server").unwrap_or_else(ServerConfig::default_config))
            });
            let se = scope.spawn(|| load_slot_json::<Session>("session"));
            let pr = scope.spawn(|| load_slot_json::<Prefs>("prefs").unwrap_or_default());
            let tk = scope.spawn(|| {
                bridge::secure_store_get("tmdb")
                    .map(|b| Secret::new(String::from_utf8_lossy(&b).to_string()))
                    .filter(|k| !k.is_empty())
            });
            let mk = scope.spawn(|| {
                bridge::secure_store_get("mdblist")
                    .map(|b| Secret::new(String::from_utf8_lossy(&b).to_string()))
                    .filter(|k| !k.is_empty())
            });
            let ok = scope.spawn(|| {
                bridge::secure_store_get("omdb")
                    .map(|b| Secret::new(String::from_utf8_lossy(&b).to_string()))
                    .filter(|k| !k.is_empty())
            });
            (
                c.join().unwrap_or_else(|_| Some(ServerConfig::default_config())),
                se.join().unwrap_or(None),
                pr.join().unwrap_or_default(),
                tk.join().unwrap_or(None),
                mk.join().unwrap_or(None),
                ok.join().unwrap_or(None),
            )
        });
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
            if let Some(key) = &mdblist_key {
                s.mdblist_masked = key.masked_hint();
                s.mdblist_status = match prefs.mdblist_status.as_str() {
                    "valid" => TmdbState::Valid,
                    "invalid" => TmdbState::Invalid,
                    _ => TmdbState::Unreachable,
                };
            }
            if let Some(key) = &omdb_key {
                s.omdb_masked = key.masked_hint();
                s.omdb_status = match prefs.omdb_status.as_str() {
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
        // No separate validate RTT: ensure_fresh_session above plus
        // pull_profiles in after_login surface a dead session.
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

/// First (and usually only) sheet when adding a playlist: one paste.
/// An Xtream `get.php?username=…&password=…` link or a Stalker
/// portal+MAC paste finishes immediately in apply_text_result; only
/// a bare host/portal chains into the user/pass or MAC sheets, so
/// the wording promises exactly that.
fn request_iptv_url_edit(kind: &str) {
    bridge::set_secure_window(true);
    let (title, hint) = match kind {
        "xtream" => (
            "إضافة Xtream — الصق الرابط",
            "رابط get.php كاملًا، أو عنوان الخادم فقط",
        ),
        "stalker" => (
            "إضافة Stalker — الصق رابط البوابة",
            "رابط البوابة، ويمكن لصق عنوان MAC معه",
        ),
        "m3u" => (
            "إضافة M3U — الصق الرابط",
            "رابط القائمة، أو رابط Xtream get.php",
        ),
        _ => ("رابط القائمة / الخادم", "https://…"),
    };
    bridge::show_text_entry("iptv-url", title, "", "url", hint, "متابعة");
}

/// Masked identifier for summary notes: first character + bullets.
/// Never the whole username/MAC, never any password.
fn masked_hint(value: &str) -> String {
    match value.chars().next() {
        Some(first) => format!("{first}\u{2022}\u{2022}\u{2022}"),
        None => "\u{2022}\u{2022}\u{2022}".into(),
    }
}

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
        "mdblist-key" => {
            bridge::set_secure_window(true);
            bridge::show_text_entry(
                "mdblist-key",
                "مفتاح MDBList",
                &ui.get_mdblist_input(),
                "key",
                "الصق المفتاح هنا",
                "حفظ والتحقق",
            );
        }
        "omdb-key" => {
            bridge::set_secure_window(true);
            bridge::show_text_entry(
                "omdb-key",
                "مفتاح OMDb",
                &ui.get_omdb_input(),
                "key",
                "الصق المفتاح هنا",
                "حفظ والتحقق",
            );
        }
        // Generic fallback; the add buttons go through
        // request_iptv_url_edit for kind-specific wording.
        "iptv-url" => request_iptv_url_edit(""),
        "iptv-user" => {
            bridge::set_secure_window(true);
            bridge::show_text_entry("iptv-user", "اسم المستخدم", "", "text", "اسم المستخدم", "التالي");
        }
        "iptv-pass" => {
            bridge::set_secure_window(true);
            bridge::show_text_entry("iptv-pass", "كلمة المرور", "", "password", "كلمة المرور", "إضافة");
        }
        "iptv-mac" => {
            bridge::set_secure_window(true);
            bridge::show_text_entry("iptv-mac", "عنوان MAC", "", "text", "00:1A:79:…", "إضافة");
        }
        "live-search" => {
            bridge::show_text_entry("live-search", "بحث في القنوات", "", "search", "اسم القناة…", "بحث");
        }
        "global-search" => {
            bridge::show_text_entry(
                "global-search",
                "بحث شامل",
                &ui.get_search_query(),
                "search",
                "اسم فيلم أو مسلسل…",
                "بحث",
            );
        }
        "playlist-ua" => {
            bridge::show_text_entry(
                "playlist-ua",
                "User-Agent للقائمة (فارغ = الافتراضي)",
                "",
                "text",
                "Mozilla/5.0 …",
                "حفظ",
            );
        }
        "playlist-epg-url" => {
            bridge::set_secure_window(true);
            bridge::show_text_entry(
                "playlist-epg-url",
                "رابط دليل إضافي XMLTV (فارغ = بدون)",
                "",
                "url",
                "https://…/guide.xml",
                "حفظ",
            );
        }
        "title-note" => {
            bridge::show_text_entry(
                "title-note",
                "ملاحظتي عن العمل",
                &ui.get_title_note_text(),
                "text",
                "اكتب ملاحظتك…",
                "حفظ",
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
        if matches!(field_id, "tmdb-key" | "mdblist-key" | "omdb-key" | "iptv-url" | "iptv-user" | "iptv-pass" | "iptv-mac" | "playlist-epg-url") {
            bridge::set_secure_window(false);
        }
        if field_id.starts_with("iptv-") {
            // Abandoned add: drop any half-entered (possibly
            // credential-bearing) pending values.
            let mut s = state.lock().unwrap();
            s.pending_playlist_kind.clear();
            s.pending_playlist_url.clear();
            s.pending_playlist_user.clear();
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
        "mdblist-key" => {
            bridge::set_secure_window(false);
            ui.set_mdblist_input(value.trim().into());
            let key = ui.get_mdblist_input();
            if !key.trim().is_empty() {
                ui.invoke_mdblist_save(key);
            }
        }
        "omdb-key" => {
            bridge::set_secure_window(false);
            ui.set_omdb_input(value.trim().into());
            let key = ui.get_omdb_input();
            if !key.trim().is_empty() {
                ui.invoke_omdb_save(key);
            }
        }
        "iptv-url" => {
            // One-paste flow (mawj-style): parse what was pasted
            // before asking for anything else. A link that already
            // carries credentials finishes here with a summary note;
            // only a bare host/portal chains into the next sheet.
            //
            // Parser API assumed from the coordinator (iptv.rs):
            //   parse_xtream_link(&str) -> Option<ParsedXtreamLink
            //       { base_url, username, password, host_label }>
            //   parse_stalker_link(&str) -> Option<ParsedStalkerLink
            //       { portal_url, mac, host_label }>
            // Either may return Some with empty credential fields
            // for a bare host, or None; both shapes are handled.
            let raw = value.trim().to_string();
            let kind = state.lock().unwrap().pending_playlist_kind.clone();
            if raw.is_empty() {
                bridge::set_secure_window(false);
                state.lock().unwrap().live_note = "الصق الرابط أولًا".into();
                publish_live(ui, state);
                return;
            }
            match kind.as_str() {
                "stalker" => {
                    let parsed = crate::iptv::parse_stalker_link(&raw);
                    let (portal, mac, host) = match &parsed {
                        Some(p) => (
                            p.portal_url.clone(),
                            p.mac.trim().to_string(),
                            p.host_label.clone(),
                        ),
                        None => (raw.clone(), String::new(), String::new()),
                    };
                    {
                        let mut s = state.lock().unwrap();
                        s.pending_playlist_url = portal;
                        if !mac.is_empty() {
                            let host = if host.is_empty() {
                                crate::iptv::redact_url_host(&s.pending_playlist_url)
                            } else {
                                host
                            };
                            s.live_note = format!(
                                "تم التعرف على Stalker: {host} • MAC {}",
                                masked_hint(&mac)
                            );
                        }
                    }
                    if mac.is_empty() {
                        request_text_edit(ui, "iptv-mac");
                    } else {
                        finish_add_playlist(ui, state, "", &mac);
                    }
                }
                // "xtream", and "m3u" with auto-detect: a pasted
                // Xtream get.php/player_api link converts to an
                // Xtream playlist instead of a raw M3U fetch.
                _ => {
                    let parsed = crate::iptv::parse_xtream_link(&raw);
                    let creds = parsed.as_ref().filter(|p| {
                        !p.username.trim().is_empty() && !p.password.is_empty()
                    });
                    if let Some(p) = creds {
                        let (base, user, pass, host) = (
                            p.base_url.clone(),
                            p.username.trim().to_string(),
                            p.password.clone(),
                            p.host_label.clone(),
                        );
                        {
                            let mut s = state.lock().unwrap();
                            s.pending_playlist_kind = "xtream".into();
                            s.pending_playlist_url = base;
                            s.pending_playlist_user = user.clone();
                            let host = if host.is_empty() {
                                crate::iptv::redact_url_host(&s.pending_playlist_url)
                            } else {
                                host
                            };
                            s.live_note = format!(
                                "تم التعرف على Xtream: {host} • المستخدم {}",
                                masked_hint(&user)
                            );
                        }
                        finish_add_playlist(ui, state, &user, &pass);
                    } else if kind == "xtream" {
                        // Bare host (or username-only link): keep the
                        // normalized base, ask only for what's missing.
                        let (base, user) = match &parsed {
                            Some(p) => (p.base_url.clone(), p.username.trim().to_string()),
                            None => (raw.clone(), String::new()),
                        };
                        {
                            let mut s = state.lock().unwrap();
                            s.pending_playlist_url = base;
                            s.pending_playlist_user = user.clone();
                        }
                        if user.is_empty() {
                            request_text_edit(ui, "iptv-user");
                        } else {
                            request_text_edit(ui, "iptv-pass");
                        }
                    } else {
                        // Plain M3U link, untouched.
                        state.lock().unwrap().pending_playlist_url = raw;
                        finish_add_playlist(ui, state, "", "");
                    }
                }
            }
        }
        "iptv-user" => {
            state.lock().unwrap().pending_playlist_user = value.trim().to_string();
            request_text_edit(ui, "iptv-pass");
        }
        "iptv-pass" => {
            let user = state.lock().unwrap().pending_playlist_user.clone();
            finish_add_playlist(ui, state, &user, value.trim());
        }
        "iptv-mac" => finish_add_playlist(ui, state, "", value.trim()),
        "global-search" => {
            let query = value.trim().to_string();
            if query.is_empty() {
                clear_search(ui, state);
            } else {
                run_search(ui, state, &query);
            }
        }
        "live-search" => {
            let mut s = state.lock().unwrap();
            s.live_query = value.trim().to_string();
            s.live_limit = LIVE_PAGE_SIZE;
            s.vod_limit = LIVE_PAGE_SIZE;
            s.vod_filter_key.clear();
            drop(s);
            publish_live(ui, state);
        }
        "playlist-ua" => {
            let ua = value.trim().to_string();
            update_current_playlist(ui, state, true, |config| {
                config.user_agent = ua;
            });
        }
        "playlist-epg-url" => {
            bridge::set_secure_window(false);
            let url = value.trim().to_string();
            update_current_playlist(ui, state, true, |config| {
                config.extra_epg_url = url;
            });
        }
        "title-note" => {
            let note = value.trim().to_string();
            update_title_local(state, |local| local.note = note);
            publish_title_sections(ui, state);
        }
        _ => {}
    }
}

fn key_status_mut<'a>(s: &'a mut AppState, slot: &str) -> (&'a mut TmdbState, &'a mut String, &'a mut String) {
    match slot {
        "mdblist" => (&mut s.mdblist_status, &mut s.mdblist_masked, &mut s.prefs.mdblist_status),
        "omdb" => (&mut s.omdb_status, &mut s.omdb_masked, &mut s.prefs.omdb_status),
        _ => (&mut s.tmdb_status, &mut s.tmdb_masked, &mut s.prefs.tmdb_status),
    }
}

fn handle_key_save(ui: &PlayerWindow, state: &Shared, slot: &'static str, key: String) {
    let key = key.trim().to_string();
    if key.is_empty() {
        let mut s = state.lock().unwrap();
        key_status_mut(&mut s, slot).0.clone_from(&TmdbState::Invalid);
        drop(s);
        refresh_settings(ui, state);
        return;
    }
    let generation = {
        let mut s = state.lock().unwrap();
        s.tmdb_generation += 1;
        let (status, _, _) = key_status_mut(&mut s, slot);
        *status = TmdbState::Checking;
        s.tmdb_generation
    };
    match slot {
        "mdblist" => ui.set_mdblist_input(SharedString::default()),
        "omdb" => ui.set_omdb_input(SharedString::default()),
        _ => ui.set_tmdb_input(SharedString::default()),
    }
    refresh_settings(ui, state);
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let secret = Secret::new(key);
        let status = match slot {
            "mdblist" => details::mdblist_validate(&secret),
            "omdb" => details::omdb_validate(&secret),
            _ => core::tmdb_validate(&secret),
        };
        let (ui_state, stored) = match status {
            TmdbKeyStatus::Valid => (TmdbState::Valid, true),
            TmdbKeyStatus::Unreachable => (TmdbState::Unreachable, true),
            TmdbKeyStatus::Invalid => (TmdbState::Invalid, false),
        };
        if state.lock().unwrap().tmdb_generation != generation {
            return; // removed/replaced while checking
        }
        if stored {
            bridge::secure_store_put(slot, secret.expose().as_bytes());
        } else {
            // Invalid key must not leave a previous key stored.
            bridge::secure_store_delete(slot);
        }
        {
            let mut s = state.lock().unwrap();
            let (status, masked, pref) = key_status_mut(&mut s, slot);
            *status = ui_state;
            *masked = if stored { secret.masked_hint() } else { String::new() };
            *pref = match ui_state {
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
}

fn handle_key_remove(ui: &PlayerWindow, state: &Shared, slot: &'static str) {
    {
        let mut s = state.lock().unwrap();
        s.tmdb_generation += 1;
        let (status, masked, pref) = key_status_mut(&mut s, slot);
        *status = TmdbState::None;
        masked.clear();
        pref.clear();
    }
    refresh_settings(ui, state);
    let state = state.clone();
    std::thread::spawn(move || {
        bridge::secure_store_delete(slot);
        save_prefs(&state);
    });
}

// ---------- Phase 4: live TV + upcoming ----------

fn live_logo_key(playlist_id: &str, channel_id: &str) -> String {
    format!("{playlist_id}\u{1}{channel_id}")
}

/// Logo repaint coalescing: at most one channel-model publish per
/// LIVE_LOGO_PUBLISH_INTERVAL while a batch is still landing, plus
/// one final publish when the batch drains. Called on every logo
/// completion (worker thread) and by the delay timer (UI thread).
fn logo_flush_check(state: &Shared, weak: &slint::Weak<PlayerWindow>, on_ui_thread: bool) {
    enum Action {
        None,
        Publish,
        Schedule(Duration),
    }
    let action = {
        let mut s = state.lock().unwrap();
        if !s.live_logo_dirty && !s.live_logo_more_pending {
            s.live_logo_publish_scheduled = false;
            Action::None
        } else if (s.live_logo_dirty
            && (s.live_logo_inflight.is_empty()
                || s.live_logo_last_publish
                    .is_none_or(|t| t.elapsed() >= LIVE_LOGO_PUBLISH_INTERVAL)))
            || (s.live_logo_more_pending && s.live_logo_inflight.is_empty())
        {
            s.live_logo_dirty = false;
            s.live_logo_publish_scheduled = false;
            Action::Publish
        } else if !s.live_logo_dirty || s.live_logo_publish_scheduled {
            Action::None
        } else {
            s.live_logo_publish_scheduled = true;
            let elapsed = s
                .live_logo_last_publish
                .map(|t| t.elapsed())
                .unwrap_or(LIVE_LOGO_PUBLISH_INTERVAL);
            Action::Schedule(LIVE_LOGO_PUBLISH_INTERVAL.saturating_sub(elapsed))
        }
    };
    match action {
        Action::None => {}
        Action::Publish => {
            if on_ui_thread {
                if let Some(ui) = weak.upgrade() {
                    if ui.get_screen() == Screen::Live {
                        publish_live(&ui, state);
                    }
                }
            } else {
                let weak = weak.clone();
                let state = state.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        if ui.get_screen() == Screen::Live {
                            publish_live(&ui, &state);
                        }
                    }
                });
            }
        }
        Action::Schedule(delay) => {
            let weak = weak.clone();
            let state = state.clone();
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                let _ = slint::invoke_from_event_loop(move || {
                    // Clear the flag first: this timer has fired, so
                    // the check may publish now or arm a fresh one.
                    state.lock().unwrap().live_logo_publish_scheduled = false;
                    logo_flush_check(&state, &weak, true);
                });
            });
        }
    }
}

/// One logo job finished (worker thread). Successes and failures are
/// both recorded so nothing is ever resubmitted in a loop: failures
/// (and cache-overflow successes) land in the failed set for the
/// session, and only a success marks the model dirty.
fn on_logo_done(
    state: &Shared,
    weak: &slint::Weak<PlayerWindow>,
    key: String,
    image: Option<DecodedImage>,
) {
    {
        let mut s = state.lock().unwrap();
        s.live_logo_inflight.remove(&key);
        match image {
            Some(img) => {
                if s.live_logos.insert(key.clone(), img).is_none() {
                    s.live_logo_order.push_back(key);
                }
                while s.live_logos.len() > MAX_LIVE_LOGOS {
                    match s.live_logo_order.pop_front() {
                        Some(old) => { s.live_logos.remove(&old); }
                        None => break,
                    }
                }
                s.live_logo_dirty = true;
            }
            _ => {
                // Bound the failed set too; clearing it merely
                // allows one retry much later in the session.
                if s.live_logo_failed.len() >= 4000 {
                    s.live_logo_failed.clear();
                }
                s.live_logo_failed.insert(key);
            }
        }
    }
    logo_flush_check(state, weak, false);
}

fn publish_live(ui: &PlayerWindow, state: &Shared) {
    let (groups, channels, shelves, shelves_mode, playlists, st, note, fav_only, query, enabled, health,
         logo_jobs, has_more, more_label, account_line, recents, recordings,
         sort_label, catchup_on, recording_on, recording_note, recording_busy, offline_now) = {
        let mut s = state.lock().unwrap();
        s.live_logo_last_publish = Some(Instant::now());
        s.live_logo_dirty = false;
        let playlists: Vec<LinkItem> = s.playlists.iter().map(|p| LinkItem {
            id: p.id.clone().into(), label: p.name.clone().into(),
            detail: match p.kind { crate::iptv::PlaylistKind::M3u => "M3U", crate::iptv::PlaylistKind::Xtream => "Xtream", crate::iptv::PlaylistKind::Stalker => "Stalker" }.into(),
        }).collect();
        let mut groups = vec![LinkItem { id: "".into(), label: "الكل".into(), detail: "".into() }];
        let mut channels = Vec::new();
        let mut logo_jobs: Vec<(String, String)> = Vec::new();
        let mut logo_more_pending = false;
        let mut has_more;
        let mut more_label = String::new();
        if let Some(pl) = &s.live_playlist {
            for g in &pl.groups {
                groups.push(LinkItem {
                    id: if g.id.is_empty() { "__ungrouped".into() } else { g.id.clone().into() },
                    label: g.name.clone().into(),
                    detail: g.channel_count.to_string().into(),
                });
            }
        }
        // Filter once per (playlist, group, query, favourites) and
        // cache the indices: logo-batch republishes and pagination
        // then cost O(window), never O(20k channels).
        let fav_version = if s.live_favorites_only { s.live_fav_version } else { 0 };
        let cache_hit = s.live_filter_cache.as_ref().is_some_and(|c| {
            c.playlist_gen == s.live_playlist_gen
                && c.group == s.live_group
                && c.query == s.live_query
                && c.favorites_only == s.live_favorites_only
                && c.archive_only == s.live_archive_only
                && c.fav_version == fav_version
                && c.sort == s.prefs.live_sort
        });
        if !cache_hit {
            let indices: Vec<usize> = match &s.live_playlist {
                Some(pl) => {
                    let ungrouped = crate::iptv::Group {
                        id: String::new(), name: String::new(), channel_count: 0,
                    };
                    let group = if s.live_group == "__ungrouped" {
                        Some(&ungrouped)
                    } else {
                        pl.groups.iter().find(|g| g.id == s.live_group)
                    };
                    let favs = if s.live_favorites_only { Some(&s.live_favorites) } else { None };
                    let base = pl.channels.as_ptr();
                    crate::iptv::filter_channels(pl, group, favs, &s.live_query, s.live_archive_only)
                        .into_iter()
                        // References into pl.channels: recover the
                        // index by pointer offset instead of cloning
                        // 20k ids or building an id map.
                        .map(|ch| unsafe {
                            (ch as *const crate::iptv::Channel).offset_from(base) as usize
                        })
                        .collect()
                }
                None => Vec::new(),
            };
            let mut indices = indices;
            if let Some(pl) = &s.live_playlist {
                crate::iptv::sort_channel_indices(
                    &pl.channels,
                    &mut indices,
                    crate::iptv::ChannelSort::from_key(&s.prefs.live_sort),
                );
            }
            s.live_filter_cache = Some(LiveFilterCache {
                playlist_gen: s.live_playlist_gen,
                group: s.live_group.clone(),
                query: s.live_query.clone(),
                favorites_only: s.live_favorites_only,
                archive_only: s.live_archive_only,
                fav_version,
                sort: s.prefs.live_sort.clone(),
                indices,
            });
        }
        let total = s.live_filter_cache.as_ref().map(|c| c.indices.len()).unwrap_or(0);
        let shown = s.live_limit.clamp(1, LIVE_PAGE_SIZE * 1000).min(total);
        has_more = shown < total;
        if has_more {
            more_label = format!("عرض المزيد من القنوات ({shown} من {total})");
        }
        // Shelves mode (batch B): plain live browsing — no group,
        // query, favourites or archive filter — shows group shelves
        // (recents first) instead of one long list. Any filter
        // returns to the dense list; «عرض الكل» selects the group.
        let shelves_mode = s.live_section == "live"
            && s.live_group.is_empty()
            && s.live_query.is_empty()
            && !s.live_favorites_only
            && !s.live_archive_only
            && s.live_playlist.is_some();
        let mut shelf_defs: Vec<(String, String, Vec<usize>)> = Vec::new();
        if shelves_mode {
            if s.live_shelf_cache.as_ref().map(|(gen, ..)| *gen)
                != Some(s.live_playlist_gen)
            {
                let mut buckets: Vec<(String, String, Vec<usize>)> = Vec::new();
                let mut id_index: HashMap<String, usize> = HashMap::new();
                if let Some(pl) = &s.live_playlist {
                    let mut by_id: HashMap<&str, usize> = HashMap::new();
                    let mut by_name: HashMap<&str, usize> = HashMap::new();
                    let mut ungrouped: Option<usize> = None;
                    for g in &pl.groups {
                        if g.channel_count == 0 { continue; }
                        let idx = buckets.len();
                        if g.id.is_empty() {
                            ungrouped = Some(idx);
                            buckets.push(("__ungrouped".into(), g.name.clone(), Vec::new()));
                        } else {
                            by_id.insert(g.id.as_str(), idx);
                            buckets.push((g.id.clone(), g.name.clone(), Vec::new()));
                        }
                        by_name.entry(g.name.as_str()).or_insert(idx);
                    }
                    for (i, ch) in pl.channels.iter().enumerate() {
                        id_index.entry(ch.id.clone()).or_insert(i);
                        let target = ch.group_id.as_deref()
                            .and_then(|gid| by_id.get(gid).copied())
                            .or_else(|| ch.group.as_deref()
                                .and_then(|name| by_name.get(name).copied()))
                            .or_else(|| if ch.group.is_none()
                                && ch.group_id.is_none() { ungrouped } else { None });
                        if let Some(idx) = target {
                            if buckets[idx].2.len() < LIVE_SHELF_ITEMS {
                                buckets[idx].2.push(i);
                            }
                        }
                    }
                    buckets.retain(|(_, _, items)| !items.is_empty());
                }
                s.live_shelf_cache =
                    Some((s.live_playlist_gen, buckets, id_index));
            }
            if let Some((_, buckets, id_index)) = &s.live_shelf_cache {
                // Recents shelf first (persisted order, this playlist).
                let recent_idx: Vec<usize> = s.live_recents.iter()
                    .filter(|r| r.playlist_id == s.live_current)
                    .filter_map(|r| id_index.get(&r.channel_id).copied())
                    .take(LIVE_SHELF_ITEMS)
                    .collect();
                if !recent_idx.is_empty() {
                    shelf_defs.push((
                        "__recents".into(),
                        "شوهدت مؤخرًا".into(),
                        recent_idx,
                    ));
                }
                let limit = s.live_shelf_limit.max(LIVE_SHELF_PAGE);
                has_more = buckets.len() > limit;
                if has_more {
                    more_label = format!(
                        "عرض المزيد من المجموعات ({} من {})",
                        limit.min(buckets.len()), buckets.len());
                }
                shelf_defs.extend(buckets.iter().take(limit).cloned());
            }
        }
        // Clone just the published window (<= live_limit rows, or
        // the shelf cards in shelf order — recents/top shelves
        // first, which is also the logo-job priority); all per-row
        // work below is bounded by it, not by playlist size.
        let window: Vec<crate::iptv::Channel> = if shelves_mode {
            match &s.live_playlist {
                Some(pl) => shelf_defs.iter()
                    .flat_map(|(_, _, items)| items.iter())
                    .filter_map(|&i| pl.channels.get(i).cloned())
                    .collect(),
                None => Vec::new(),
            }
        } else {
            match (&s.live_playlist, &s.live_filter_cache) {
                (Some(pl), Some(cache)) => cache.indices[..shown]
                    .iter()
                    .filter_map(|&i| pl.channels.get(i).cloned())
                    .collect(),
                _ => Vec::new(),
            }
        };
        let playlist_id = s.live_playlist.as_ref().map(|pl| pl.id.clone()).unwrap_or_default();
        // Now/next labels: window only, cached per playlist
        // generation + minute so republishes don't rescan a huge
        // guide for the same rows.
        let now = core::now_unix();
        let minute = now / 60;
        if s.live_label_gen != s.live_playlist_gen || s.live_label_minute != minute {
            s.live_labels.clear();
            s.live_label_gen = s.live_playlist_gen;
            s.live_label_minute = minute;
        }
        for ch in &window {
            if !s.live_labels.contains_key(&ch.id) {
                let mapped = s
                    .playlists
                    .iter()
                    .find(|p| p.id == s.live_current)
                    .and_then(|p| p.epg_mapping.get(&ch.id))
                    .map(|k| k.as_str());
                let label = crate::phase4::now_next_label_mapped(
                    &s.live_guide,
                    ch,
                    mapped,
                    now,
                );
                if s.live_labels.len() >= 2000 {
                    s.live_labels.clear();
                }
                s.live_labels.insert(ch.id.clone(), label);
            }
        }
        for ch in &window {
            let key = live_logo_key(&playlist_id, &ch.id);
            let logo = s.live_logos.get(&key).cloned();
            if s.live_section == "live"
                && logo.is_none()
                && !s.live_logo_inflight.contains(&key)
                && !s.live_logo_failed.contains(&key)
            {
                if let Some(u) = &ch.logo_url {
                    if logo_jobs.len() < LIVE_LOGO_BATCH {
                        // Mark in-flight under the lock so a
                        // concurrent publish can never submit the
                        // same logo twice.
                        s.live_logo_inflight.insert(key.clone());
                        logo_jobs.push((key, u.clone()));
                    } else {
                        logo_more_pending = true;
                    }
                }
            }
            let sub = s.live_labels.get(&ch.id).cloned().unwrap_or_default();
            channels.push(TileItem {
                id: ch.id.clone().into(), title: ch.name.clone().into(),
                subtitle: sub.into(),
                image: logo.as_ref().map(|i| i.to_slint()).unwrap_or_default(),
                has_image: logo.is_some(),
                wide: s.live_favorites.contains(&playlist_id, &ch.id),
                badge: if ch.has_catchup() && s.prefs.catchup_enabled {
                    "أرشيف".into()
                } else {
                    SharedString::default()
                },
            });
        }
        s.live_logo_more_pending = logo_more_pending;
        let shelves: Vec<LiveShelf> = if shelves_mode {
            let mut tiles = channels.iter();
            shelf_defs.iter().map(|(id, title, items)| LiveShelf {
                id: id.clone().into(),
                title: title.clone().into(),
                items: ModelRc::new(VecModel::from(
                    tiles.by_ref().take(items.len()).cloned().collect::<Vec<_>>(),
                )),
            }).collect()
        } else {
            Vec::new()
        };
        if shelves_mode {
            channels.clear();
        }
        let recents: Vec<LinkItem> = s
            .live_recents
            .iter()
            .filter(|r| r.playlist_id == s.live_current)
            .take(12)
            .map(|r| LinkItem {
                id: r.channel_id.clone().into(),
                label: r.name.clone().into(),
                detail: "".into(),
            })
            .collect();
        let recordings: Vec<LinkItem> = s
            .live_recordings
            .iter()
            .take(20)
            .map(|r| LinkItem {
                id: r.id.clone().into(),
                label: r.title.clone().into(),
                detail: format!("{} ميغابايت", r.size_bytes / (1024 * 1024)).into(),
            })
            .collect();
        let sort_label = match crate::iptv::ChannelSort::from_key(&s.prefs.live_sort) {
            crate::iptv::ChannelSort::Provider => "الترتيب: المزود",
            crate::iptv::ChannelSort::Number => "الترتيب: الرقم",
            crate::iptv::ChannelSort::Name => "الترتيب: الاسم",
        }
        .to_string();
        (groups, channels, shelves, shelves_mode, playlists, s.live_state, s.live_note.clone(),
         s.live_favorites_only, s.live_query.clone(), s.prefs.live_enabled,
         s.prefs.health_enabled, logo_jobs, has_more, more_label,
         s.live_account_line.clone(), recents, recordings, sort_label,
         s.prefs.catchup_enabled, s.prefs.recording_enabled,
         s.recording_note.clone(), s.recording_busy, s.offline)
    };
    ui.set_live_groups(ModelRc::new(VecModel::from(groups)));
    ui.set_live_selected_group(state.lock().unwrap().live_group.clone().into());
    ui.set_live_channels(ModelRc::new(VecModel::from(channels)));
    ui.set_live_shelves(ModelRc::new(VecModel::from(shelves)));
    ui.set_live_shelves_mode(shelves_mode);
    ui.set_live_playlists(ModelRc::new(VecModel::from(playlists)));
    ui.set_live_state(st);
    ui.set_live_note(note.into());
    ui.set_live_favorites_only(fav_only);
    ui.set_live_query(query.into());
    ui.set_live_enabled(enabled);
    ui.set_health_enabled(health);
    // Coordinator: app.slint must forward these two properties and
    // the live-more callback to LiveScreen (see screens-phase4).
    ui.set_live_has_more(has_more);
    ui.set_live_more_label(more_label.into());
    ui.set_live_account_line(account_line.into());
    ui.set_live_recents(ModelRc::new(VecModel::from(recents)));
    ui.set_live_recordings(ModelRc::new(VecModel::from(recordings)));
    ui.set_live_sort_label(sort_label.into());
    ui.set_catchup_enabled(catchup_on);
    ui.set_recording_enabled(recording_on);
    ui.set_recording_note(recording_note.into());
    ui.set_recording_busy(recording_busy);
    ui.set_offline(offline_now);
    publish_transfer(ui, state);
    publish_guide(ui, state);
    if !logo_jobs.is_empty() {
        let weak = ui.as_weak();
        for (idx, (key, url)) in logo_jobs.into_iter().enumerate() {
            let state2 = state.clone();
            let weak2 = weak.clone();
            let key2 = key.clone();
            let submitted = crate::poster_sched::submit(
                0, idx, format!("logo:{key}"), move || {
                    let image = images::load_artwork(&artwork_dir(), &url, 320, 180);
                    on_logo_done(&state2, &weak2, key2, image);
                });
            if !submitted {
                // Scheduler already has this key queued; its job
                // will report through on_logo_done. Just release
                // our in-flight mark so state stays consistent if
                // that job belonged to a previous session shape.
                state.lock().unwrap().live_logo_inflight.remove(&key);
            }
        }
    }
}


/// Playlist option rows for the options panel (labels carry the
/// current value; ids route in `handle_live_option`).
fn live_option_items(s: &AppState) -> Vec<LinkItem> {
    let Some(config) = s.playlists.iter().find(|p| p.id == s.live_current) else {
        return Vec::new();
    };
    let ua_label = if config.user_agent.trim().is_empty() {
        "User-Agent: الافتراضي".to_string()
    } else {
        format!("User-Agent: {}…", config.user_agent.chars().take(28).collect::<String>())
    };
    let extra_label = if config.extra_epg_url.trim().is_empty() {
        "رابط دليل إضافي: بدون".to_string()
    } else {
        format!(
            "رابط دليل إضافي: {}",
            crate::iptv::redact_url_host(&config.extra_epg_url)
        )
    };
    vec![
        LinkItem { id: "ua".into(), label: ua_label.into(), detail: "".into() },
        LinkItem {
            id: "dns".into(),
            label: crate::policy::DnsChoice::from_key(&config.dns)
                .arabic_label()
                .into(),
            detail: "".into(),
        },
        LinkItem {
            id: "refresh".into(),
            label: crate::policy::auto_refresh_label(config.auto_refresh_hours).into(),
            detail: "".into(),
        },
        LinkItem {
            id: "epg-offset".into(),
            label: crate::policy::epg_offset_label(config.epg_offset_min).into(),
            detail: "".into(),
        },
        LinkItem {
            id: "regions".into(),
            label: crate::policy::region_label(&config.epg_regions).into(),
            detail: "".into(),
        },
        LinkItem { id: "extra-epg".into(), label: extra_label.into(), detail: "".into() },
        LinkItem {
            id: "correction".into(),
            label: crate::policy::correction_label(config.catchup_correction_min).into(),
            detail: "".into(),
        },
        LinkItem {
            id: "prefer-m3u8".into(),
            label: if config.prefer_m3u8_catchup {
                "تفضيل m3u8 للأرشيف: مفعّل".into()
            } else {
                "تفضيل m3u8 للأرشيف: مطفأ (TS أولًا)".into()
            },
            detail: "".into(),
        },
    ]
}

/// Transfer publish (0.5.4): section state, archive filter,
/// stage line, options, VOD list model (windowed, posters via
/// the same logo pipeline) and the VOD detail sheet. Called at
/// the end of `publish_live`; in a VOD section it overrides the
/// channel model with the section's items.
fn publish_transfer(ui: &PlayerWindow, state: &Shared) {
    let (section, vod_enabled, archive_only, return_live, stage_line, options_open,
         option_items, record_armed) = {
        let s = state.lock().unwrap();
        (
            s.live_section.clone(),
            s.prefs.vod_enabled,
            s.live_archive_only,
            !s.live_catchup_channel.is_empty(),
            s.live_stage_line.clone(),
            s.live_options_open,
            live_option_items(&s),
            s.prefs.live_record_armed && s.prefs.recording_enabled,
        )
    };
    ui.set_live_section(section.clone().into());
    ui.set_vod_enabled(vod_enabled);
    ui.set_archive_only(archive_only);
    ui.set_return_live_visible(return_live);
    ui.set_stage_line(stage_line.into());
    ui.set_options_open(options_open);
    ui.set_option_items(ModelRc::new(VecModel::from(option_items)));
    ui.set_record_armed(record_armed);

    // VOD detail sheet model.
    {
        let s = state.lock().unwrap();
        ui.set_vod_detail_open(s.vod_detail_open);
        ui.set_vod_detail_title(
            s.vod_detail_item
                .as_ref()
                .map(|item| item.name.clone())
                .unwrap_or_default()
                .into(),
        );
        ui.set_vod_detail_body(
            s.vod_detail_item
                .as_ref()
                .map(|item| {
                    let mut parts = Vec::new();
                    let subtitle = item.subtitle();
                    if !subtitle.is_empty() {
                        parts.push(subtitle);
                    }
                    if let Some(plot) = &item.plot {
                        if !plot.trim().is_empty() {
                            parts.push(plot.clone());
                        }
                    }
                    parts.join("\n")
                })
                .unwrap_or_default()
                .into(),
        );
        ui.set_vod_detail_state(s.vod_detail_state);
        ui.set_vod_detail_note(s.vod_detail_note.clone().into());
        ui.set_vod_can_play(
            s.vod_detail_item
                .as_ref()
                .is_some_and(|item| item.kind == crate::iptv::VodKind::Movie),
        );
        let episodes: Vec<LinkItem> = s
            .vod_detail_episodes
            .iter()
            .take(500)
            .map(|episode| LinkItem {
                id: episode.id.clone().into(),
                label: episode.label().into(),
                detail: episode
                    .duration_label
                    .clone()
                    .unwrap_or_default()
                    .into(),
            })
            .collect();
        ui.set_vod_episodes(ModelRc::new(VecModel::from(episodes)));
    }

    if section == "live" {
        return;
    }
    // VOD section model: groups + windowed items + posters.
    let (groups, tiles, vod_state, vod_note, has_more, more_label, logo_jobs) = {
        let mut s = state.lock().unwrap();
        let cache = if section == "movie" {
            &s.vod_movies
        } else {
            &s.vod_series
        };
        let mut groups = vec![LinkItem {
            id: "".into(),
            label: "الكل".into(),
            detail: "".into(),
        }];
        if let Some(cache) = cache {
            for group in &cache.groups {
                groups.push(LinkItem {
                    id: group.id.clone().into(),
                    label: group.name.clone().into(),
                    detail: group.channel_count.to_string().into(),
                });
            }
        }
        // Filter indices cached by everything they depend on.
        let fav_version = if s.live_favorites_only {
            s.live_fav_version
        } else {
            0
        };
        let filter_key = format!(
            "{}|{}|{}|{}|{}|{}",
            section,
            s.live_current,
            s.vod_group,
            s.live_query,
            s.live_favorites_only,
            fav_version
        );
        if s.vod_filter_key != filter_key {
            let indices = match cache {
                Some(cache) if cache.playlist_id == s.live_current => {
                    let favorites = if s.live_favorites_only {
                        Some(&s.live_favorites)
                    } else {
                        None
                    };
                    crate::iptv::filter_vod_indices(
                        &cache.items,
                        Some(&s.vod_group),
                        favorites,
                        &s.live_current,
                        &s.live_query,
                    )
                }
                _ => Vec::new(),
            };
            s.vod_filter_key = filter_key;
            s.vod_filter_indices = indices;
        }
        let total = s.vod_filter_indices.len();
        let shown = s.vod_limit.clamp(1, LIVE_PAGE_SIZE * 1000).min(total);
        let has_more = shown < total;
        let more_label = if has_more {
            format!("عرض المزيد ({shown} من {total})")
        } else {
            String::new()
        };
        let window: Vec<crate::iptv::VodItem> = {
            let cache = if section == "movie" {
                &s.vod_movies
            } else {
                &s.vod_series
            };
            match cache {
                Some(cache) => s.vod_filter_indices[..shown]
                    .iter()
                    .filter_map(|&i| cache.items.get(i).cloned())
                    .collect(),
                None => Vec::new(),
            }
        };
        let playlist_id = s.live_current.clone();
        let mut tiles = Vec::new();
        let mut logo_jobs: Vec<(String, String)> = Vec::new();
        for item in &window {
            let key = live_logo_key(&playlist_id, &item.id);
            let poster = s.live_logos.get(&key).cloned();
            if poster.is_none()
                && !s.live_logo_inflight.contains(&key)
                && !s.live_logo_failed.contains(&key)
            {
                if let Some(url) = &item.poster_url {
                    if logo_jobs.len() < LIVE_LOGO_BATCH {
                        s.live_logo_inflight.insert(key.clone());
                        logo_jobs.push((key, url.clone()));
                    }
                }
            }
            tiles.push(TileItem {
                id: item.id.clone().into(),
                title: item.name.clone().into(),
                subtitle: item.subtitle().into(),
                image: poster
                    .as_ref()
                    .map(|i| i.to_slint())
                    .unwrap_or_default(),
                has_image: poster.is_some(),
                wide: s.live_favorites.contains(&playlist_id, &item.id),
                badge: SharedString::default(),
            });
        }
        (
            groups,
            tiles,
            s.vod_state,
            s.vod_note.clone(),
            has_more,
            more_label,
            logo_jobs,
        )
    };
    ui.set_live_groups(ModelRc::new(VecModel::from(groups)));
    ui.set_live_selected_group(state.lock().unwrap().vod_group.clone().into());
    ui.set_live_channels(ModelRc::new(VecModel::from(tiles)));
    ui.set_live_state(vod_state);
    ui.set_live_note(vod_note.into());
    ui.set_live_has_more(has_more);
    ui.set_live_more_label(more_label.into());
    if !logo_jobs.is_empty() {
        let weak = ui.as_weak();
        for (idx, (key, url)) in logo_jobs.into_iter().enumerate() {
            let state2 = state.clone();
            let weak2 = weak.clone();
            let key2 = key.clone();
            let submitted = crate::poster_sched::submit(
                0,
                idx,
                format!("logo:{key}"),
                move || {
                    let image = images::load_artwork(&artwork_dir(), &url, 320, 480);
                    on_logo_done(&state2, &weak2, key2, image);
                },
            );
            if !submitted {
                state.lock().unwrap().live_logo_inflight.remove(&key);
            }
        }
    }
}

// ------------------------------------------------ guide / catch-up

fn live_epg_cache_path(playlist_id: &str) -> PathBuf {
    let key = crate::store::hash_key(playlist_id);
    crate::store::sibling(&artwork_dir(), &format!("live-epg-{}.json", &key[..16]))
}

fn live_recents_path() -> PathBuf {
    crate::store::sibling(&artwork_dir(), "live-recents.json")
}

fn recordings_index_path() -> PathBuf {
    crate::store::sibling(&artwork_dir(), "live-recordings.json")
}

fn recordings_dir() -> PathBuf {
    if let Some(dir) = bridge::files_dir_path() {
        return dir.join("recordings");
    }
    std::env::temp_dir().join("ember-recordings")
}

/// Guide panel model from state. Past archive programmes carry
/// play/save affordances only while their toggles are on and the
/// provider actually declares an archive for the channel.
fn publish_guide(ui: &PlayerWindow, state: &Shared) {
    let (open, name, items, st, note, detail, correction_label, mapping_open, mapping_items) = {
        let s = state.lock().unwrap();
        let now = core::now_unix();
        let channel_has_catchup = s
            .live_playlist
            .as_ref()
            .and_then(|pl| pl.channel_by_id(&s.guide_channel_id))
            .is_some_and(|ch| ch.has_catchup());
        // Display order: live + upcoming first (chronological),
        // then past programmes newest-first for catch-up. Item ids
        // remain indices into guide_programmes.
        let mut order: Vec<usize> = (0..s.guide_programmes.len()).collect();
        order.sort_by_key(|&i| {
            let p = &s.guide_programmes[i];
            if p.end_unix > now {
                (0, p.start_unix)
            } else {
                (1, -p.start_unix)
            }
        });
        let items: Vec<ProgrammeItem> = order
            .iter()
            .map(|&i| {
                let p = &s.guide_programmes[i];
                let past = p.end_unix <= now;
                let live = p.is_live_at(now);
                // Start-over: the live programme on an archive
                // channel plays from its beginning.
                let archive = (past || live) && (p.has_archive || channel_has_catchup);
                ProgrammeItem {
                    id: i.to_string().into(),
                    title: if p.title.is_empty() {
                        "برنامج".into()
                    } else {
                        p.title.clone().into()
                    },
                    time_label: crate::phase4::programme_time_label(p, now).into(),
                    description: p.description.clone().unwrap_or_default().into(),
                    state_label: if live {
                        "الآن".into()
                    } else if past {
                        "الماضي".into()
                    } else {
                        "التالي".into()
                    },
                    progress: p.progress_fraction(now).unwrap_or(-1.0),
                    can_play: archive && s.prefs.catchup_enabled,
                    can_record: past
                        && archive
                        && s.prefs.recording_enabled
                        && !s.recording_busy,
                    start_over: live && archive,
                }
            })
            .collect();
        let correction_label = s
            .playlists
            .iter()
            .find(|p| p.id == s.live_current)
            .map(|p| crate::policy::correction_label(p.catchup_correction_min))
            .unwrap_or_default();
        // Mapping picker: guide names ranked by similarity to
        // the channel name, capped; clear-mapping first when set.
        let mapping_items: Vec<LinkItem> = if s.guide_mapping_open {
            let channel_name = crate::iptv::normalize_search(&s.guide_channel_name);
            let mut ranked: Vec<(u8, String, String)> = s
                .live_guide_names
                .iter()
                .map(|(key, name)| {
                    let normalized = crate::iptv::normalize_search(name);
                    let rank = if normalized == channel_name {
                        0
                    } else if normalized.starts_with(&channel_name)
                        || channel_name.starts_with(&normalized)
                    {
                        1
                    } else if normalized.contains(&channel_name)
                        || channel_name.contains(&normalized)
                    {
                        2
                    } else {
                        3
                    };
                    (rank, key.clone(), name.clone())
                })
                .collect();
            ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
            let mut items: Vec<LinkItem> = Vec::new();
            let mapped = s
                .playlists
                .iter()
                .find(|p| p.id == s.live_current)
                .is_some_and(|p| p.epg_mapping.contains_key(&s.guide_channel_id));
            if mapped {
                items.push(LinkItem {
                    id: "__clear__".into(),
                    label: "إلغاء المطابقة اليدوية".into(),
                    detail: "".into(),
                });
            }
            items.extend(ranked.into_iter().take(200).map(|(_, key, name)| {
                LinkItem {
                    detail: if name == key {
                        SharedString::default()
                    } else {
                        key.clone().into()
                    },
                    id: key.into(),
                    label: name.into(),
                }
            }));
            items
        } else {
            Vec::new()
        };
        (
            s.guide_open,
            s.guide_channel_name.clone(),
            items,
            s.guide_state,
            s.guide_note.clone(),
            s.guide_detail.clone(),
            correction_label,
            s.guide_mapping_open,
            mapping_items,
        )
    };
    ui.set_guide_open(open);
    ui.set_guide_channel_name(name.into());
    ui.set_guide_programmes(ModelRc::new(VecModel::from(items)));
    ui.set_guide_state(st);
    ui.set_guide_note(note.into());
    ui.set_guide_detail(detail.into());
    ui.set_guide_correction_label(correction_label.into());
    ui.set_guide_mapping_open(mapping_open);
    ui.set_guide_mapping_items(ModelRc::new(VecModel::from(mapping_items)));
}

/// Open the guide panel for one channel: cached/bulk programmes
/// paint immediately, the per-channel catch-up guide (Xtream
/// simple table / Stalker short EPG) refreshes behind them.
/// Failure keeps whatever is already shown.
fn open_guide(ui: &PlayerWindow, state: &Shared, channel_id: &str) {
    crate::perf::mark("live-guide-open");
    let (config, channel, generation) = {
        let mut s = state.lock().unwrap();
        let config = s
            .playlists
            .iter()
            .find(|p| p.id == s.live_current)
            .cloned();
        let channel = s
            .live_playlist
            .as_ref()
            .and_then(|pl| pl.channel_by_id(channel_id).cloned());
        let Some(channel) = channel else {
            return;
        };
        s.guide_open = true;
        s.guide_channel_id = channel.id.clone();
        s.guide_channel_name = channel.name.clone();
        let mapped = config
            .as_ref()
            .and_then(|c| c.epg_mapping.get(&channel.id))
            .map(|k| k.as_str());
        s.guide_programmes =
            crate::phase4::guide_programmes_for_mapped(&s.live_guide, &channel, mapped);
        s.guide_detail = s
            .guide_programmes
            .iter()
            .find(|p| p.is_live_at(core::now_unix()))
            .and_then(|p| p.description.clone())
            .unwrap_or_default();
        s.guide_note = String::new();
        s.guide_generation += 1;
        let fetchable = config
            .as_ref()
            .is_some_and(|c| c.kind != crate::iptv::PlaylistKind::M3u);
        s.guide_state = if fetchable {
            LoadState::Loading
        } else if s.guide_programmes.is_empty() {
            LoadState::Empty
        } else {
            LoadState::Ready
        };
        (config, channel, s.guide_generation)
    };
    publish_live(ui, state);
    let Some(config) = config else { return };
    if config.kind == crate::iptv::PlaylistKind::M3u {
        return;
    }
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let result = crate::phase4::fetch_channel_guide(&config, &channel, core::now_unix());
        {
            let mut s = state.lock().unwrap();
            if s.guide_generation != generation || !s.guide_open {
                return;
            }
            match result {
                Ok(rows) if !rows.is_empty() => {
                    s.guide_programmes = rows;
                    s.guide_state = LoadState::Ready;
                    s.guide_note = String::new();
                }
                Ok(_) => {
                    s.guide_state = if s.guide_programmes.is_empty() {
                        LoadState::Empty
                    } else {
                        LoadState::Ready
                    };
                }
                Err(e) => {
                    if s.guide_programmes.is_empty() {
                        s.guide_state = LoadState::Error;
                        s.guide_note = e;
                    } else {
                        // Offline/error with a cached guide: keep it.
                        s.guide_state = LoadState::Ready;
                        s.guide_note =
                            "لا يوجد اتصال — يُعرض الدليل المحفوظ".into();
                    }
                }
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                publish_live(&ui, &state);
            }
        });
    });
}

fn guide_programme_at(
    state: &Shared,
    programme_id: &str,
) -> Option<(
    crate::phase4::PlaylistConfig,
    crate::iptv::Channel,
    crate::iptv::EpgProgram,
    i64,
)> {
    let s = state.lock().unwrap();
    let index: usize = programme_id.parse().ok()?;
    let programme = s.guide_programmes.get(index)?.clone();
    let config = s
        .playlists
        .iter()
        .find(|p| p.id == s.live_current)
        .cloned()?;
    let channel = s
        .live_playlist
        .as_ref()?
        .channel_by_id(&s.guide_channel_id)?
        .clone();
    Some((config, channel, programme, s.live_panel_offset_secs))
}

/// Play a past programme from the archive (first ladder URL;
/// recording is the path that walks the ladder on failure).
fn play_catchup(state: &Shared, programme_id: &str) {
    if !state.lock().unwrap().prefs.catchup_enabled {
        bridge::set_status("أرشيف البرامج متوقف من المفتاح أعلاه".into());
        return;
    }
    let Some((config, channel, programme, offset)) = guide_programme_at(state, programme_id)
    else {
        return;
    };
    crate::perf::mark("live-catchup-play");
    state.lock().unwrap().live_catchup_channel = channel.id.clone();
    std::thread::spawn(move || {
        match crate::phase4::resolve_catchup_urls(
            &config,
            &channel,
            &programme,
            offset,
            core::now_unix(),
        ) {
            Ok((urls, headers)) => {
                let Some(url) = urls.first() else {
                    bridge::set_status("لا يوجد أرشيف لهذا البرنامج".into());
                    return;
                };
                let headers_json = serde_json::Value::Object(
                    headers
                        .iter()
                        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                        .collect(),
                )
                .to_string();
                // The rest of the ladder (m3u8 -> TS etc.) rides
                // as player fallbacks: tried after reconnects.
                let fallbacks_json = serde_json::Value::Array(
                    urls[1..]
                        .iter()
                        .map(|alt| {
                            serde_json::json!({
                                "url": alt,
                                "headers": serde_json::Value::Object(
                                    headers
                                        .iter()
                                        .map(|(k, v)| {
                                            (k.clone(), serde_json::Value::String(v.clone()))
                                        })
                                        .collect(),
                                ),
                            })
                        })
                        .collect(),
                )
                .to_string();
                bridge::clear_sidecar();
                let title = if programme.title.is_empty() {
                    channel.name.clone()
                } else {
                    format!("{} — {}", channel.name, programme.title)
                };
                bridge::play_stream(
                    url,
                    &title,
                    "",
                    &headers_json,
                    &fallbacks_json,
                    0.0,
                    &serde_json::json!({
                        "live": true, "kind": "live",
                        "id": crate::store::hash_key(
                            &format!("{}:{}", config.id, channel.id)),
                    }).to_string(),
                );
            }
            Err(e) => bridge::set_status(e),
        }
    });
}

/// Save a past programme to the device (manual only, one at a
/// time, cancellable, progress in the recording note).
fn record_programme(ui: &PlayerWindow, state: &Shared, programme_id: &str) {
    let Some((config, channel, programme, offset)) = guide_programme_at(state, programme_id)
    else {
        return;
    };
    let cancel = {
        let mut s = state.lock().unwrap();
        if !s.prefs.recording_enabled {
            s.recording_note = "حفظ البرامج متوقف من المفتاح أعلاه".into();
            drop(s);
            publish_live(ui, state);
            return;
        }
        if s.recording_busy {
            return;
        }
        s.recording_busy = true;
        s.recording_cancel = Arc::new(AtomicBool::new(false));
        s.recording_note = "يُحفظ البرنامج على الجهاز…".into();
        s.recording_cancel.clone()
    };
    crate::perf::mark("live-record-start");
    publish_live(ui, state);
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let file_name =
            crate::phase4::recording_file_name(&programme.title, programme.start_unix);
        let dest = recordings_dir().join(&file_name);
        // Record beside the final name; rename only on success so
        // a failed re-record never destroys the saved copy.
        let dest_part = dest.with_extension("ts.part");
        let outcome = crate::phase4::resolve_catchup_urls(
            &config,
            &channel,
            &programme,
            offset,
            core::now_unix(),
        )
        .map_err(|e| crate::phase4::RecordError {
            message: e,
            cancelled: false,
        })
        .and_then(|(urls, headers)| {
            let mut last_mb = u64::MAX;
            let state2 = state.clone();
            let weak2 = weak.clone();
            crate::phase4::record_archive(
                &urls,
                &headers,
                &dest_part,
                &cancel,
                &mut move |done, total| {
                    let mb = done / (1024 * 1024);
                    if mb == last_mb {
                        return;
                    }
                    last_mb = mb;
                    {
                        let mut s = state2.lock().unwrap();
                        s.recording_note = match total {
                            Some(t) if t > 0 => format!(
                                "يُحفظ البرنامج… {} من {} ميغابايت",
                                mb,
                                t / (1024 * 1024)
                            ),
                            _ => format!("يُحفظ البرنامج… {mb} ميغابايت"),
                        };
                    }
                    let weak3 = weak2.clone();
                    let state3 = state2.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak3.upgrade() {
                            publish_live(&ui, &state3);
                        }
                    });
                },
            )
        });
        {
            let mut s = state.lock().unwrap();
            s.recording_busy = false;
            match outcome {
                Ok(size) => {
                    let _ = std::fs::rename(&dest_part, &dest);
                    crate::perf::mark("live-record-done");
                    let id = crate::store::hash_key(&format!(
                        "{}:{}:{}",
                        config.id, channel.id, programme.start_unix
                    ))[..12]
                        .to_string();
                    s.live_recordings.retain(|r| r.id != id);
                    s.live_recordings.insert(
                        0,
                        crate::phase4::RecordingMeta {
                            id,
                            title: if programme.title.is_empty() {
                                channel.name.clone()
                            } else {
                                programme.title.clone()
                            },
                            channel_name: channel.name.clone(),
                            playlist_id: config.id.clone(),
                            channel_id: channel.id.clone(),
                            start_unix: programme.start_unix,
                            end_unix: programme.end_unix,
                            saved_at_unix: core::now_unix(),
                            file_name,
                            size_bytes: size,
                        },
                    );
                    s.recording_note = format!(
                        "حُفظ البرنامج على الجهاز ({} ميغابايت)",
                        size / (1024 * 1024)
                    );
                    let recordings = s.live_recordings.clone();
                    drop(s);
                    crate::phase4::save_recordings(&recordings_index_path(), &recordings);
                }
                Err(e) => {
                    s.recording_note = e.message;
                }
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                publish_live(&ui, &state);
            }
        });
    });
}

/// Remember a played channel (ids + name only) and persist.
fn note_recent(state: &Shared, playlist_id: &str, channel: &crate::iptv::Channel) {
    let recents = {
        let mut s = state.lock().unwrap();
        s.live_recents
            .retain(|r| !(r.playlist_id == playlist_id && r.channel_id == channel.id));
        s.live_recents.insert(
            0,
            RecentChannel {
                playlist_id: playlist_id.to_string(),
                channel_id: channel.id.clone(),
                name: channel.name.clone(),
            },
        );
        s.live_recents.truncate(24);
        s.live_recents.clone()
    };
    std::thread::spawn(move || {
        crate::store::save_json_atomic(&live_recents_path(), &recents);
    });
}

/// Quick zap: play the channel before/after the last played one
/// in the current filtered+sorted order (wrapping).
fn zap_channel(state: &Shared, delta: i32) {
    let target = {
        let s = state.lock().unwrap();
        let (Some(pl), Some(cache)) = (&s.live_playlist, &s.live_filter_cache) else {
            return;
        };
        if cache.indices.is_empty() {
            return;
        }
        let last = s
            .live_recents
            .iter()
            .find(|r| r.playlist_id == s.live_current)
            .and_then(|r| {
                cache
                    .indices
                    .iter()
                    .position(|&i| pl.channels.get(i).is_some_and(|c| c.id == r.channel_id))
            });
        let next = match last {
            Some(pos) => {
                (pos as i64 + delta as i64).rem_euclid(cache.indices.len() as i64) as usize
            }
            None => 0,
        };
        cache
            .indices
            .get(next)
            .and_then(|&i| pl.channels.get(i))
            .map(|c| c.id.clone())
    };
    if let Some(id) = target {
        play_channel(state, &id);
    }
}

// ------------------------------------------------ live snapshot
// Plain-store snapshot of one playlist's channel *metadata* so a
// refresh (or cold start) paints instantly and fetches in the
// background. Names/groups/logos/epg ids only: stream URLs, Stalker
// cmds, headers and every credential stay out — Channel's own
// serde already skips url/resolve_cmd/headers, and logo URLs that
// look credential-bearing are dropped outright.

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct LiveSnapshot {
    #[serde(default)]
    playlist_id: String,
    #[serde(default)]
    saved_at_unix: i64,
    #[serde(default)]
    groups: Vec<crate::iptv::Group>,
    #[serde(default)]
    channels: Vec<LiveSnapshotChannel>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct LiveSnapshotChannel {
    id: String,
    name: String,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    logo_url: Option<String>,
    #[serde(default)]
    epg_id: Option<String>,
    #[serde(default)]
    number: Option<u32>,
    /// Archive depth/scheme only — the catch-up source template
    /// may carry a token and never lands in the snapshot.
    #[serde(default)]
    catchup_days: Option<u32>,
    #[serde(default)]
    catchup_type: Option<String>,
}

/// A logo URL is safe to persist only when it carries no userinfo
/// and no credential-looking query parameters.
fn snapshot_logo_url(url: &Option<String>) -> Option<String> {
    let url = url.as_ref()?.trim();
    if url.is_empty() {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if ["username=", "password=", "token=", "api_key", "apikey", "auth="]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return None;
    }
    // user:pass@host userinfo in the authority.
    if let Some((_, rest)) = url.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return None;
        }
    }
    Some(url.to_string())
}

fn live_snapshot_path(playlist_id: &str) -> PathBuf {
    let key = crate::store::hash_key(playlist_id);
    crate::store::sibling(&artwork_dir(), &format!("live-snapshot-{}.json", &key[..16]))
}

fn build_live_snapshot(playlist: &crate::iptv::Playlist) -> LiveSnapshot {
    LiveSnapshot {
        playlist_id: playlist.id.clone(),
        saved_at_unix: core::now_unix(),
        groups: playlist.groups.clone(),
        channels: playlist
            .channels
            .iter()
            .map(|ch| LiveSnapshotChannel {
                id: ch.id.clone(),
                name: ch.name.clone(),
                group: ch.group.clone(),
                group_id: ch.group_id.clone(),
                logo_url: snapshot_logo_url(&ch.logo_url),
                epg_id: ch.epg_id.clone(),
                number: ch.number,
                catchup_days: ch.catchup_days,
                catchup_type: ch.catchup_type.clone(),
            })
            .collect(),
    }
}

fn save_live_snapshot(snap: &LiveSnapshot) {
    crate::store::save_json_atomic(&live_snapshot_path(&snap.playlist_id), snap);
}

/// Snapshot as a displayable playlist (no playable URLs: Xtream
/// taps still resolve from the stream id, M3U/Stalker taps wait
/// for the background fetch — see play_channel).
fn load_live_snapshot(config: &crate::phase4::PlaylistConfig) -> Option<crate::iptv::Playlist> {
    let snap = crate::store::load_json::<LiveSnapshot>(&live_snapshot_path(&config.id))?;
    if snap.playlist_id != config.id || snap.channels.is_empty() {
        return None;
    }
    let channels = snap
        .channels
        .into_iter()
        .map(|ch| crate::iptv::Channel {
            id: ch.id,
            name: ch.name,
            group: ch.group,
            group_id: ch.group_id,
            logo_url: ch.logo_url,
            epg_id: ch.epg_id,
            number: ch.number,
            catchup_days: ch.catchup_days,
            catchup_source: None,
            catchup_type: ch.catchup_type,
            url: None,
            resolve_cmd: None,
            headers: Vec::new(),
        })
        .collect();
    let mut playlist = crate::iptv::Playlist::new(&config.id, &config.name, config.kind, channels);
    if !snap.groups.is_empty() {
        playlist.groups = snap.groups;
        playlist.refresh_groups();
    }
    playlist.fetched_at_unix = snap.saved_at_unix;
    Some(playlist)
}

fn save_playlists(state: &Shared) {
    let (list, favs) = {
        let s = state.lock().unwrap();
        (s.playlists.clone(), s.live_favorites.clone())
    };
    save_slot_json("iptv", &serde_json::json!({"playlists": list, "favorites": favs}));
}

fn refresh_live(ui: &PlayerWindow, state: &Shared) {
    refresh_live_mode(ui, state, true);
}

fn refresh_live_mode(ui: &PlayerWindow, state: &Shared, manual: bool) {
    let config = 'config: {
        let mut s = state.lock().unwrap();
        if s.playlists.is_empty() && !s.live_loaded {
            s.live_loaded = true;
            drop(s);
            let state2 = state.clone();
            let weak = ui.as_weak();
            std::thread::spawn(move || {
                if let Some(v) = load_slot_json::<serde_json::Value>("iptv") {
                    let mut s = state2.lock().unwrap();
                    if let Ok(list) = serde_json::from_value::<Vec<crate::phase4::PlaylistConfig>>(v["playlists"].clone()) {
                        s.playlists = list;
                    }
                    if let Ok(f) = serde_json::from_value::<crate::iptv::Favorites>(v["favorites"].clone()) {
                        s.live_favorites = f;
                    }
                    s.live_fav_version += 1;
                }
                {
                    let recents = crate::store::load_json::<Vec<RecentChannel>>(
                        &live_recents_path(),
                    )
                    .unwrap_or_default();
                    let recordings = rescan_recordings(
                        crate::phase4::load_recordings(&recordings_index_path()),
                    );
                    let mut s = state2.lock().unwrap();
                    s.live_recents = recents;
                    s.live_recordings = recordings;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() { refresh_live(&ui, &state2); }
                });
            });
            return;
        }
        let cfg = s.playlists.iter().find(|p| p.id == s.live_current).cloned()
            .or_else(|| s.playlists.first().cloned());
        if let Some(c) = &cfg {
            // Playlist change resets the pagination window.
            if s.live_playlist.as_ref().is_none_or(|pl| pl.id != c.id) {
                s.live_limit = LIVE_PAGE_SIZE;
            }
            s.live_current = c.id.clone();
        }
        // Auto-refresh gate: saved channels paint instantly and
        // the network leg runs only when due (manual always runs).
        let mut not_due = false;
        if !manual {
            if let Some(c) = &cfg {
                let fetched_at = s
                    .live_playlist
                    .as_ref()
                    .filter(|pl| pl.id == c.id)
                    .map(|pl| pl.fetched_at_unix)
                    .unwrap_or(0);
                if fetched_at > 0
                    && !crate::policy::refresh_due(
                        c.auto_refresh_hours,
                        fetched_at,
                        core::now_unix(),
                        false,
                    )
                {
                    not_due = true;
                }
            }
        }
        if not_due {
            // Sentinel generation: publish saved data, skip fetch.
            break 'config (cfg, u64::MAX);
        }
        s.live_generation += 1;
        // Channels already on screen (fresh or snapshot) stay up
        // while the fetch runs behind them; only a cold screen
        // shows the loading state.
        let showing_current = cfg.as_ref().is_some_and(|c| {
            s.live_playlist.as_ref().is_some_and(|pl| pl.id == c.id && !pl.channels.is_empty())
        });
        if showing_current {
            s.live_state = LoadState::Ready;
            if s.live_snapshot_only {
                s.live_note = "محفوظة — تحديث بالخلفية".into();
            }
        } else {
            s.live_state = LoadState::Loading;
        }
        (cfg, s.live_generation)
    };
    publish_live(ui, state);
    if config.1 == u64::MAX {
        // Auto-refresh not due; still pick up any live recording
        // finished since the last visit.
        let state2 = state.clone();
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let recordings = rescan_recordings(
                crate::phase4::load_recordings(&recordings_index_path()),
            );
            state2.lock().unwrap().live_recordings = recordings;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    publish_live(&ui, &state2);
                }
            });
        });
        return;
    }
    let (Some(config), generation) = config else {
        let mut s = state.lock().unwrap();
        s.live_state = LoadState::Empty;
        s.live_note = "لا توجد قوائم بعد — إضافة قائمة M3U أو Xtream أو Stalker".into();
        drop(s);
        publish_live(ui, state);
        return;
    };
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        // Instant paint: install the metadata snapshot (if this
        // playlist is not already showing fresh channels) before
        // any network work, then fetch behind it.
        let needs_snapshot = {
            let s = state.lock().unwrap();
            s.live_generation == generation
                && s.live_playlist.as_ref().is_none_or(|pl| pl.id != config.id)
        };
        // Cached guide paints with the snapshot; a failed guide
        // refresh later keeps it instead of blanking now/next.
        if let Some((data, _fresh)) = crate::phase4::load_epg_cache_named(
            &live_epg_cache_path(&config.id),
            &config.id,
            core::now_unix(),
        ) {
            let mut s = state.lock().unwrap();
            if s.live_generation == generation
                && s.live_playlist.as_ref().is_none_or(|pl| pl.id != config.id)
            {
                s.live_guide = data.guide;
                s.live_guide_names = data.names;
            }
        }
        if needs_snapshot {
            if let Some(pl) = load_live_snapshot(&config) {
                let n = pl.channels.len();
                let installed = {
                    let mut s = state.lock().unwrap();
                    if s.live_generation == generation
                        && s.live_playlist.as_ref().is_none_or(|cur| cur.id != config.id)
                    {
                        s.live_playlist = Some(pl);
                        s.live_playlist_gen += 1;
                        s.live_snapshot_only = true;
                        s.live_limit = LIVE_PAGE_SIZE;
                        s.live_state = LoadState::Ready;
                        s.live_note = format!("محفوظة — تحديث بالخلفية • {n} قناة");
                        true
                    } else {
                        false
                    }
                };
                if installed {
                    crate::perf::mark(&format!("live-snapshot-shown {n}"));
                    let weak2 = weak.clone();
                    let state2 = state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak2.upgrade() { publish_live(&ui, &state2); }
                    });
                }
            }
        }
        let t0 = Instant::now();
        crate::perf::mark("live-fetch-start");
        let result = crate::phase4::fetch_playlist_fast(&config);
        let ms = t0.elapsed().as_millis();
        crate::perf::mark(&format!("live-fetch-done {ms}ms"));
        let mut snapshot_to_save = None;
        let mut guide_fetch = None;
        {
            let mut s = state.lock().unwrap();
            if s.live_generation != generation { return; }
            match result {
                Ok(fetched) => {
                    let pl = fetched.playlist;
                    guide_fetch = fetched.guide;
                    s.live_stage_line =
                        crate::policy::stage_summary(&fetched.stages);
                    for line in fetched.timings.lines(match config.kind {
                        crate::iptv::PlaylistKind::M3u => "m3u",
                        crate::iptv::PlaylistKind::Xtream => "xtream",
                        crate::iptv::PlaylistKind::Stalker => "stalker",
                    }) {
                        crate::perf::mark(&line);
                    }
                    let n = pl.channels.len();
                    s.live_note = format!("{} قناة • {} مجموعة • جُلبت في {}ms", n, pl.groups.len(), ms);
                    if !fetched.warnings.is_empty() {
                        s.live_note = format!("{} • {}", s.live_note, fetched.warnings.join(" • "));
                    }
                    if s.live_playlist.as_ref().is_none_or(|cur| cur.id != pl.id) {
                        s.live_limit = LIVE_PAGE_SIZE;
                    }
                    snapshot_to_save = Some(build_live_snapshot(&pl));
                    // Account block is shown, not discarded: status,
                    // expiry, connections + panel clock offset for
                    // timeshift stamps.
                    if let Some(account) = &fetched.account {
                        s.live_account_line =
                            crate::phase4::account_info_line(account, core::now_unix());
                        s.live_panel_offset_secs =
                            account.panel_offset_secs(core::now_unix());
                    }
                    let same_playlist = s
                        .live_playlist
                        .as_ref()
                        .is_some_and(|cur| cur.id == pl.id);
                    s.live_playlist = Some(pl);
                    if !same_playlist {
                        s.vod_movies = None;
                        s.vod_series = None;
                        s.vod_filter_key.clear();
                        s.live_guide_names.clear();
                        // Another playlist's guide must not label
                        // these channels; its own cache loads above
                        // on the next refresh if present.
                        s.live_guide.clear();
                        s.live_account_line = if fetched.account.is_some() {
                            s.live_account_line.clone()
                        } else {
                            String::new()
                        };
                    }
                    s.live_playlist_gen += 1;
                    s.live_snapshot_only = false;
                    // A successful live fetch proves connectivity:
                    // clear any stale offline banner from home sync.
                    s.offline = false;
                    s.live_state = if n == 0 { LoadState::Empty } else { LoadState::Ready };
                }
                Err(e) => {
                    // Keep whatever is on screen (snapshot or the
                    // previous fetch) instead of blanking 20k rows
                    // over one failed refresh.
                    let showing_current = s.live_playlist.as_ref()
                        .is_some_and(|pl| pl.id == config.id && !pl.channels.is_empty());
                    if showing_current {
                        s.live_state = LoadState::Ready;
                        s.live_note = format!("تعذّر التحديث — تُعرض القنوات المحفوظة: {e}");
                    } else {
                        s.live_state = LoadState::Error;
                        s.live_note = e;
                    }
                }
            }
        }
        // Persist metadata for the next instant paint (worker
        // thread; atomic tmp+rename via store.rs).
        if let Some(pl) = snapshot_to_save {
            save_live_snapshot(&pl);
        }
        let weak2 = weak.clone();
        let state2 = state.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() { publish_live(&ui, &state2); }
        });
        // EPG guide arrives behind the channel list; never gates
        // it, and the guide stage terminates by deadline with an
        // Arabic reason (cached guide stands on failure/timeout).
        if let Some(guide_fetch) = guide_fetch {
            let deadline =
                Duration::from_secs(crate::policy::LoadStage::Guide.deadline_secs());
            match guide_fetch.wait_deadline(deadline) {
                Some(Some(mut data)) => {
                    let mut cache_to_save = None;
                    let installed = {
                        let mut s = state.lock().unwrap();
                        if s.live_generation == generation {
                            if let Some(pl) = &s.live_playlist {
                                let mapped: Vec<String> =
                                    config.epg_mapping.values().cloned().collect();
                                crate::phase4::prune_guide_to_playlist_extra(
                                    &mut data.guide,
                                    pl,
                                    &mapped,
                                );
                            }
                            data.names
                                .retain(|key, _| data.guide.contains_key(key));
                            let programmes = data.programme_count();
                            cache_to_save = Some(data.clone());
                            s.live_guide = data.guide;
                            s.live_guide_names = data.names;
                            s.live_playlist_gen += 1;
                            s.live_stage_line = format!(
                                "{} • {}",
                                s.live_stage_line,
                                crate::policy::StageOutcome::Loaded(programmes)
                                    .arabic(crate::policy::LoadStage::Guide)
                            );
                            true
                        } else {
                            false
                        }
                    };
                    if installed {
                        crate::perf::mark("live-guide-shown");
                        if let Some(data) = cache_to_save {
                            crate::phase4::save_epg_cache_named(
                                &live_epg_cache_path(&config.id),
                                &config.id,
                                &data.guide,
                                &data.names,
                                core::now_unix(),
                            );
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                publish_live(&ui, &state);
                            }
                        });
                    }
                }
                Some(None) => {
                    crate::perf::mark("live-guide-kept-cache");
                    let mut s = state.lock().unwrap();
                    if s.live_generation == generation {
                        s.live_stage_line = format!(
                            "{} • {}",
                            s.live_stage_line,
                            crate::policy::StageOutcome::Failed(
                                "تعذّر جلب الدليل — يُعرض المحفوظ".into(),
                            )
                            .arabic(crate::policy::LoadStage::Guide)
                        );
                    }
                    drop(s);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            publish_live(&ui, &state);
                        }
                    });
                }
                None => {
                    crate::perf::mark("live-guide-deadline");
                    let mut s = state.lock().unwrap();
                    if s.live_generation == generation {
                        s.live_stage_line = format!(
                            "{} • {}",
                            s.live_stage_line,
                            crate::policy::StageOutcome::Failed(format!(
                                "انتهت مهلة الدليل ({} ثانية) — يُعرض المحفوظ",
                                crate::policy::LoadStage::Guide.deadline_secs()
                            ))
                            .arabic(crate::policy::LoadStage::Guide)
                        );
                    }
                    drop(s);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            publish_live(&ui, &state);
                        }
                    });
                }
            }
        }
    });
}

/// Merge recordings found on disk (live stream-record files the
/// player process wrote) into the index: unknown `.ts` files
/// become listable/playable/deletable entries. Metadata only.
fn rescan_recordings(
    mut recordings: Vec<crate::phase4::RecordingMeta>,
) -> Vec<crate::phase4::RecordingMeta> {
    let dir = recordings_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return recordings;
    };
    let known: HashSet<String> =
        recordings.iter().map(|r| r.file_name.clone()).collect();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if known.contains(&name) || !name.ends_with(".ts") {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            continue;
        }
        let title = name
            .trim_end_matches(".ts")
            .replace('_', " ")
            .trim()
            .to_string();
        recordings.insert(
            0,
            crate::phase4::RecordingMeta {
                id: crate::store::hash_key(&name)[..12].to_string(),
                title: if title.is_empty() {
                    "تسجيل بث حي".into()
                } else {
                    title
                },
                channel_name: String::new(),
                playlist_id: String::new(),
                channel_id: String::new(),
                start_unix: 0,
                end_unix: 0,
                saved_at_unix: core::now_unix(),
                file_name: name,
                size_bytes: size,
            },
        );
    }
    recordings.truncate(100);
    recordings
}

fn play_channel(state: &Shared, channel_id: &str) {
    let (config, channel, snapshot_only, record_armed) = {
        let mut s = state.lock().unwrap();
        s.live_catchup_channel.clear();
        let cfg = s.playlists.iter().find(|p| p.id == s.live_current).cloned();
        let ch = s.live_playlist.as_ref().and_then(|pl| pl.channel_by_id(channel_id).cloned());
        let armed = s.prefs.live_record_armed && s.prefs.recording_enabled;
        (cfg, ch, s.live_snapshot_only, armed)
    };
    let (Some(config), Some(channel)) = (config, channel) else { return };
    if snapshot_only
        && !channel.is_playable()
        && !channel.needs_resolve()
        && config.kind != crate::iptv::PlaylistKind::Xtream
    {
        bridge::set_status(
            "القنوات المحفوظة تُحدَّث بالخلفية الآن — انتظر لحظة ثم جرّب مجددًا".into(),
        );
        return;
    }
    note_recent(state, &config.id, &channel);
    // Live recording (manual arm): mpv stream-record writes the
    // playing stream to the recordings dir — one connection.
    let record_path = if record_armed {
        let dir = recordings_dir();
        let _ = std::fs::create_dir_all(&dir);
        let name = crate::phase4::recording_file_name(&channel.name, core::now_unix());
        dir.join(name).to_string_lossy().to_string()
    } else {
        String::new()
    };
    std::thread::spawn(move || {
        match crate::phase4::resolve_channel_url(&config, &channel) {
            Ok((url, headers)) => {
                let headers_json = serde_json::Value::Object(
                    headers
                        .iter()
                        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                        .collect(),
                )
                .to_string();
                // Xtream container fallback: ts <-> m3u8 of the
                // same stream, tried after reconnects exhaust.
                let fallbacks_json = if config.kind
                    == crate::iptv::PlaylistKind::Xtream
                {
                    let alt = if let Some(base) = url.strip_suffix(".m3u8") {
                        Some(format!("{base}.ts"))
                    } else if let Some(base) = url.strip_suffix(".ts") {
                        Some(format!("{base}.m3u8"))
                    } else {
                        None
                    };
                    match alt {
                        Some(alt) => serde_json::json!([{
                            "url": alt,
                            "headers": serde_json::Value::Object(
                                headers
                                    .into_iter()
                                    .map(|(k, v)| (k, serde_json::Value::String(v)))
                                    .collect(),
                            ),
                        }])
                        .to_string(),
                        None => "[]".to_string(),
                    }
                } else {
                    "[]".to_string()
                };
                bridge::clear_sidecar();
                bridge::play_stream_with_record(
                    &url,
                    &channel.name,
                    "",
                    &headers_json,
                    &fallbacks_json,
                    0.0,
                    &serde_json::json!({
                        "live": true, "kind": "live",
                        "id": crate::store::hash_key(
                            &format!("{}:{}", config.id, channel.id)),
                    }).to_string(),
                    &record_path,
                );
            }
            Err(e) => bridge::set_status(e),
        }
    });
}

fn run_health_check(ui: &PlayerWindow, state: &Shared) {
    if state.lock().unwrap().live_snapshot_only {
        // Snapshot channels have no URLs to probe; probing them
        // would report every channel as dead.
        state.lock().unwrap().live_note =
            "انتظر اكتمال تحديث القنوات قبل فحص الصحة".into();
        publish_live(ui, state);
        return;
    }
    let (config, channels) = {
        let s = state.lock().unwrap();
        (s.playlists.iter().find(|p| p.id == s.live_current).cloned(),
         s.live_playlist.as_ref().map(|pl| pl.channels.clone()).unwrap_or_default())
    };
    let Some(config) = config else { return };
    if channels.is_empty() { return; }
    {
        let mut s = state.lock().unwrap();
        s.live_note = "فحص الصحة جارٍ…".into();
    }
    publish_live(ui, state);
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        // Strict policy: opt-in enforced by caller toggle/button,
        // Xtream/Stalker exactly 1 concurrent, never during
        // playback (shell has no playback; channel tap cancels by
        // generation), refusal 403/429/451 stops the whole run.
        let mut checker = crate::iptv::HealthChecker::new(
            crate::iptv::HealthPolicy::new(config.kind, true, 8), channels.len());
        let t0 = Instant::now();
        let now_ms = |t0: &Instant| t0.elapsed().as_millis() as u64;
        let _ = checker.start(now_ms(&t0), channels.len());
        let (mut ok, mut bad) = (0usize, 0usize);
        let mut stopped = String::new();
        loop {
            match checker.try_dispatch(now_ms(&t0)) {
                Some(idx) => {
                    let ch = &channels[idx];
                    let status = crate::phase4::resolve_channel_url(&config, ch)
                        .ok()
                        .and_then(|(url, headers)| crate::phase4::health_probe(&url, &headers));
                    match status { Some(s) if crate::iptv::health_status_is_ok(s) => ok += 1, _ => bad += 1 }
                    let ev = checker.on_result(now_ms(&t0), status, None);
                    if matches!(ev, crate::iptv::HealthEvent::StoppedRefusal { .. }) {
                        stopped = " — توقف الفحص: المزود رفض (حماية حسابك)".into();
                        break;
                    }
                    if matches!(ev, crate::iptv::HealthEvent::Finished) { break; }
                }
                None => {
                    if checker.is_done() { break; }
                    std::thread::sleep(Duration::from_millis(200));
                    if t0.elapsed() > Duration::from_secs(600) { break; }
                }
            }
        }
        crate::perf::mark(&format!("live-health ok={ok} bad={bad}"));
        {
            let mut s = state.lock().unwrap();
            s.live_note = format!("فحص الصحة: {ok} تعمل، {bad} لا تستجيب{stopped}");
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() { publish_live(&ui, &state); }
        });
    });
}

fn publish_upcoming(ui: &PlayerWindow, state: &Shared) {
    let (items, anime, st, note, notify) = {
        let s = state.lock().unwrap();
        let now = core::now_unix();
        let tz = crate::phase4::SA_TZ_OFFSET_SECS;
        let mut rows: Vec<LinkItem> = Vec::new();
        for g in crate::upcoming::group_by_day(&s.upcoming_items, now, tz, true) {
            rows.push(LinkItem { id: format!("day:{}", g.date.to_string_iso()).into(), label: g.label_ar.clone().into(), detail: "".into() });
            for it in &g.items {
                let cd = crate::upcoming::countdown(it, now, tz);
                let detail = cd.map(|c| c.label_ar).unwrap_or_default();
                let ep = it.episode_label_ar();
                let label = if ep.is_empty() { it.title.clone() } else { format!("{} — {}", it.title, ep) };
                rows.push(LinkItem { id: it.id.clone().into(), label: label.into(), detail: detail.into() });
            }
        }
        let anime: Vec<TileItem> = s.upcoming_anime.iter().take(50).map(|a| TileItem {
            id: format!("anilist:{}", a.id).into(), title: a.title.clone().into(),
            subtitle: a.status_label_ar().into(),
            image: slint::Image::default(), has_image: false, wide: false,
            badge: SharedString::default(),
        }).collect();
        (rows, anime, s.upcoming_state, s.upcoming_note.clone(), s.prefs.notify_enabled)
    };
    ui.set_upcoming_items(ModelRc::new(VecModel::from(items)));
    ui.set_upcoming_anime(ModelRc::new(VecModel::from(anime)));
    ui.set_upcoming_state(st);
    ui.set_upcoming_note(note.into());
    ui.set_notify_enabled(notify);
}

fn check_release_notifications(state: &Shared) {
    let (items, prefs_notify, followed_actors, already) = {
        let s = state.lock().unwrap();
        (s.upcoming_items.clone(), s.prefs.notify_enabled,
         s.prefs.followed_actors.clone(),
         s.prefs.notified.keys().cloned().collect::<HashSet<String>>())
    };
    if !prefs_notify { return; }
    let mut np = crate::upcoming::NotifyPrefs::default();
    np.enabled = true;
    np.followed_person_ids = followed_actors.into_iter().collect();
    np.followed_title_ids = items.iter().map(|i| i.title_id.clone()).collect();
    let now = core::now_unix();
    let due = crate::upcoming::due_notifications(&items, &np, &already, now, crate::phase4::SA_TZ_OFFSET_SECS);
    // Schedule near-future releases too (next 7 days) via alarm.
    let mut scheduled: Vec<(String, String, String, i64)> = Vec::new();
    for it in &items {
        let rel = it.effective_unix(crate::phase4::SA_TZ_OFFSET_SECS).unwrap_or(0);
        if rel > now && rel < now + 7 * 86400 && !already.contains(&it.dedupe_id()) {
            scheduled.push((it.dedupe_id(), "EMBER".into(),
                format!("صدر الآن: {}", it.title), rel * 1000));
        }
    }
    if due.is_empty() && scheduled.is_empty() { return; }
    {
        let mut s = state.lock().unwrap();
        for n in &due { s.prefs.notified.insert(n.dedupe_id.clone(), now); }
        for (id, _, _, _) in &scheduled { s.prefs.notified.insert(id.clone(), now); }
        s.prefs.notified = crate::upcoming::prune_notified(&s.prefs.notified, now, 30 * 86400);
    }
    save_prefs(state);
    for n in due { bridge::notify_release(&n.dedupe_id, "EMBER", &n.body_ar, 0); }
    for (id, t, b, ms) in scheduled { bridge::notify_release(&id, &t, &b, ms); }
}

fn refresh_upcoming(ui: &PlayerWindow, state: &Shared) {
    let (library, followed, generation) = {
        let mut s = state.lock().unwrap();
        s.upcoming_generation += 1;
        s.upcoming_state = LoadState::Loading;
        let lib: Vec<crate::phase4::UpcomingLibraryItem> = s.library.iter()
            .map(|i| (i.content_type.clone(), i.content_id.clone(), i.name.clone(), i.poster.clone())).collect();
        (lib, s.prefs.followed_actors.clone(), s.upcoming_generation)
    };
    publish_upcoming(ui, state);
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let t0 = Instant::now();
        crate::perf::mark("upcoming-fetch-start");
        let key = secret_slot("tmdb");
        let items = crate::phase4::fetch_upcoming(key.as_ref(), &library, &followed);
        let anime = crate::phase4::fetch_anilist_seasonal().unwrap_or_default();
        let ms = t0.elapsed().as_millis();
        crate::perf::mark(&format!("upcoming-fetch-done {ms}ms items={} anime={}", items.len(), anime.len()));
        {
            let mut s = state.lock().unwrap();
            if s.upcoming_generation != generation { return; }
            s.upcoming_note = if key.is_none() {
                "العد التنازلي يحتاج مفتاح TMDB من الإعدادات — أنمي الموسم يعمل بدونه".into()
            } else {
                format!("{} إصدار قادم من مكتبتك • أنمي الموسم {} • {}ms", items.len(), anime.len(), ms)
            };
            s.upcoming_state = if items.is_empty() && anime.is_empty() { LoadState::Empty } else { LoadState::Ready };
            s.upcoming_items = items;
            s.upcoming_anime = anime;
        }
        check_release_notifications(&state);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() { publish_upcoming(&ui, &state); }
        });
    });
}

fn finish_add_playlist(ui: &PlayerWindow, state: &Shared, user: &str, secret: &str) {
    bridge::set_secure_window(false);
    // Take (and clear) the pending values: a pasted link may carry
    // credentials and must not linger in state after the add.
    let (kind, url) = {
        let mut s = state.lock().unwrap();
        s.pending_playlist_user.clear();
        (
            std::mem::take(&mut s.pending_playlist_kind),
            std::mem::take(&mut s.pending_playlist_url),
        )
    };
    if url.is_empty() { return; }
    let id = format!("pl{}", core::now_unix());
    let name = match kind.as_str() {
        "xtream" => format!("Xtream {}", crate::iptv::redact_url_host(&url)),
        "stalker" => format!("Stalker {}", crate::iptv::redact_url_host(&url)),
        _ => format!("M3U {}", crate::iptv::redact_url_host(&url)),
    };
    let config = match kind.as_str() {
        "xtream" => crate::phase4::PlaylistConfig::new_xtream(id, name, url, user, secret),
        "stalker" => crate::phase4::PlaylistConfig::new_stalker(id, name, url, secret),
        _ => crate::phase4::PlaylistConfig::new_m3u(id, name, url),
    };
    if let Err(e) = config.validate() {
        state.lock().unwrap().live_note = e;
        publish_live(ui, state);
        return;
    }
    {
        let mut s = state.lock().unwrap();
        // Re-adding the same account/link selects the existing
        // playlist instead of stacking duplicates.
        let existing = s.playlists.iter().find(|p| {
            p.kind == config.kind
                && p.url == config.url
                && p.username == config.username
                && p.password == config.password
                && p.mac == config.mac
        }).map(|p| p.id.clone());
        match existing {
            Some(id) => {
                s.live_current = id;
                s.live_note = "هذه القائمة مضافة من قبل — تم اختيارها".into();
            }
            None => {
                s.live_current = config.id.clone();
                s.playlists.push(config);
            }
        }
        s.live_group.clear();
        s.live_query.clear();
        s.live_limit = LIVE_PAGE_SIZE;
    }
    let st2 = state.clone();
    std::thread::spawn(move || save_playlists(&st2));
    refresh_live(ui, state);
}


// ------------------------------------------------ transfer (0.5.4)

fn current_playlist_config(state: &Shared) -> Option<crate::phase4::PlaylistConfig> {
    let s = state.lock().unwrap();
    s.playlists
        .iter()
        .find(|p| p.id == s.live_current)
        .cloned()
}

/// Mutate the current playlist config, persist (encrypted), and
/// optionally refresh so the change applies immediately.
fn update_current_playlist(
    ui: &PlayerWindow,
    state: &Shared,
    refresh: bool,
    mutate: impl FnOnce(&mut crate::phase4::PlaylistConfig),
) {
    {
        let mut s = state.lock().unwrap();
        let current = s.live_current.clone();
        if let Some(config) = s.playlists.iter_mut().find(|p| p.id == current) {
            mutate(config);
        }
    }
    let state2 = state.clone();
    std::thread::spawn(move || save_playlists(&state2));
    if refresh {
        refresh_live(ui, state);
    } else {
        publish_live(ui, state);
    }
}

fn select_live_section(ui: &PlayerWindow, state: &Shared, section: &str) {
    let kind = match section {
        "movie" => Some(crate::iptv::VodKind::Movie),
        "series" => Some(crate::iptv::VodKind::Series),
        _ => None,
    };
    let needs_fetch = {
        let mut s = state.lock().unwrap();
        if kind.is_some() && !s.prefs.vod_enabled {
            return;
        }
        if s.live_section != section {
            // A movie group/query/favourites filter must never
            // silently hide the series section (or vice versa).
            s.vod_group.clear();
            s.live_query.clear();
            s.live_favorites_only = false;
            s.vod_filter_key.clear();
        }
        s.live_section = section.to_string();
        s.vod_limit = LIVE_PAGE_SIZE;
        s.live_limit = LIVE_PAGE_SIZE;
        match kind {
            Some(crate::iptv::VodKind::Movie) => s
                .vod_movies
                .as_ref()
                .is_none_or(|cache| cache.playlist_id != s.live_current),
            Some(crate::iptv::VodKind::Series) => s
                .vod_series
                .as_ref()
                .is_none_or(|cache| cache.playlist_id != s.live_current),
            None => false,
        }
    };
    publish_live(ui, state);
    if let (Some(kind), true) = (kind, needs_fetch) {
        fetch_vod_section_ui(ui, state, kind);
    }
}

/// Lazy VOD section fetch (bounded stages; failure keeps any
/// previously loaded section and says why in Arabic).
fn fetch_vod_section_ui(ui: &PlayerWindow, state: &Shared, kind: crate::iptv::VodKind) {
    let Some(config) = current_playlist_config(state) else {
        let mut s = state.lock().unwrap();
        s.vod_state = LoadState::Empty;
        s.vod_note = "لا توجد قوائم بعد — إضافة قائمة أولًا".into();
        drop(s);
        publish_live(ui, state);
        return;
    };
    let generation = {
        let mut s = state.lock().unwrap();
        match kind {
            crate::iptv::VodKind::Movie => s.vod_generation_movie += 1,
            crate::iptv::VodKind::Series => s.vod_generation_series += 1,
        }
        let has_cache = match kind {
            crate::iptv::VodKind::Movie => s.vod_movies.is_some(),
            crate::iptv::VodKind::Series => s.vod_series.is_some(),
        };
        if !has_cache {
            s.vod_state = LoadState::Loading;
            s.vod_note = format!("يُحمَّل قسم {}…", kind.arabic());
        }
        match kind {
            crate::iptv::VodKind::Movie => s.vod_generation_movie,
            crate::iptv::VodKind::Series => s.vod_generation_series,
        }
    };
    publish_live(ui, state);
    crate::perf::mark(&format!("live-vod-fetch-{}", kind.key()));
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let result = crate::phase4::fetch_vod_section(&config, kind);
        {
            let mut s = state.lock().unwrap();
            let current_generation = match kind {
                crate::iptv::VodKind::Movie => s.vod_generation_movie,
                crate::iptv::VodKind::Series => s.vod_generation_series,
            };
            if current_generation != generation || s.live_current != config.id {
                return;
            }
            match result {
                Ok(section) => {
                    for line in section.timings.lines(kind.key()) {
                        crate::perf::mark(&line);
                    }
                    s.live_stage_line =
                        crate::policy::stage_summary(&section.stages);
                    let count = section.items.len();
                    let cache = VodCache {
                        playlist_id: config.id.clone(),
                        groups: section.groups,
                        items: section.items,
                    };
                    match kind {
                        crate::iptv::VodKind::Movie => s.vod_movies = Some(cache),
                        crate::iptv::VodKind::Series => s.vod_series = Some(cache),
                    }
                    s.vod_filter_key.clear();
                    s.vod_state = if count == 0 {
                        LoadState::Empty
                    } else {
                        LoadState::Ready
                    };
                    s.vod_note = format!(
                        "{} عمل • جُلبت في {}ms{}",
                        count,
                        section.elapsed_ms,
                        if section.warnings.is_empty() {
                            String::new()
                        } else {
                            format!(" • {}", section.warnings.join(" • "))
                        }
                    );
                }
                Err(e) => {
                    let has_cache = match kind {
                        crate::iptv::VodKind::Movie => s.vod_movies.is_some(),
                        crate::iptv::VodKind::Series => s.vod_series.is_some(),
                    };
                    if has_cache {
                        s.vod_state = LoadState::Ready;
                        s.vod_note =
                            format!("تعذّر تحديث القسم — يُعرض المحفوظ: {e}");
                    } else {
                        s.vod_state = LoadState::Error;
                        s.vod_note = e;
                    }
                }
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                publish_live(&ui, &state);
            }
        });
    });
}

/// Open the VOD detail sheet: cached item paints instantly,
/// detail (movie info / episodes) loads behind it.
fn open_vod_detail(ui: &PlayerWindow, state: &Shared, item_id: &str) {
    let (config, item) = {
        let mut s = state.lock().unwrap();
        let item = [&s.vod_movies, &s.vod_series]
            .into_iter()
            .flatten()
            .flat_map(|cache| cache.items.iter())
            .find(|item| item.id == item_id)
            .cloned();
        let Some(item) = item else { return };
        s.vod_detail_open = true;
        s.vod_detail_item = Some(item.clone());
        s.vod_detail_episodes = Vec::new();
        s.vod_detail_note = String::new();
        s.vod_detail_state = LoadState::Loading;
        s.vod_detail_generation += 1;
        (
            s.playlists
                .iter()
                .find(|p| p.id == s.live_current)
                .cloned(),
            item,
        )
    };
    let generation = state.lock().unwrap().vod_detail_generation;
    publish_live(ui, state);
    let Some(config) = config else { return };
    let state = state.clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let result = crate::phase4::fetch_vod_detail(&config, &item);
        {
            let mut s = state.lock().unwrap();
            if s.vod_detail_generation != generation || !s.vod_detail_open {
                return;
            }
            match result {
                Ok((item, episodes)) => {
                    let empty_series =
                        item.kind == crate::iptv::VodKind::Series && episodes.is_empty();
                    s.vod_detail_item = Some(item);
                    s.vod_detail_episodes = episodes;
                    s.vod_detail_state = LoadState::Ready;
                    s.vod_detail_note = if empty_series {
                        "لا تتوفر حلقات لهذا العمل لدى المزود".into()
                    } else {
                        String::new()
                    };
                }
                Err(e) => {
                    s.vod_detail_state = LoadState::Error;
                    s.vod_detail_note = e;
                }
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                publish_live(&ui, &state);
            }
        });
    });
}

fn headers_json(headers: &[(String, String)]) -> String {
    serde_json::Value::Object(
        headers
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect(),
    )
    .to_string()
}

fn play_vod_movie(state: &Shared) {
    let (config, item) = {
        let s = state.lock().unwrap();
        (
            s.playlists
                .iter()
                .find(|p| p.id == s.live_current)
                .cloned(),
            s.vod_detail_item.clone(),
        )
    };
    let (Some(config), Some(item)) = (config, item) else {
        return;
    };
    crate::perf::mark("live-vod-play");
    std::thread::spawn(move || {
        match crate::phase4::resolve_vod_url(&config, &item) {
            Ok((url, headers)) => {
                bridge::clear_sidecar();
                bridge::play_stream(
                    &url,
                    &item.name,
                    "",
                    &headers_json(&headers),
                    "[]",
                    0.0,
                    "",
                );
            }
            Err(e) => bridge::set_status(e),
        }
    });
}

fn play_vod_episode(state: &Shared, episode_id: &str) {
    let (config, episode, title, identity_json) = {
        let s = state.lock().unwrap();
        let pos = s.vod_detail_episodes.iter().position(|e| e.id == episode_id);
        let (next_id, next_label) = pos
            .and_then(|i| s.vod_detail_episodes.get(i + 1))
            .map(|next| {
                (
                    format!("vod:{}", next.id),
                    next_episode_label(next.season, next.number),
                )
            })
            .unwrap_or_default();
        (
            s.playlists
                .iter()
                .find(|p| p.id == s.live_current)
                .cloned(),
            s.vod_detail_episodes
                .iter()
                .find(|e| e.id == episode_id)
                .cloned(),
            s.vod_detail_item
                .as_ref()
                .map(|item| item.name.clone())
                .unwrap_or_default(),
            serde_json::json!({ "next_id": next_id, "next_label": next_label }).to_string(),
        )
    };
    let (Some(config), Some(episode)) = (config, episode) else {
        return;
    };
    crate::perf::mark("live-vod-episode-play");
    std::thread::spawn(move || {
        match crate::phase4::resolve_episode_url(&config, &episode) {
            Ok((url, headers)) => {
                bridge::clear_sidecar();
                bridge::play_stream(
                    &url,
                    &format!("{title} — {}", episode.label()),
                    "",
                    &headers_json(&headers),
                    "[]",
                    0.0,
                    &identity_json,
                );
            }
            Err(e) => bridge::set_status(e),
        }
    });
}

/// Playlist options routing (cycle/entry/toggle per option).
fn handle_live_option(ui: &PlayerWindow, state: &Shared, option_id: &str) {
    match option_id {
        "ua" => request_text_edit(ui, "playlist-ua"),
        "extra-epg" => request_text_edit(ui, "playlist-epg-url"),
        "dns" => update_current_playlist(ui, state, true, |config| {
            config.dns = crate::policy::DnsChoice::from_key(&config.dns)
                .next()
                .key()
                .to_string();
        }),
        "refresh" => update_current_playlist(ui, state, false, |config| {
            config.auto_refresh_hours =
                crate::policy::next_auto_refresh(config.auto_refresh_hours);
        }),
        "epg-offset" => update_current_playlist(ui, state, true, |config| {
            // Cycle +30 steps, wrapping past +12h to -12h.
            let next = config.epg_offset_min + 30;
            config.epg_offset_min = if next > 720 { -720 } else { next };
        }),
        "regions" => update_current_playlist(ui, state, true, |config| {
            config.epg_regions =
                crate::policy::next_region_preset(&config.epg_regions)
                    .0
                    .to_string();
        }),
        "correction" => update_current_playlist(ui, state, false, |config| {
            config.catchup_correction_min =
                crate::policy::step_catchup_correction(
                    config.catchup_correction_min,
                    1,
                );
            if config.catchup_correction_min >= crate::policy::CATCHUP_CORRECTION_MAX_MIN {
                config.catchup_correction_min =
                    -crate::policy::CATCHUP_CORRECTION_MAX_MIN;
            }
        }),
        "prefer-m3u8" => update_current_playlist(ui, state, false, |config| {
            config.prefer_m3u8_catchup = !config.prefer_m3u8_catchup;
        }),
        _ => {}
    }
}

fn wire_phase4(ui: &PlayerWindow, state: &Shared) {
    macro_rules! cb {
        ($method:ident, $body:expr) => {{
            let weak = ui.as_weak();
            let state = state.clone();
            ui.$method(move || {
                if let Some(ui) = weak.upgrade() { let f: &dyn Fn(&PlayerWindow, &Shared) = &$body; f(&ui, &state); }
            });
        }};
    }
    cb!(on_live_refresh, |ui: &PlayerWindow, st: &Shared| {
        let section = st.lock().unwrap().live_section.clone();
        match section.as_str() {
            "movie" => fetch_vod_section_ui(ui, st, crate::iptv::VodKind::Movie),
            "series" => fetch_vod_section_ui(ui, st, crate::iptv::VodKind::Series),
            _ => refresh_live(ui, st),
        }
    });
    cb!(on_live_health, |ui: &PlayerWindow, st: &Shared| run_health_check(ui, st));
    cb!(on_upcoming_refresh, |ui: &PlayerWindow, st: &Shared| refresh_upcoming(ui, st));
    cb!(on_upcoming_check_notify, |ui: &PlayerWindow, st: &Shared| {
        check_release_notifications(st);
        publish_upcoming(ui, st);
    });
    cb!(on_live_search, |ui: &PlayerWindow, st: &Shared| {
        request_text_edit(ui, "live-search");
        let _ = st;
    });
    cb!(on_live_playlist_remove, |ui: &PlayerWindow, st: &Shared| {
        let removed = {
            let mut s = st.lock().unwrap();
            let cur = s.live_current.clone();
            s.playlists.retain(|p| p.id != cur);
            s.live_current = s.playlists.first().map(|p| p.id.clone()).unwrap_or_default();
            s.live_playlist = None;
            s.live_guide.clear();
            s.live_account_line.clear();
            s.guide_open = false;
            s.live_playlist_gen += 1;
            s.live_snapshot_only = false;
            s.live_limit = LIVE_PAGE_SIZE;
            cur
        };
        let st2 = st.clone();
        std::thread::spawn(move || {
            save_playlists(&st2);
            // The removed playlist's metadata snapshot goes too.
            let _ = std::fs::remove_file(live_snapshot_path(&removed));
            let _ = std::fs::remove_file(live_epg_cache_path(&removed));
        });
        refresh_live(ui, st);
    });
    // Pagination: grow the published window by one page. Filter and
    // labels are cached, so this costs O(window), not O(playlist).
    // Coordinator: app.slint forwards live-more from LiveScreen.
    cb!(on_live_more, |ui: &PlayerWindow, st: &Shared| {
        {
            let mut s = st.lock().unwrap();
            if s.live_section == "live" && s.live_group.is_empty()
                && s.live_query.is_empty() && !s.live_favorites_only
                && !s.live_archive_only
            {
                s.live_shelf_limit =
                    s.live_shelf_limit.saturating_add(LIVE_SHELF_PAGE);
            } else if s.live_section == "live" {
                s.live_limit = s.live_limit.saturating_add(LIVE_PAGE_SIZE);
            } else {
                s.vod_limit = s.vod_limit.saturating_add(LIVE_PAGE_SIZE);
            }
        }
        publish_live(ui, st);
    });
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_add(move |kind| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    s.pending_playlist_kind = kind.to_string();
                    s.pending_playlist_url.clear();
                    s.pending_playlist_user.clear();
                }
                request_iptv_url_edit(&kind);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_group_selected(move |id| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    if s.live_section == "live" {
                        if s.live_group != id.as_str() {
                            s.live_group = id.to_string();
                            s.live_limit = LIVE_PAGE_SIZE;
                        }
                    } else if s.vod_group != id.as_str() {
                        s.vod_group = id.to_string();
                        s.vod_limit = LIVE_PAGE_SIZE;
                        s.vod_filter_key.clear();
                    }
                }
                publish_live(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_playlist_selected(move |id| {
            if let Some(ui) = weak.upgrade() {
                if state.lock().unwrap().live_current == id.as_str() {
                    return;
                }
                let section = {
                    let mut s = state.lock().unwrap();
                    s.live_current = id.to_string();
                    s.live_group.clear();
                    s.vod_group.clear();
                    s.live_limit = LIVE_PAGE_SIZE;
                    s.live_shelf_limit = LIVE_SHELF_PAGE;
                    s.vod_limit = LIVE_PAGE_SIZE;
                    s.vod_movies = None;
                    s.vod_series = None;
                    s.vod_filter_key.clear();
                    s.live_catchup_channel.clear();
                    s.vod_state = LoadState::Empty;
                    s.vod_note.clear();
                    s.live_section.clone()
                };
                refresh_live(&ui, &state);
                match section.as_str() {
                    "movie" => fetch_vod_section_ui(&ui, &state, crate::iptv::VodKind::Movie),
                    "series" => fetch_vod_section_ui(&ui, &state, crate::iptv::VodKind::Series),
                    _ => {}
                }
            }
        });
    }
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_live_channel_selected(move |id| {
            if state.lock().unwrap().live_section == "live" {
                play_channel(&state, &id);
            } else if let Some(ui) = weak.upgrade() {
                open_vod_detail(&ui, &state, &id);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_favorite_toggle(move |id| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    let pl = s.live_current.clone();
                    s.live_favorites.toggle(&pl, &id);
                    s.live_fav_version += 1;
                }
                let st2 = state.clone();
                std::thread::spawn(move || save_playlists(&st2));
                publish_live(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_favorites_toggled(move |on| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    s.live_favorites_only = on;
                    s.live_limit = LIVE_PAGE_SIZE;
                    s.vod_limit = LIVE_PAGE_SIZE;
                    s.vod_filter_key.clear();
                }
                publish_live(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_enabled_toggled(move |on| {
            if let Some(ui) = weak.upgrade() {
                state.lock().unwrap().prefs.live_enabled = on;
                let st2 = state.clone();
                std::thread::spawn(move || save_prefs(&st2));
                publish_live(&ui, &state);
                if on { refresh_live(&ui, &state); }
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_health_toggled(move |on| {
            if let Some(ui) = weak.upgrade() {
                state.lock().unwrap().prefs.health_enabled = on;
                let st2 = state.clone();
                std::thread::spawn(move || save_prefs(&st2));
                publish_live(&ui, &state);
                if on { run_health_check(&ui, &state); }
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_sort_toggle(move || {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    let next = crate::iptv::ChannelSort::from_key(&s.prefs.live_sort).next();
                    s.prefs.live_sort = next.key().to_string();
                    s.live_limit = LIVE_PAGE_SIZE;
                }
                let st2 = state.clone();
                std::thread::spawn(move || save_prefs(&st2));
                publish_live(&ui, &state);
            }
        });
    }
    {
        let state = state.clone();
        ui.on_live_zap(move |delta| zap_channel(&state, delta));
    }
    {
        let state = state.clone();
        ui.on_live_recent_selected(move |id| play_channel(&state, &id));
    }
    {
        let state = state.clone();
        ui.on_live_recording_selected(move |id| {
            let meta = state
                .lock()
                .unwrap()
                .live_recordings
                .iter()
                .find(|r| r.id == id.as_str())
                .cloned();
            if let Some(meta) = meta {
                let path = recordings_dir().join(&meta.file_name);
                if path.exists() {
                    bridge::clear_sidecar();
                    bridge::play_stream(
                        &path.to_string_lossy(),
                        &meta.title,
                        "",
                        "{}",
                        "[]",
                        0.0,
                        "",
                    );
                } else {
                    bridge::set_status("الملف المحفوظ غير موجود على الجهاز".into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_guide_selected(move |id| {
            if let Some(ui) = weak.upgrade() {
                open_guide(&ui, &state, &id);
            }
        });
    }
    cb!(on_live_guide_close, |ui: &PlayerWindow, st: &Shared| {
        st.lock().unwrap().guide_open = false;
        publish_live(ui, st);
    });
    cb!(on_live_guide_retry, |ui: &PlayerWindow, st: &Shared| {
        let channel_id = st.lock().unwrap().guide_channel_id.clone();
        if !channel_id.is_empty() {
            open_guide(ui, st, &channel_id);
        }
    });
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_guide_programme_selected(move |id| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    if let Ok(index) = id.parse::<usize>() {
                        if let Some(p) = s.guide_programmes.get(index) {
                            s.guide_detail = match &p.description {
                                Some(d) if !d.is_empty() => {
                                    format!("{}\n{d}", p.title)
                                }
                                _ => p.title.clone(),
                            };
                        }
                    }
                }
                publish_live(&ui, &state);
            }
        });
    }
    {
        let state = state.clone();
        ui.on_live_guide_programme_play(move |id| play_catchup(&state, &id));
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_guide_programme_record(move |id| {
            if let Some(ui) = weak.upgrade() {
                record_programme(&ui, &state, &id);
            }
        });
    }
    cb!(on_live_record_cancel, |ui: &PlayerWindow, st: &Shared| {
        st.lock()
            .unwrap()
            .recording_cancel
            .store(true, Ordering::SeqCst);
        publish_live(ui, st);
    });
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_catchup_toggled(move |on| {
            if let Some(ui) = weak.upgrade() {
                state.lock().unwrap().prefs.catchup_enabled = on;
                let st2 = state.clone();
                std::thread::spawn(move || save_prefs(&st2));
                publish_live(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_recording_toggled(move |on| {
            if let Some(ui) = weak.upgrade() {
                state.lock().unwrap().prefs.recording_enabled = on;
                let st2 = state.clone();
                std::thread::spawn(move || save_prefs(&st2));
                publish_live(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_section_selected(move |section| {
            if let Some(ui) = weak.upgrade() {
                select_live_section(&ui, &state, &section);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_archive_toggled(move |on| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    s.live_archive_only = on;
                    s.live_limit = LIVE_PAGE_SIZE;
                }
                publish_live(&ui, &state);
            }
        });
    }
    {
        let state = state.clone();
        ui.on_live_return_live(move || {
            let channel_id = state.lock().unwrap().live_catchup_channel.clone();
            if !channel_id.is_empty() {
                play_channel(&state, &channel_id);
            }
        });
    }
    cb!(on_live_options_toggle, |ui: &PlayerWindow, st: &Shared| {
        {
            let mut s = st.lock().unwrap();
            s.live_options_open = !s.live_options_open;
        }
        publish_live(ui, st);
    });
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_option_selected(move |id| {
            if let Some(ui) = weak.upgrade() {
                handle_live_option(&ui, &state, &id);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_record_armed_toggled(move |on| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    s.prefs.live_record_armed = on;
                    if on && s.prefs.recording_enabled {
                        s.recording_note =
                            "تسجيل البث الحي مُهيَّأ — يبدأ عند تشغيل قناة".into();
                    }
                }
                let st2 = state.clone();
                std::thread::spawn(move || save_prefs(&st2));
                publish_live(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_vod_enabled_toggled(move |on| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    s.prefs.vod_enabled = on;
                    if !on {
                        s.live_section = "live".into();
                        s.vod_detail_open = false;
                    }
                }
                let st2 = state.clone();
                std::thread::spawn(move || save_prefs(&st2));
                publish_live(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_guide_correction(move |delta| {
            if let Some(ui) = weak.upgrade() {
                update_current_playlist(&ui, &state, false, |config| {
                    config.catchup_correction_min =
                        crate::policy::step_catchup_correction(
                            config.catchup_correction_min,
                            delta,
                        );
                });
            }
        });
    }
    cb!(on_live_guide_mapping_open, |ui: &PlayerWindow, st: &Shared| {
        st.lock().unwrap().guide_mapping_open = true;
        publish_live(ui, st);
    });
    cb!(on_live_guide_mapping_close, |ui: &PlayerWindow, st: &Shared| {
        st.lock().unwrap().guide_mapping_open = false;
        publish_live(ui, st);
    });
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_guide_mapping_selected(move |id| {
            if let Some(ui) = weak.upgrade() {
                let channel_id = state.lock().unwrap().guide_channel_id.clone();
                update_current_playlist(&ui, &state, false, |config| {
                    if id.as_str() == "__clear__" {
                        config.epg_mapping.remove(&channel_id);
                    } else {
                        config
                            .epg_mapping
                            .insert(channel_id.clone(), id.to_string());
                    }
                });
                {
                    let mut s = state.lock().unwrap();
                    s.guide_mapping_open = false;
                    s.live_labels.clear();
                    s.live_playlist_gen += 1;
                }
                // Reopen the guide so mapped programmes paint.
                if !channel_id.is_empty() {
                    open_guide(&ui, &state, &channel_id);
                } else {
                    publish_live(&ui, &state);
                }
            }
        });
    }
    cb!(on_live_vod_detail_close, |ui: &PlayerWindow, st: &Shared| {
        {
            let mut s = st.lock().unwrap();
            s.vod_detail_open = false;
            s.vod_detail_generation += 1;
        }
        publish_live(ui, st);
    });
    {
        let state = state.clone();
        ui.on_live_vod_detail_play(move || play_vod_movie(&state));
    }
    {
        let state = state.clone();
        ui.on_live_vod_episode_selected(move |id| play_vod_episode(&state, &id));
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_live_recording_delete(move |id| {
            if let Some(ui) = weak.upgrade() {
                let removed = {
                    let mut s = state.lock().unwrap();
                    let meta = s
                        .live_recordings
                        .iter()
                        .find(|r| r.id == id.as_str())
                        .cloned();
                    s.live_recordings.retain(|r| r.id != id.as_str());
                    s.recording_note = "حُذف التسجيل من الجهاز".into();
                    (meta, s.live_recordings.clone())
                };
                if let (Some(meta), recordings) = removed {
                    let path = recordings_dir().join(&meta.file_name);
                    std::thread::spawn(move || {
                        let _ = std::fs::remove_file(path);
                        crate::phase4::save_recordings(
                            &recordings_index_path(),
                            &recordings,
                        );
                    });
                }
                publish_live(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_notify_toggled(move |on| {
            if let Some(ui) = weak.upgrade() {
                state.lock().unwrap().prefs.notify_enabled = on;
                let st2 = state.clone();
                std::thread::spawn(move || save_prefs(&st2));
                publish_upcoming(&ui, &state);
                if on { check_release_notifications(&state); }
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_upcoming_item_selected(move |id| {
            if let Some(ui) = weak.upgrade() {
                if id.starts_with("day:") { return; }
                let found = {
                    let s = state.lock().unwrap();
                    s.upcoming_items.iter().find(|i| i.id == id.as_str()).cloned()
                };
                if let Some(it) = found {
                    // Tap: add to calendar + open title when in library.
                    let rel = it.effective_unix(crate::phase4::SA_TZ_OFFSET_SECS).unwrap_or(0);
                    bridge::add_calendar_event(&format!("EMBER: {}", it.title), rel * 1000);
                    let key = {
                        let s = state.lock().unwrap();
                        s.titles.values().find(|t| t.id == it.title_id).map(|t| t.key.clone())
                    };
                    if let Some(key) = key { open_title(&ui, &state, &key); }
                }
            }
        });
    }
    {
        let weak = ui.as_weak(); let state = state.clone();
        ui.on_anime_selected(move |id| {
            if let Some(ui) = weak.upgrade() {
                let found = {
                    let s = state.lock().unwrap();
                    s.upcoming_anime.iter().find(|a| format!("anilist:{}", a.id) == id.as_str()).cloned()
                };
                if let Some(a) = found {
                    if let Some(it) = a.to_countdown_item(crate::phase4::SA_TZ_OFFSET_SECS) {
                        let rel = it.effective_unix(crate::phase4::SA_TZ_OFFSET_SECS).unwrap_or(0);
                        bridge::add_calendar_event(&format!("EMBER: {}", a.title), rel * 1000);
                    }
                    bridge::set_status(format!("أُضيف «{}» للتقويم", a.title));
                }
            }
        });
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
                {
                    let mut s = state.lock().unwrap();
                    s.screen_stack = vec![NavEntry { screen, key: String::new() }];
                }
                ui.set_screen(screen);
                bridge::set_secure_window(false);
                if screen == Screen::Settings {
                    refresh_settings(&ui, &state);
                    // Live management section reads live models.
                    publish_live(&ui, &state);
                }
                if screen == Screen::Live {
                    publish_live(&ui, &state);
                    if state.lock().unwrap().prefs.live_enabled {
                        refresh_live_mode(&ui, &state, false);
                    }
                }
                if screen == Screen::Upcoming {
                    publish_upcoming(&ui, &state);
                    refresh_upcoming(&ui, &state);
                }
                if screen == Screen::Search {
                    publish_search(&ui, &state);
                    // First entry (no query yet) goes straight to
                    // the entry sheet, like live-search; returning
                    // to previous results does not.
                    if state.lock().unwrap().search_query.is_empty() {
                        request_text_edit(&ui, "global-search");
                    }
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
            // Generalized back stack: pop current, restore previous
            // entry exactly (title key / actor / company / viewer).
            let previous = {
                let mut s = state.lock().unwrap();
                if s.screen_stack.len() > 1 {
                    s.screen_stack.pop();
                }
                s.screen_stack.last().cloned()
            };
            let Some(previous) = previous else { return };
            match previous.screen {
                Screen::Title => {
                    let current = state.lock().unwrap().title_key.clone();
                    if current.as_deref() != Some(previous.key.as_str())
                        && !previous.key.is_empty()
                    {
                        open_title_inner(&ui, &state, &previous.key, false);
                    } else {
                        ui.set_screen(Screen::Title);
                        publish_title_sections(&ui, &state);
                    }
                }
                Screen::Actor | Screen::Company => {
                    let current = state.lock().unwrap().detail_key.clone();
                    if current != previous.key && !previous.key.is_empty() {
                        open_actor_company(&ui, &state, &previous.key, false);
                    } else {
                        ui.set_screen(previous.screen);
                        publish_detail(&ui, &state);
                    }
                }
                Screen::Viewer => {
                    ui.set_screen(Screen::Viewer);
                    publish_viewer(&ui, &state);
                }
                Screen::Sources => {
                    ui.set_screen(Screen::Title);
                    publish_title_sections(&ui, &state);
                }
                Screen::Library | Screen::Settings | Screen::Home | Screen::Live | Screen::Upcoming | Screen::Search => {
                    ui.set_screen(previous.screen);
                }
                _ => {}
            }
            bridge::set_secure_window(matches!(
                ui.get_screen(),
                Screen::Login | Screen::Profiles
            ));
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
                ui.set_login_error("يلزم إدخال البريد الإلكتروني وكلمة المرور".into());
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
        ui.on_row_scrolled(move |row| {
            LAST_SCROLL_MS.store(crate::perf::elapsed_ms(), Ordering::SeqCst);
            // Visible-row hint for poster priority (row id -> index).
            if let Ok(s) = state.try_lock() {
                if let Some(idx) = s.rows.iter().position(|(id, _, _, _)| id == row.as_str())
                {
                    VISIBLE_ROW.store(idx as u64, Ordering::SeqCst);
                }
            }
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
    // Global search.
    {
        let weak = ui.as_weak();
        ui.on_search_edit(move || {
            if let Some(ui) = weak.upgrade() {
                request_text_edit(&ui, "global-search");
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_search_clear(move || {
            if let Some(ui) = weak.upgrade() {
                clear_search(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_search_retry(move || {
            if let Some(ui) = weak.upgrade() {
                let query = state.lock().unwrap().search_query.clone();
                if query.is_empty() {
                    request_text_edit(&ui, "global-search");
                } else {
                    run_search(&ui, &state, &query);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_search_poster_tapped(move |item| {
            if let Some(ui) = weak.upgrade() {
                open_title(&ui, &state, &item);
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

    {
        let state = state.clone();
        ui.on_play_best(move || {
            let has_debrid = state
                .lock()
                .unwrap()
                .sources
                .iter()
                .any(|src| src.class == SourceClass::Debrid);
            if has_debrid {
                play_source(&state, None);
            } else {
                // Arm autoplay: first excellent debrid plays on
                // arrival instead of waiting for all addons.
                state.lock().unwrap().autoplay_armed = true;
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_source_selected(move |id| {
            if let Some(ui) = weak.upgrade() {
                ui.set_sources_open(false);
                if ui.get_screen() == Screen::Sources {
                    ui.set_screen(Screen::Title);
                }
            }
            play_source(&state, Some(id.as_str()));
        });
    }
    {
        // Batch C: mood compass + source panel wiring.
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_mood_picked(move |id| {
            state.lock().unwrap().mood_selected = id.to_string();
            if let Some(ui) = weak.upgrade() {
                publish_mood(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_open_sources(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_sources_open(true);
                set_screen(&ui, &state, Screen::Sources);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_source_filter_selected(move |tab, class| {
            {
                let mut s = state.lock().unwrap();
                s.source_tab = tab.to_string();
                s.source_class = class.to_string();
            }
            if let Some(ui) = weak.upgrade() {
                let pending = ui.get_sources_pending().max(0) as usize;
                publish_sources(&ui, &state, pending == 0, pending);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_opening_close(move || {
            state.lock().unwrap().opening_since_ms = 0;
            if let Some(ui) = weak.upgrade() {
                ui.set_opening_visible(false);
                ui.set_opening_timed_out(false);
                // Timed-out return lands back on the sources page.
                if matches!(ui.get_screen(), Screen::Title | Screen::Sources) {
                    ui.set_sources_open(true);
                    ui.set_screen(Screen::Sources);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_episode_selected(move |episode_id| {
            if let Some(ui) = weak.upgrade() {
                ui.set_sources_state(LoadState::Loading);
                ui.set_sources_note("جارٍ جلب مصادر الحلقة…".into());
                set_screen(&ui, &state, Screen::Sources);
                fetch_sources(
                    state.clone(),
                    ui.as_weak(),
                    "series".into(),
                    episode_id.to_string(),
                    false,
                );
            }
        });
    }

    // Phase 3 title sections: every tile/link has a destination.
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_title_tile_selected(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let id = id.to_string();
            if id.starts_with("actor:") || id.starts_with("company:")
                || id.starts_with("network:")
            {
                open_actor_company(&ui, &state, &id, true);
            } else if let Some(index) = id.strip_prefix("media:") {
                if let Ok(index) = index.parse::<usize>() {
                    open_viewer(&ui, &state, index);
                }
            } else if id.starts_with("provider:") {
                let link = state.lock().unwrap().title_details.as_ref()
                    .map(|d| d.provider_link.clone()).unwrap_or_default();
                if link.starts_with("https://") {
                    bridge::open_url(&link);
                } else {
                    state.lock().unwrap().details_note =
                        "لا رابط متاح لهذا المزود في السعودية".into();
                    publish_title_sections(&ui, &state);
                }
            }
        });
    }
    {
        let state = state.clone();
        ui.on_title_link_selected(move |id| {
            let url = {
                let s = state.lock().unwrap();
                let Some(details) = &s.title_details else { return };
                if let Some(index) = id.strip_prefix("trailer:") {
                    index.parse::<usize>().ok()
                        .and_then(|i| details.trailers.get(i))
                        .map(|t| t.url.clone())
                } else {
                    None
                }
            };
            if let Some(url) = url {
                bridge::open_url(&url);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_title_poster_open(move |key| {
            if let Some(ui) = weak.upgrade() {
                open_title(&ui, &state, &key);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_detail_poster_open(move |key| {
            if let Some(ui) = weak.upgrade() {
                open_title(&ui, &state, &key);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_detail_retry(move || {
            if let Some(ui) = weak.upgrade() {
                let key = state.lock().unwrap().detail_key.clone();
                if !key.is_empty() {
                    open_actor_company(&ui, &state, &key, false);
                }
            }
        });
    }
    {
        let state = state.clone();
        ui.on_detail_link_selected(move || {
            let (key, link) = {
                let s = state.lock().unwrap();
                (s.detail_key.clone(), s.detail_link_url.clone())
            };
            if let Some(id) = key.strip_prefix("actor:").and_then(|v| v.parse::<i64>().ok()) {
                let mut s = state.lock().unwrap();
                if let Some(pos) = s.prefs.followed_actors.iter().position(|x| *x == id) {
                    s.prefs.followed_actors.remove(pos);
                    bridge::set_status("أُلغيت متابعة الممثل".into());
                } else {
                    s.prefs.followed_actors.push(id);
                    bridge::set_status("تتابع هذا الممثل — سنعلمك بإصداراته".into());
                }
                drop(s);
                let st2 = state.clone();
                std::thread::spawn(move || save_prefs(&st2));
            } else if link.starts_with("https://") {
                bridge::open_url(&link);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_viewer_prev(move || {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    if !s.viewer_items.is_empty() {
                        s.viewer_index = if s.viewer_index == 0 {
                            s.viewer_items.len() - 1
                        } else {
                            s.viewer_index - 1
                        };
                    }
                }
                publish_viewer(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_viewer_next(move || {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = state.lock().unwrap();
                    if !s.viewer_items.is_empty() {
                        s.viewer_index = (s.viewer_index + 1) % s.viewer_items.len();
                    }
                }
                publish_viewer(&ui, &state);
            }
        });
    }
    {
        let state = state.clone();
        ui.on_title_share(move || {
            let text = {
                let s = state.lock().unwrap();
                let Some(title) = s.title_key.as_ref()
                    .and_then(|k| s.titles.get(k)) else { return };
                let mut text = title.name.clone();
                if !title.year.is_empty() {
                    text.push_str(&format!(" ({})", title.year));
                }
                if !title.overview.is_empty() {
                    text.push_str("\n");
                    text.push_str(&title.overview);
                }
                text.push_str("\n— عبر EMBER");
                text
            };
            bridge::share_text(&text);
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_title_library_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            let in_library = {
                let s = state.lock().unwrap();
                s.title_key.as_ref()
                    .and_then(|k| s.titles.get(k))
                    .map(|t| t.in_library)
                    .unwrap_or(false)
            };
            if in_library {
                // Nuvio library is read-only in this phase: say so
                // instead of pretending to remove it.
                state.lock().unwrap().details_note =
                    "هذا العمل في مكتبة حسابك — المزامنة للقراءة فقط حاليًا، فلا يُحذف من هنا".into();
            } else {
                update_title_local(&state, |local| {
                    local.saved_local = !local.saved_local;
                });
            }
            publish_title_sections(&ui, &state);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_title_note_edit(move || {
            if let Some(ui) = weak.upgrade() {
                request_text_edit(&ui, "title-note");
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_title_watched_toggle(move || {
            if let Some(ui) = weak.upgrade() {
                update_title_local(&state, |local| {
                    local.watched_elsewhere = !local.watched_elsewhere;
                });
                publish_title_sections(&ui, &state);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_title_rating_selected(move |rating| {
            if let Some(ui) = weak.upgrade() {
                update_title_local(&state, |local| {
                    local.my_rating = rating.clamp(0, 5);
                });
                publish_title_sections(&ui, &state);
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
    // Optional API keys (TMDB / MDBList / OMDb): same encrypted
    // slots, masked display, validate-then-store, invalid deletes.
    for slot in ["tmdb", "mdblist", "omdb"] {
        let weak = ui.as_weak();
        let state_save = state.clone();
        let save = move |key: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            handle_key_save(&ui, &state_save, slot, key.to_string());
        };
        match slot {
            "tmdb" => ui.on_tmdb_save(save),
            "mdblist" => ui.on_mdblist_save(save),
            _ => ui.on_omdb_save(save),
        }
        let weak = ui.as_weak();
        let state_remove = state.clone();
        let remove = move || {
            let Some(ui) = weak.upgrade() else { return };
            handle_key_remove(&ui, &state_remove, slot);
        };
        match slot {
            "tmdb" => ui.on_tmdb_remove(remove),
            "mdblist" => ui.on_mdblist_remove(remove),
            _ => ui.on_omdb_remove(remove),
        }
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
                    s.dirty_posters.clear();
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
    ui.on_export_log(|| {
        bridge::stage(&format!("frame-stats {}", frame_stats_line()));
        bridge::export_log();
    });
    {
        let state = state.clone();
        ui.on_share_perf(move || bridge::share_text(&perf_report(&state)));
    }
    {
        let state = state.clone();
        ui.on_copy_perf(move || bridge::copy_text(&perf_report(&state)));
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_reconnect_toggled(move |on| {
            state.lock().unwrap().prefs.reconnect_trial = on;
            bridge::set_reconnect_trial(on);
            let state2 = state.clone();
            std::thread::spawn(move || save_prefs(&state2));
            if let Some(ui) = weak.upgrade() {
                refresh_settings(&ui, &state);
            }
        });
    }
    wire_phase4(ui, state);
    ui.on_open_bench(bridge::open_bench);
    ui.on_open_diagnostics(bridge::open_diagnostics);
    // Local-file playback lives in the bench activity (full mpv
    // controls proven in Phase 0a) inside this same APK.
    ui.on_play_local(bridge::open_bench);
}

#[cfg(test)]
mod smoothness_tests {
    use super::*;

    #[test]
    fn home_rows_uncapped() {
        assert!(MAX_ROWS >= 32);
        assert_eq!(SCROLL_QUIET, Duration::from_millis(220));
    }

    #[test]
    fn lru_touch_moves_to_recent_end() {
        let mut order: VecDeque<String> =
            ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        lru_touch(&mut order, "a");
        assert_eq!(order.iter().collect::<Vec<_>>(), vec!["b", "c", "a"]);
        lru_touch(&mut order, "d");
        assert_eq!(order.back().map(|s| s.as_str()), Some("d"));
    }

    #[test]
    fn lru_victim_skips_protected_visible_keys() {
        let order: HashMap<String, u64> = [("visible", 1), ("old", 2), ("new", 3)]
            .iter()
            .map(|(k, v)| (k.to_string(), *v))
            .collect();
        let protected: HashSet<String> = ["visible".to_string()].into_iter().collect();
        assert_eq!(lru_victim(&order, &protected).as_deref(), Some("old"));
        let all: HashSet<String> = order.keys().cloned().collect();
        assert!(lru_victim(&order, &all).is_none());
    }

    #[test]
    fn wide_storage_key_is_separate_from_portrait() {
        assert_eq!(poster_storage_key("movie/tt1", false), "movie/tt1");
        assert_eq!(poster_storage_key("movie/tt1", true), "movie/tt1#wide");
    }

    #[test]
    fn stable_source_id_survives_reorder() {
        let mk = |addon: &str, url: &str| StreamSource {
            addon_name: addon.into(),
            name: String::new(),
            title: "t".into(),
            url: Some(Secret::new(url.to_string())),
            info_hash: None,
            class: SourceClass::Debrid,
            quality: "2160p".into(),
            score: 0,
            size_bytes: None,
            seeders: None,
            codec: String::new(),
            audio: String::new(),
            filename: "f.mkv".into(),
            headers: Vec::new(),
            not_ready: false,
        };
        let a = mk("Comet", "https://example.invalid/a");
        let b = mk("Comet", "https://example.invalid/b");
        assert_eq!(stable_source_id(&a), stable_source_id(&a.clone()));
        assert_ne!(stable_source_id(&a), stable_source_id(&b));
    }

    #[test]
    fn next_episode_follows_season_episode_order() {
        let mk = |id: &str, season: u32, episode: u32| core::Video {
            id: id.into(),
            season: Some(season),
            episode: Some(episode),
            ..Default::default()
        };
        let videos = vec![mk("tt1:2:1", 2, 1), mk("tt1:1:2", 1, 2), mk("tt1:1:1", 1, 1)];
        assert_eq!(
            next_series_episode(&videos, "tt1:1:2"),
            Some(("tt1:2:1".into(), "الحلقة القادمة: الموسم 2 الحلقة 1".into()))
        );
        assert!(next_series_episode(&videos, "tt1:2:1").is_none());
        assert!(next_series_episode(&videos, "tt1:9:9").is_none());
    }

    #[test]
    fn mood_and_source_summary_batch_c() {
        assert!(mood_keywords("calm").contains(&"دراما"));
        assert!(mood_keywords("tonight").is_empty());
        assert_eq!(class_key(SourceClass::P2p), "p2p");
        let src = StreamSource {
            addon_name: "Comet".into(),
            name: String::new(),
            title: "Movie 2160p Dolby Vision".into(),
            url: None,
            info_hash: Some("abc".into()),
            class: SourceClass::P2p,
            quality: "4K".into(),
            score: 0,
            size_bytes: Some(18_500_000_000),
            seeders: Some(42),
            codec: "HEVC".into(),
            audio: "Atmos".into(),
            filename: String::new(),
            headers: Vec::new(),
            not_ready: false,
        };
        assert_eq!(
            source_summary(&src),
            "4K • Dolby Vision • HEVC • Atmos • 18.5 GB • بذور 42"
        );
    }

    #[test]
    fn percentile_picks_p50_p95() {
        let sorted: Vec<f64> = (1..=100).map(|n| n as f64).collect();
        assert_eq!(percentile(&sorted, 0.50), 51.0);
        assert_eq!(percentile(&sorted, 0.95), 96.0);
        assert_eq!(percentile(&[], 0.95), 0.0);
    }
}
