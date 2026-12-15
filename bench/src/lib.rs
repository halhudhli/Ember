//! EMBER Phase 0a bench.
//!
//! Proves (or disproves, with evidence) the stack gate: a transparent
//! Slint surface compositing over a dedicated video SurfaceView that
//! libmpv drives via vo=mediacodec_embed + hwdec=mediacodec.
//! See PHASE-0A-ACCEPTANCE.md for the binding pass/fail criteria.

mod bridge;
// Player core is exercised on Android; host builds run contract tests.
#[allow(dead_code)]
mod core;
#[allow(dead_code)]
mod details;
#[allow(dead_code)]
mod images;
#[allow(dead_code)]
mod iptv;
#[allow(dead_code)]
mod phase4;
#[allow(dead_code)]
mod policy;
#[allow(dead_code)]
mod upcoming;
#[allow(dead_code)]
mod perf;
#[allow(dead_code)]
mod player;
#[allow(dead_code)]
mod poster_sched;
#[allow(dead_code)]
mod store;
mod srt;
// Watchdog thread is started from the Android bridge; on host it is
// compiled for tests only.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
mod watchdog;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

slint::include_modules!();

static FRAME_TIMES_MS: Mutex<VecDeque<f64>> = Mutex::new(VecDeque::new());
static FRAME_START: Mutex<Option<Instant>> = Mutex::new(None);

fn frame_percentiles() -> (f64, f64) {
    let times = FRAME_TIMES_MS.lock().unwrap();
    if times.is_empty() {
        return (0.0, 0.0);
    }
    let mut sorted: Vec<f64> = times.iter().copied().collect();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pick = |q: f64| sorted[((sorted.len() as f64 * q) as usize).min(sorted.len() - 1)];
    (pick(0.50), pick(0.95))
}

/// Crash reader (Rust side): record panics to the files dir so the next
/// launch can surface them; Kotlin adds ApplicationExitInfo reasons.
pub fn install_panic_hook(files_dir: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let path = files_dir.join("last-panic.txt");
        let _ = std::fs::write(&path, format!("{info}\n"));
        previous(info);
    }));
}

fn format_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "00:00".into();
    }
    let total = seconds as u64;
    if total >= 3600 {
        format!("{}:{:02}:{:02}", total / 3600, (total % 3600) / 60, total % 60)
    } else {
        format!("{:02}:{:02}", total / 60, total % 60)
    }
}

/// Track/chapter models from Kotlin JSON (mpv track-list /
/// chapter-list subproperties). Rebuilt only when the JSON changes.
fn refresh_track_models(ui: &MainWindow) {
    use std::sync::Mutex as StdMutex;
    static LAST_TRACKS: StdMutex<String> = StdMutex::new(String::new());
    static LAST_CHAPTERS: StdMutex<String> = StdMutex::new(String::new());
    let tracks_json = bridge::track_json();
    if !tracks_json.is_empty() && *LAST_TRACKS.lock().unwrap() != tracks_json {
        *LAST_TRACKS.lock().unwrap() = tracks_json.clone();
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&tracks_json) {
            if let Some(speed) = value.get("speed").and_then(|v| v.as_f64()) {
                ui.set_speed_label(format!("{speed}×").into());
            }
            if let Some(label) = value.get("audio_label").and_then(|v| v.as_str()) {
                if !label.is_empty() {
                    ui.set_audio_label(format!("الصوت: {label}").into());
                }
            }
            if let Some(label) = value.get("subtitle_label").and_then(|v| v.as_str()) {
                if !label.is_empty() {
                    ui.set_subtitle_label(format!("الترجمة: {label}").into());
                }
            }
            if let Some(end_time) = value.get("end_time").and_then(|v| v.as_str()) {
                ui.set_end_time_text(end_time.into());
            }
            let items: Vec<TrackItem> = value
                .get("tracks")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .map(|track| TrackItem {
                            id: track.get("id").and_then(|v| v.as_str()).unwrap_or("").into(),
                            label: track.get("label").and_then(|v| v.as_str()).unwrap_or("").into(),
                            detail: track.get("detail").and_then(|v| v.as_str()).unwrap_or("").into(),
                            selected: track.get("selected").and_then(|v| v.as_bool()).unwrap_or(false),
                            kind: track.get("kind").and_then(|v| v.as_str()).unwrap_or("").into(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            ui.set_tracks(slint::ModelRc::new(slint::VecModel::from(items)));
        }
    }
    let chapters_json = bridge::chapter_json();
    if !chapters_json.is_empty() && *LAST_CHAPTERS.lock().unwrap() != chapters_json {
        *LAST_CHAPTERS.lock().unwrap() = chapters_json.clone();
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&chapters_json) {
            let items: Vec<ChapterItem> = value
                .as_array()
                .map(|list| {
                    list.iter()
                        .map(|chapter| ChapterItem {
                            label: chapter.get("label").and_then(|v| v.as_str()).unwrap_or("").into(),
                            title: chapter.get("title").and_then(|v| v.as_str()).unwrap_or("").into(),
                            fraction: chapter
                                .get("fraction")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0) as f32,
                        })
                        .collect()
                })
                .unwrap_or_default();
            ui.set_chapters(slint::ModelRc::new(slint::VecModel::from(items)));
        }
    }
}

fn run_bench_ui() {
    bridge::stage("run-ui-start");
    let ui = MainWindow::new().expect("failed to create MainWindow");
    bridge::stage("main-window-created");
    // Splash icon as raw RGBA (256x256, derived from
    // assets/ember-icon-256.png): no image-decoder dependency and no
    // decode cost at startup.
    let icon = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        include_bytes!("../assets/ember-icon-256.rgba"),
        256,
        256,
    );
    ui.set_splash_icon(slint::Image::from_rgba8(icon));
    // Saved subtitle style (size, color, opacity, outline, bold,
    // font) restored before first frame.
    if let Some((size, color, opacity, outline, bold, font)) =
        bridge::load_subtitle_style()
    {
        ui.set_sub_size(size);
        ui.set_sub_color_index(color);
        ui.set_sub_opacity(opacity);
        ui.set_sub_outline(outline);
        ui.set_sub_bold(bold);
        ui.set_sub_font_index(font);
    }

    ui.on_pick_video(bridge::pick_video);
    ui.on_pick_subtitle(bridge::pick_subtitle);
    ui.on_toggle_play(bridge::toggle_play);
    ui.on_export_log(bridge::export_log);
    ui.on_seek_by(|seconds| {
        bridge::set_status(format!(
            "{} {} ثانية",
            if seconds >= 0.0 { "تقديم" } else { "إرجاع" },
            seconds.abs().round() as i32
        ));
        bridge::seek_by(seconds as f64);
    });
    ui.on_seek_fraction(|fraction| bridge::seek_fraction(fraction as f64));
    ui.on_cycle_speed(bridge::cycle_speed);
    ui.on_cycle_audio(bridge::cycle_audio);
    ui.on_cycle_subtitle_track(bridge::cycle_subtitle_track);
    ui.on_track_selected(|id| bridge::select_track(&id));
    ui.on_speed_selected(|speed| bridge::set_speed(speed as f64));
    ui.on_subtitle_offset(|delta| bridge::adjust_subtitle_offset(delta as f64));
    ui.on_enter_pip(bridge::enter_pip);
    ui.on_adjust_brightness(|d| bridge::adjust_brightness(d as f64));
    ui.on_adjust_volume(|d| bridge::adjust_volume(d as f64));
    ui.on_replay(bridge::replay);
    ui.on_close_player(bridge::close_player);
    ui.on_next_episode(|| {
        bridge::request_next_episode();
        bridge::close_player();
    });
    ui.on_cycle_aspect(bridge::cycle_aspect);
    {
        let weak = ui.as_weak();
        ui.on_video_transform_changed(move || {
            let Some(ui) = weak.upgrade() else { return };
            bridge::set_video_transform(
                ui.get_zoom_pct(), ui.get_scale_x_pct(), ui.get_scale_y_pct(),
                ui.get_pan_x_pct(), ui.get_pan_y_pct(),
            );
        });
    }
    ui.on_audio_delay_changed(|delta| bridge::adjust_audio_delay(delta as f64));
    ui.on_cycle_sleep(bridge::cycle_sleep);
    ui.on_mark_moment(|| {
        bridge::mark_moment(bridge::player_state().position_s);
    });
    ui.on_sync_subtitle(|| {
        bridge::sync_subtitle_by_ear(bridge::player_state().position_s);
    });
    {
        let weak = ui.as_weak();
        ui.on_subtitle_style_changed(move || {
            let Some(ui) = weak.upgrade() else { return };
            bridge::save_subtitle_style(
                ui.get_sub_size(),
                ui.get_sub_color_index(),
                ui.get_sub_opacity(),
                ui.get_sub_outline(),
                ui.get_sub_bold(),
                ui.get_sub_font_index(),
            );
        });
    }
    {
        // Seek preview bubble: timestamp + delta from current
        // position (no thumbnails — frame copy is banned).
        let weak = ui.as_weak();
        ui.on_seek_preview_changed(move |fraction| {
            let Some(ui) = weak.upgrade() else { return };
            if fraction < 0.0 {
                ui.set_seek_preview_label(slint::SharedString::default());
                return;
            }
            let state = bridge::player_state();
            if state.duration_s <= 0.0 {
                ui.set_seek_preview_label(slint::SharedString::default());
                return;
            }
            let target = fraction as f64 * state.duration_s;
            let delta = target - state.position_s;
            let sign = if delta >= 0.0 { "+" } else { "−" };
            ui.set_seek_preview_label(
                format!(
                    "{}  ({}{})",
                    format_time(target),
                    sign,
                    format_time(delta.abs())
                )
                .into(),
            );
        });
    }
    ui.on_skip_intro(|| {
        if let Some((_, end)) = bridge::intro_segment() {
            let pos = bridge::player_state().position_s;
            bridge::seek_by((end - pos).max(0.0));
            bridge::set_status("تخطي المقدمة".into());
        }
    });

    // Frame-time measurement around Slint rendering.
    let _ = ui.window().set_rendering_notifier(|state, _api| match state {
        slint::RenderingState::BeforeRendering => {
            *FRAME_START.lock().unwrap() = Some(Instant::now());
        }
        slint::RenderingState::AfterRendering => {
            if let Some(start) = FRAME_START.lock().unwrap().take() {
                let mut times = FRAME_TIMES_MS.lock().unwrap();
                times.push_back(start.elapsed().as_secs_f64() * 1000.0);
                while times.len() > 240 {
                    times.pop_front();
                }
            }
        }
        _ => {}
    });

    // Splash fade.
    let splash_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        splash_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(1400),
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_splash_visible(false);
                }
            },
        );
    }

    // 10 Hz state refresh: player state, subtitle cue, watchdog, frames.
    let refresh_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        refresh_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(100),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                let state = bridge::player_state();
                ui.set_playing(state.playing);
                ui.set_time_text(
                    format!(
                        "{} / {}",
                        format_time(state.position_s),
                        format_time(state.duration_s)
                    )
                    .into(),
                );
                ui.set_position_fraction(if state.duration_s > 0.0 {
                    (state.position_s / state.duration_s) as f32
                } else {
                    0.0
                });
                ui.set_subtitle_text(bridge::display_subtitle(state.position_s).into());
                ui.set_stream_mode(bridge::stream_mode());
                let (title, live, next_episode) = bridge::player_meta();
                ui.set_title_text(title.into());
                ui.set_live_mode(live);
                ui.set_next_episode_label(next_episode.into());
                ui.set_aspect_label(bridge::aspect_label().into());
                ui.set_sleep_label(bridge::sleep_label().into());
                ui.set_brightness_pct(bridge::brightness_pct());
                ui.set_volume_pct(bridge::volume_pct());
                ui.set_pip_mode(bridge::pip_mode());
                ui.set_finished(bridge::finished());
                let offset = bridge::subtitle_offset();
                ui.set_offset_label(
                    format!("إزاحة {offset:+.1}ث").into(),
                );
                refresh_track_models(&ui);
                {
                    use std::sync::Mutex as StdMutex;
                    static LAST_TRANSFORM: StdMutex<String> =
                        StdMutex::new(String::new());
                    let json = bridge::video_transform_json();
                    if !json.is_empty() && *LAST_TRANSFORM.lock().unwrap() != json {
                        *LAST_TRANSFORM.lock().unwrap() = json.clone();
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
                            let get = |k: &str, d: i64| v.get(k)
                                .and_then(|x| x.as_i64()).unwrap_or(d) as i32;
                            ui.set_zoom_pct(get("zoom", 100));
                            ui.set_scale_x_pct(get("scale_x", 100));
                            ui.set_scale_y_pct(get("scale_y", 100));
                            ui.set_pan_x_pct(get("pan_x", 0));
                            ui.set_pan_y_pct(get("pan_y", 0));
                            ui.set_audio_delay(v.get("audio_delay")
                                .and_then(|x| x.as_f64()).unwrap_or(0.0) as f32);
                        }
                    }
                }
                ui.set_skip_intro_visible(
                    bridge::intro_segment()
                        .map(|(start, end)| {
                            state.position_s >= start - 2.0 && state.position_s < end
                        })
                        .unwrap_or(false),
                );
                let status = bridge::status();
                if !status.is_empty() {
                    ui.set_status_text(status.into());
                }
                let (p50, p95) = frame_percentiles();
                let sub = if bridge::cue_count() > 0 {
                    format!(
                        "subtitle: {} ({} cues)",
                        bridge::subtitle_name(),
                        bridge::cue_count()
                    )
                } else {
                    "subtitle: none".to_string()
                };
                ui.set_hud_text(
                    format!(
                        "{}\nframe p50 {:.2}ms  p95 {:.2}ms\n{}",
                        if state.hud.is_empty() {
                            "current-vo: -\nhwdec-current: -".to_string()
                        } else {
                            state.hud.clone()
                        },
                        p50,
                        p95,
                        sub
                    )
                    .into(),
                );
                let w = watchdog::latest();
                ui.set_watchdog_text(
                    format!(
                        "sync_file {}  dmabuf {}  fd {}  RSS {} MB  CPU {:.1}%",
                        w.sync_file,
                        w.dmabuf,
                        w.total_fd,
                        w.rss_kb / 1024,
                        w.cpu_percent
                    )
                    .into(),
                );
            },
        );
    }

    bridge::stage("event-loop-start");
    ui.run().expect("Slint event loop failed");
    bridge::stage("event-loop-exited");
    // Keep timers alive for the whole run.
    drop(splash_timer);
    drop(refresh_timer);
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: i_slint_backend_android_activity::AndroidApp) {
    // Breadcrumbs first, before any JNI work: internal_data_path needs
    // no Java calls, so even a hang inside bridge::init leaves a trail.
    if let Some(dir) = app.internal_data_path() {
        bridge::set_files_dir(dir);
    }
    bridge::stage("android-main-entered");
    bridge::init(app.vm_as_ptr(), app.activity_as_ptr());
    bridge::stage("android-main-bridge-ready");
    let platform = i_slint_backend_android_activity::AndroidPlatform::new(app);
    bridge::stage("slint-platform-created");
    slint::platform::set_platform(Box::new(platform))
        .expect("failed to set Slint Android platform");
    bridge::stage("slint-platform-set");
    // Mode dispatch: BenchGameActivity -> Phase 0a bench UI;
    // PlayerGameActivity -> Phase 1 shell. Same cdylib, separate
    // processes (:bench / :player), so this runs fresh in each.
    if bridge::is_player_mode() {
        player::run_player();
    } else {
        run_bench_ui();
    }
}

#[cfg(not(target_os = "android"))]
fn main() {
    // Host build exists for `cargo check` / unit tests only.
    run_bench_ui();
}
