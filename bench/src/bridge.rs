//! State shared between the Kotlin shell (player, SAF, share sheet)
//! and the Rust/Slint UI, plus the JNI surface in both directions.
//!
//! Kotlin -> Rust: `Bridge.native*` external functions implemented here.
//! Rust -> Kotlin: static methods on `app.ember.bench.Bridge`, called
//! through the activity's class loader (the native thread's default
//! class loader cannot see app classes).

use std::sync::Mutex;

use crate::srt::{self, Cue};

#[derive(Default, Clone)]
pub struct PlayerState {
    pub position_s: f64,
    pub duration_s: f64,
    pub playing: bool,
    pub hud: String,
}

static PLAYER: Mutex<PlayerState> = Mutex::new(PlayerState {
    position_s: 0.0,
    duration_s: 0.0,
    playing: false,
    hud: String::new(),
});
static CUES: Mutex<Vec<Cue>> = Mutex::new(Vec::new());
static SUBTITLE_NAME: Mutex<String> = Mutex::new(String::new());
static STATUS: Mutex<String> = Mutex::new(String::new());
static MODE: Mutex<String> = Mutex::new(String::new());
static INTRO: Mutex<Option<(f64, f64)>> = Mutex::new(None);
// Phase 3 player gaps: embedded subtitle text (mpv sub-text polled
// by Kotlin; sub-visibility=no so Slint renders it), subtitle mode
// (sidecar|embedded|off) + offset shared by both paths, track and
// chapter lists as JSON, stream/PiP/finished chrome state.
static EMBEDDED_SUB: Mutex<String> = Mutex::new(String::new());
static SUB_MODE: Mutex<String> = Mutex::new(String::new());
static SUB_OFFSET: Mutex<f64> = Mutex::new(0.0);
static TRACK_JSON: Mutex<String> = Mutex::new(String::new());
static CHAPTER_JSON: Mutex<String> = Mutex::new(String::new());
static STREAM_MODE: Mutex<bool> = Mutex::new(false);
static PIP_MODE: Mutex<bool> = Mutex::new(false);
static FINISHED: Mutex<bool> = Mutex::new(false);
// Player batch 1: now-playing meta (title/live/next episode) shared
// cross-process via player-meta.txt, aspect/sleep labels pushed by
// Kotlin, gesture percentages (brightness/volume, -1 = untouched).
static PLAYER_META: Mutex<(String, bool, String, String)> =
    Mutex::new((String::new(), false, String::new(), String::new()));
static ASPECT_LABEL: Mutex<String> = Mutex::new(String::new());
static SLEEP_LABEL: Mutex<String> = Mutex::new(String::new());
static BRIGHTNESS_PCT: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(-1);
static VOLUME_PCT: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(-1);
// Batch B live panels: per-channel video transform (zoom/scale/pan
// percents) + audio delay, pushed by Kotlin from playback memory.
static VIDEO_TRANSFORM_JSON: Mutex<String> = Mutex::new(String::new());

// ---- Cross-process sidecar store ----
// UI runs in :player, playback UI in :bench: Rust statics do NOT
// cross that boundary, so subtitle/intro fetched in :player never
// reached the player. Shared files in filesDir (atomic tmp+rename)
// are the IPC; the bench side polls mtimes at its 10 Hz refresh.
static SHARED_SUB_MTIME: Mutex<Option<std::time::SystemTime>> = Mutex::new(None);
static SHARED_INTRO_MTIME: Mutex<Option<std::time::SystemTime>> = Mutex::new(None);
static SHARED_META_MTIME: Mutex<Option<std::time::SystemTime>> = Mutex::new(None);

fn shared_write(name: &str, contents: &str) {
    let Some(dir) = files_dir_path() else { return };
    let tmp = dir.join(format!("{name}.tmp"));
    if std::fs::write(&tmp, contents).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(name));
    }
}

fn shared_remove(name: &str) {
    if let Some(dir) = files_dir_path() {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

fn shared_mtime(name: &str) -> Option<std::time::SystemTime> {
    files_dir_path()
        .and_then(|d| std::fs::metadata(d.join(name)).ok())
        .and_then(|m| m.modified().ok())
}

/// Pull subtitle/intro written by the other process, if newer.
fn refresh_shared() {
    let sub_mtime = shared_mtime("sidecar-subtitle.txt");
    if sub_mtime != *SHARED_SUB_MTIME.lock().unwrap() {
        *SHARED_SUB_MTIME.lock().unwrap() = sub_mtime;
        match files_dir_path().and_then(|d| std::fs::read_to_string(d.join("sidecar-subtitle.txt")).ok()) {
            Some(raw) => {
                let (name, text) = raw.split_once('\n').unwrap_or(("subtitle", &raw));
                *SUBTITLE_NAME.lock().unwrap() = name.to_string();
                *CUES.lock().unwrap() = srt::parse_srt(text);
            }
            None => {
                *CUES.lock().unwrap() = Vec::new();
                *SUBTITLE_NAME.lock().unwrap() = String::new();
            }
        }
    }
    let intro_mtime = shared_mtime("sidecar-intro.txt");
    if intro_mtime != *SHARED_INTRO_MTIME.lock().unwrap() {
        *SHARED_INTRO_MTIME.lock().unwrap() = intro_mtime;
        let seg = files_dir_path()
            .and_then(|d| std::fs::read_to_string(d.join("sidecar-intro.txt")).ok())
            .and_then(|raw| {
                let mut it = raw.split_whitespace();
                match (it.next()?.parse::<f64>(), it.next()?.parse::<f64>()) {
                    (Ok(a), Ok(b)) if b > a => Some((a, b)),
                    _ => None,
                }
            });
        *INTRO.lock().unwrap() = seg;
    }
    let meta_mtime = shared_mtime("player-meta.txt");
    if meta_mtime != *SHARED_META_MTIME.lock().unwrap() {
        *SHARED_META_MTIME.lock().unwrap() = meta_mtime;
        if let Some(raw) =
            files_dir_path().and_then(|d| std::fs::read_to_string(d.join("player-meta.txt")).ok())
        {
            let mut lines = raw.lines();
            let title = lines.next().unwrap_or_default().to_string();
            let live = lines.next() == Some("1");
            let next_label = lines.next().unwrap_or_default().to_string();
            let next_id = lines.next().unwrap_or_default().to_string();
            *PLAYER_META.lock().unwrap() = (title, live, next_label, next_id);
        }
    }
}

/// Clear sidecar state for a new title (both processes).
pub fn clear_sidecar() {
    *EMBEDDED_SUB.lock().unwrap() = String::new();
    *SUB_MODE.lock().unwrap() = String::new();
    *FINISHED.lock().unwrap() = false;
    *CUES.lock().unwrap() = Vec::new();
    *SUBTITLE_NAME.lock().unwrap() = String::new();
    *INTRO.lock().unwrap() = None;
    shared_remove("sidecar-subtitle.txt");
    shared_remove("sidecar-intro.txt");
    *SHARED_SUB_MTIME.lock().unwrap() = None;
    *SHARED_INTRO_MTIME.lock().unwrap() = None;
}

/// Sidecar subtitle delivery (mawj method): text arrives parallel
/// to playback, never blocks start, never reloads media.
pub fn set_subtitle_text(text: &str, name: &str) {
    let cues = srt::parse_srt(text);
    *SUBTITLE_NAME.lock().unwrap() = name.to_string();
    *CUES.lock().unwrap() = cues;
    shared_write("sidecar-subtitle.txt", &format!("{name}\n{text}"));
    *SHARED_SUB_MTIME.lock().unwrap() = shared_mtime("sidecar-subtitle.txt");
}
pub fn set_intro_segment(seg: Option<(f64, f64)>) {
    *INTRO.lock().unwrap() = seg;
    match seg {
        Some((a, b)) => shared_write("sidecar-intro.txt", &format!("{a} {b}")),
        None => shared_remove("sidecar-intro.txt"),
    }
    *SHARED_INTRO_MTIME.lock().unwrap() = shared_mtime("sidecar-intro.txt");
}
pub fn intro_segment() -> Option<(f64, f64)> {
    refresh_shared();
    *INTRO.lock().unwrap()
}

/// Native text-entry result handler, registered by the player UI.
/// Kotlin's EditText sheet (see TextEntryOverlay.kt) delivers
/// (field_id, value, accepted); the handler hops to the Slint event
/// loop. Slint TextInput never receives IME letters through
/// GameActivity on the owner's tablet, so this is the only text path.
type TextResultHandler = Box<dyn Fn(String, String, bool) + Send + Sync>;
static TEXT_HANDLER: Mutex<Option<TextResultHandler>> = Mutex::new(None);

pub fn set_text_result_handler(handler: TextResultHandler) {
    *TEXT_HANDLER.lock().unwrap() = Some(handler);
}

pub fn dispatch_text_result(field_id: String, value: String, accepted: bool) {
    if let Some(handler) = TEXT_HANDLER.lock().unwrap().as_ref() {
        handler(field_id, value, accepted);
    }
}

pub fn mode() -> String {
    MODE.lock().unwrap().clone()
}
pub fn set_mode(m: String) {
    *MODE.lock().unwrap() = m;
}
pub fn is_player_mode() -> bool {
    mode() == "player"
}

pub fn player_state() -> PlayerState {
    PLAYER.lock().unwrap().clone()
}

pub fn status() -> String {
    STATUS.lock().unwrap().clone()
}

pub fn set_status(text: String) {
    *STATUS.lock().unwrap() = text;
}

pub fn subtitle_at(position_s: f64) -> String {
    refresh_shared();
    let offset = *SUB_OFFSET.lock().unwrap();
    let shifted = (position_s - offset).max(0.0);
    let cues = CUES.lock().unwrap();
    srt::cue_at(&cues, (shifted * 1000.0) as u64)
        .map(|c| c.text.clone())
        .unwrap_or_default()
}

/// What the player overlay shows: explicit mode wins; otherwise
/// sidecar cues when present, else the embedded track's sub-text.
/// One offset applies to both (Kotlin sets mpv sub-delay too).
pub fn display_subtitle(position_s: f64) -> String {
    let mode = SUB_MODE.lock().unwrap().clone();
    match mode.as_str() {
        "off" => String::new(),
        "embedded" => EMBEDDED_SUB.lock().unwrap().clone(),
        "sidecar" => subtitle_at(position_s),
        _ => {
            let sidecar = subtitle_at(position_s);
            if !sidecar.is_empty() || cue_count() > 0 {
                sidecar
            } else {
                EMBEDDED_SUB.lock().unwrap().clone()
            }
        }
    }
}
pub fn set_embedded_subtitle(text: String) {
    // Strip ASS override tags mpv may leave in sub-text.
    let mut clean = String::new();
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '{' => in_tag = true,
            '}' => in_tag = false,
            _ if !in_tag => clean.push(ch),
            _ => {}
        }
    }
    *EMBEDDED_SUB.lock().unwrap() = clean.trim().to_string();
}
pub fn set_subtitle_mode(mode: String) {
    *SUB_MODE.lock().unwrap() = mode;
}
pub fn set_subtitle_offset(offset: f64) {
    *SUB_OFFSET.lock().unwrap() = offset;
}
pub fn subtitle_offset() -> f64 {
    *SUB_OFFSET.lock().unwrap()
}
pub fn set_track_json(json: String) {
    *TRACK_JSON.lock().unwrap() = json;
}
pub fn track_json() -> String {
    TRACK_JSON.lock().unwrap().clone()
}
pub fn set_chapter_json(json: String) {
    *CHAPTER_JSON.lock().unwrap() = json;
}
pub fn chapter_json() -> String {
    CHAPTER_JSON.lock().unwrap().clone()
}
pub fn set_stream_mode(on: bool) {
    *STREAM_MODE.lock().unwrap() = on;
}
pub fn stream_mode() -> bool {
    *STREAM_MODE.lock().unwrap()
}
pub fn set_pip_mode(on: bool) {
    *PIP_MODE.lock().unwrap() = on;
}
pub fn pip_mode() -> bool {
    *PIP_MODE.lock().unwrap()
}
pub fn set_finished(on: bool) {
    *FINISHED.lock().unwrap() = on;
}
pub fn finished() -> bool {
    *FINISHED.lock().unwrap()
}

pub fn subtitle_name() -> String {
    refresh_shared();
    SUBTITLE_NAME.lock().unwrap().clone()
}

pub fn cue_count() -> usize {
    refresh_shared();
    CUES.lock().unwrap().len()
}

// ---- Player batch 1 contract ----

/// Record now-playing meta for the player UI (other process):
/// title + live/next-episode pulled from the identity JSON the
/// shell already builds. Written to player-meta.txt
/// (title\nlive 0/1\nnext_label\nnext_id) and mirrored locally.
pub fn write_player_meta(title: &str, identity_json: &str) {
    let identity: serde_json::Value =
        serde_json::from_str(identity_json).unwrap_or(serde_json::Value::Null);
    let live = identity.get("live").and_then(|v| v.as_bool()).unwrap_or(false);
    let next_label = identity
        .get("next_label")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .replace('\n', " ");
    let next_id = identity
        .get("next_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .replace('\n', " ");
    let title = title.replace('\n', " ");
    shared_write(
        "player-meta.txt",
        &format!("{title}\n{}\n{next_label}\n{next_id}", u8::from(live)),
    );
    *SHARED_META_MTIME.lock().unwrap() = shared_mtime("player-meta.txt");
    *PLAYER_META.lock().unwrap() = (title, live, next_label, next_id);
}

/// (title, live, next_episode_label) for the player chrome.
pub fn player_meta() -> (String, bool, String) {
    refresh_shared();
    let (title, live, next_label, _) = PLAYER_META.lock().unwrap().clone();
    (title, live, next_label)
}

/// Ask the shell process to play the next episode: the request
/// file carries next_id (series episode id or "vod:<id>"); the
/// shell tick polls and consumes it via take_next_episode_request.
pub fn request_next_episode() {
    refresh_shared();
    let next_id = PLAYER_META.lock().unwrap().3.clone();
    if next_id.is_empty() {
        set_status("لا توجد حلقة قادمة".into());
        return;
    }
    shared_write("next-episode-request.txt", &next_id);
    set_status("جارٍ تجهيز الحلقة القادمة…".into());
}

/// Consume a pending next-episode request (read + delete).
pub fn take_next_episode_request() -> Option<String> {
    let dir = files_dir_path()?;
    let path = dir.join("next-episode-request.txt");
    let raw = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let id = raw.trim().to_string();
    (!id.is_empty()).then_some(id)
}

pub fn set_aspect_label(label: String) {
    *ASPECT_LABEL.lock().unwrap() = label;
}
pub fn aspect_label() -> String {
    let label = ASPECT_LABEL.lock().unwrap().clone();
    if label.is_empty() { "تلقائي".into() } else { label }
}
pub fn set_sleep_label(label: String) {
    *SLEEP_LABEL.lock().unwrap() = label;
}
pub fn sleep_label() -> String {
    let label = SLEEP_LABEL.lock().unwrap().clone();
    if label.is_empty() { "بدون مؤقت".into() } else { label }
}
pub fn set_video_transform_json(json: String) {
    *VIDEO_TRANSFORM_JSON.lock().unwrap() = json;
}
pub fn video_transform_json() -> String {
    VIDEO_TRANSFORM_JSON.lock().unwrap().clone()
}
pub fn set_gesture_pct(kind: &str, pct: i32) {
    let pct = pct.clamp(0, 100);
    match kind {
        "brightness" => BRIGHTNESS_PCT.store(pct, std::sync::atomic::Ordering::SeqCst),
        "volume" => VOLUME_PCT.store(pct, std::sync::atomic::Ordering::SeqCst),
        _ => {}
    }
}
pub fn brightness_pct() -> i32 {
    BRIGHTNESS_PCT.load(std::sync::atomic::Ordering::SeqCst)
}
pub fn volume_pct() -> i32 {
    VOLUME_PCT.load(std::sync::atomic::Ordering::SeqCst)
}

fn fmt_clock(position_s: f64) -> String {
    let total = position_s.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", total / 3600, (total / 60) % 60, total % 60)
}

/// Bookmark the current moment: append "title\thh:mm:ss" to the
/// shared moments.txt (both processes see the same file).
pub fn mark_moment(position_s: f64) {
    refresh_shared();
    let title = PLAYER_META.lock().unwrap().0.clone();
    let title = if title.is_empty() { "EMBER".to_string() } else { title };
    let clock = fmt_clock(position_s);
    let written = files_dir_path().is_some_and(|dir| {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("moments.txt"))
            .and_then(|mut f| writeln!(f, "{title}\t{clock}"))
            .is_ok()
    });
    set_status(if written {
        format!("حُفظت اللحظة عند {clock}")
    } else {
        "تعذر حفظ اللحظة".into()
    });
}

/// Nearest sidecar cue start (seconds) within 10s of position.
fn nearest_cue_start(cues: &[Cue], position_s: f64) -> Option<f64> {
    cues.iter()
        .map(|c| c.start_ms as f64 / 1000.0)
        .filter(|start| (start - position_s).abs() <= 10.0)
        .min_by(|a, b| {
            (a - position_s)
                .abs()
                .partial_cmp(&(b - position_s).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

/// Sync by ear: the user taps when they hear a line start; the
/// nearest sidecar cue is aligned to that instant by setting the
/// subtitle offset to position - cue_start (same offset semantics
/// as subtitle_at), routed through the existing Kotlin adjust path
/// so mpv sub-delay + per-series memory stay in step.
pub fn sync_subtitle_by_ear(position_s: f64) {
    refresh_shared();
    let cues = CUES.lock().unwrap().clone();
    if cues.is_empty() {
        set_status("لا ترجمة جانبية محملة للمزامنة بالسمع".into());
        return;
    }
    let Some(cue_start) = nearest_cue_start(&cues, position_s) else {
        set_status("لا سطر ترجمة قريب من هذا الموضع".into());
        return;
    };
    let new_offset = (position_s - cue_start).clamp(-30.0, 30.0);
    let delta = new_offset - subtitle_offset();
    set_subtitle_offset(new_offset);
    adjust_subtitle_offset(delta);
    set_status(format!("ضُبطت الترجمة بالسمع: إزاحة {new_offset:+.1}ث"));
}

/// Subtitle style (size, color, opacity, outline, bold, font)
/// persisted shared so both processes render it identically.
pub fn save_subtitle_style(
    size: f32,
    color: i32,
    opacity: f32,
    outline: f32,
    bold: bool,
    font: i32,
) {
    shared_write(
        "subtitle-style.txt",
        &format!("{size} {color} {opacity} {outline} {} {font}", u8::from(bold)),
    );
}

fn parse_subtitle_style(raw: &str) -> Option<(f32, i32, f32, f32, bool, i32)> {
    let mut it = raw.split_whitespace();
    Some((
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()? == "1",
        it.next()?.parse().ok()?,
    ))
}

pub fn load_subtitle_style() -> Option<(f32, i32, f32, f32, bool, i32)> {
    let raw = files_dir_path()
        .and_then(|d| std::fs::read_to_string(d.join("subtitle-style.txt")).ok())?;
    parse_subtitle_style(&raw)
}

#[cfg(test)]
mod batch1_tests {
    use super::*;

    #[test]
    fn subtitle_style_round_trip() {
        let parsed = parse_subtitle_style("28 2 0.9 1.5 1 3").unwrap();
        assert_eq!(parsed, (28.0, 2, 0.9, 1.5, true, 3));
        assert!(parse_subtitle_style("28 2").is_none());
        assert!(parse_subtitle_style("").is_none());
        assert_eq!(parse_subtitle_style("20 0 1 0 0 0").unwrap().4, false);
    }

    #[test]
    fn nearest_cue_within_window() {
        let cues = vec![
            Cue { start_ms: 5_000, end_ms: 7_000, text: "أ".into() },
            Cue { start_ms: 20_000, end_ms: 22_000, text: "ب".into() },
        ];
        assert_eq!(nearest_cue_start(&cues, 18.0), Some(20.0));
        assert_eq!(nearest_cue_start(&cues, 12.0), Some(5.0));
        assert_eq!(nearest_cue_start(&cues, 40.0), None);
        assert_eq!(nearest_cue_start(&[], 1.0), None);
    }
}

#[cfg(target_os = "android")]
mod android {
    use super::*;
    use jni::objects::{GlobalRef, JByteArray, JClass, JObject, JString, JValue};
    use jni::sys::{jboolean, jdouble, jint, jobject};
    use jni::{JNIEnv, JavaVM};
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static VM: OnceLock<JavaVM> = OnceLock::new();
    static FILES_DIR: OnceLock<PathBuf> = OnceLock::new();

    /// Record the files dir before any other init work, so the very
    /// first breadcrumb can be written even if JNI init then hangs.
    pub fn set_files_dir(dir: PathBuf) {
        let _ = FILES_DIR.set(dir);
    }

    /// Append a stage breadcrumb (same stage.txt Kotlin writes) so a
    /// native crash leaves a trail for the next launch's crash screen.
    /// Timestamped and fsynced: the last stage must survive an
    /// immediate native crash or ANR kill.
    pub fn stage(name: &str) {
        if let Some(dir) = FILES_DIR.get() {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("stage.txt"))
            {
                let millis = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let _ = writeln!(f, "{millis} rust {name}");
                let _ = f.flush();
                let _ = f.sync_all();
            }
        }
    }
    // Updated on every android_main: activity recreation in the same
    // process must not leave a destroyed activity pinned forever.
    static ACTIVITY: Mutex<Option<GlobalRef>> = Mutex::new(None);
    static WATCHDOG_ONCE: std::sync::Once = std::sync::Once::new();

    /// Called once from android_main before the UI starts.
    pub fn init(vm_ptr: *mut std::ffi::c_void, activity_ptr: *mut std::ffi::c_void) {
        stage("bridge-init-start");
        // SAFETY: pointers come from android-activity's AndroidApp and stay
        // valid for the process lifetime; the activity is promoted to a
        // global reference before use from other threads.
        let vm = unsafe { JavaVM::from_raw(vm_ptr.cast()) }.expect("JavaVM::from_raw");
        stage("bridge-vm-ready");
        if let Ok(mut env) = vm.attach_current_thread() {
            stage("bridge-thread-attached");
            let activity = unsafe { JObject::from_raw(activity_ptr.cast()) };
            // Mode dispatch: activity class name wins over any extra.
            if let Ok(class) = env.get_object_class(&activity) {
                if let Ok(name_obj) = env
                    .call_method(&class, "getSimpleName", "()Ljava/lang/String;", &[])
                    .and_then(|v| v.l())
                {
                    if let Ok(name) = env.get_string(&JString::from(name_obj)) {
                        let name: String = name.into();
                        super::set_mode(
                            if name.contains("Player") { "player" } else { "bench" }
                                .to_string(),
                        );
                    }
                }
            }
            if let Ok(global) = env.new_global_ref(&activity) {
                *ACTIVITY.lock().unwrap() = Some(global);
            }
            stage("bridge-activity-ref");
            // Hand the files dir to the watchdog + crash reader.
            if let Some(dir) = files_dir(&mut env) {
                let _ = FILES_DIR.set(dir.clone());
                stage("bridge-files-dir");
                WATCHDOG_ONCE.call_once(|| {
                    crate::watchdog::start(dir.clone());
                    crate::install_panic_hook(dir.clone());
                });
                stage("watchdog-started");
                stage("panic-hook-installed");
            }
        }
        let _ = VM.set(vm);
        stage("bridge-init-done");
    }

    fn files_dir(env: &mut JNIEnv) -> Option<PathBuf> {
        let activity = ACTIVITY.lock().unwrap().clone()?;
        let dir = env
            .call_method(activity.as_obj(), "getFilesDir", "()Ljava/io/File;", &[])
            .ok()?
            .l()
            .ok()?;
        let path = env
            .call_method(&dir, "getAbsolutePath", "()Ljava/lang/String;", &[])
            .ok()?
            .l()
            .ok()?;
        let path: String = env.get_string(&JString::from(path)).ok()?.into();
        Some(PathBuf::from(path))
    }

    /// A pending Java exception makes further JNI calls undefined;
    /// clear it at every bridge entry/exit.
    fn clear_pending(env: &mut JNIEnv) {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
    }

    fn bridge_class<'a>(env: &mut JNIEnv<'a>) -> Option<JClass<'a>> {
        clear_pending(env);
        let activity = ACTIVITY.lock().unwrap().clone()?;
        let loader = env
            .call_method(
                activity.as_obj(),
                "getClassLoader",
                "()Ljava/lang/ClassLoader;",
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        let name = env.new_string("app.ember.bench.Bridge").ok()?;
        let class = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&name)],
            )
            .ok()?
            .l()
            .ok()?;
        Some(JClass::from(class))
    }

    fn call_bridge(method: &str, signature: &str, args: &[JValue]) {
        let Some(vm) = VM.get() else { return };
        let Ok(mut env) = vm.attach_current_thread() else {
            return;
        };
        let Some(class) = bridge_class(&mut env) else {
            return;
        };
        if env.call_static_method(&class, method, signature, args).is_err() {
            let _ = env.exception_clear();
        }
    }

    pub fn pick_video() {
        call_bridge("pickVideo", "()V", &[]);
    }
    pub fn pick_subtitle() {
        call_bridge("pickSubtitle", "()V", &[]);
    }
    pub fn toggle_play() {
        call_bridge("togglePlay", "()V", &[]);
    }
    pub fn seek_by(seconds: f64) {
        call_bridge("seekBy", "(D)V", &[JValue::Double(seconds)]);
    }
    pub fn seek_fraction(fraction: f64) {
        call_bridge("seekFraction", "(D)V", &[JValue::Double(fraction)]);
    }
    pub fn export_log() {
        call_bridge("shareWatchdogLog", "()V", &[]);
    }

    pub fn files_dir_path() -> Option<PathBuf> {
        FILES_DIR.get().cloned()
    }

    fn call_bridge_string(method: &str) -> Option<String> {
        let vm = VM.get()?;
        let mut env = vm.attach_current_thread().ok()?;
        let class = bridge_class(&mut env)?;
        let value = env
            .call_static_method(&class, method, "()Ljava/lang/String;", &[])
            .ok()?
            .l()
            .ok()?;
        if value.is_null() {
            return None;
        }
        env.get_string(&JString::from(value)).ok().map(Into::into)
    }

    pub fn cache_dir_path() -> Option<PathBuf> {
        call_bridge_string("cacheDirPath").map(PathBuf::from)
    }
    pub fn version_name() -> String {
        call_bridge_string("versionName").unwrap_or_else(|| "0.4.1-phase3".into())
    }
    pub fn open_bench() {
        call_bridge("openBench", "()V", &[]);
    }
    pub fn open_diagnostics() {
        call_bridge("openDiagnostics", "()V", &[]);
    }
    /// Play a stream URL in the bench player surface (Phase 2).
    /// URL/subtitle are secrets: passed to Kotlin only, never logged.
    pub fn play_stream(
        url: &str,
        title: &str,
        subtitle_url: &str,
        headers_json: &str,
        fallbacks_json: &str,
        start_secs: f64,
        identity_json: &str,
    ) {
        play_stream_with_record(
            url,
            title,
            subtitle_url,
            headers_json,
            fallbacks_json,
            start_secs,
            identity_json,
            "",
        )
    }

    /// Like [`play_stream`], plus a live-recording file path:
    /// mpv `stream-record` writes the playing stream there (one
    /// connection, no second download). "" = no recording.
    pub fn play_stream_with_record(
        url: &str,
        title: &str,
        subtitle_url: &str,
        headers_json: &str,
        fallbacks_json: &str,
        start_secs: f64,
        identity_json: &str,
        record_path: &str,
    ) {
        // Player chrome meta crosses to :bench via shared file.
        super::write_player_meta(title, identity_json);
        let Some(vm) = VM.get() else { return };
        let Ok(mut env) = vm.attach_current_thread() else { return };
        let Some(class) = bridge_class(&mut env) else { return };
        let strs: Vec<_> = [
            url,
            title,
            subtitle_url,
            headers_json,
            fallbacks_json,
            identity_json,
            record_path,
        ]
            .iter()
            .map(|s| env.new_string(s))
            .collect();
        if strs.iter().any(|s| s.is_err()) {
            return;
        }
        let objs: Vec<_> = strs.into_iter().map(|s| s.unwrap()).collect();
        // (url,title,subtitle,headers,fallbacks,start,identity,recordPath)
        let args: Vec<JValue> = objs[..5]
            .iter()
            .map(|o| JValue::Object(o))
            .chain([JValue::Double(start_secs)])
            .chain([JValue::Object(&objs[5]), JValue::Object(&objs[6])])
            .collect();
        if env.call_static_method(
            &class, "playStream",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;DLjava/lang/String;Ljava/lang/String;)V",
            &args,
        ).is_err() {
            let _ = env.exception_clear();
            stage("play-stream-failed");
        }
    }
    /// Open an https URL in the system browser/app (trailers,
    /// provider pages, homepages). Kotlin validates the scheme.
    pub fn open_url(url: &str) {
        call_bridge_string_arg("openUrl", url);
    }
    pub fn cycle_speed() { call_bridge("cycleSpeed", "()V", &[]); }
    pub fn select_track(id: &str) { call_bridge_string_arg("selectTrack", id); }
    pub fn set_speed(speed: f64) {
        call_bridge("setSpeed", "(D)V", &[JValue::Double(speed)]);
    }
    pub fn adjust_subtitle_offset(delta: f64) {
        call_bridge("adjustSubtitleOffset", "(D)V", &[JValue::Double(delta)]);
    }
    pub fn enter_pip() { call_bridge("enterPip", "()V", &[]); }
    pub fn adjust_brightness(delta: f64) {
        call_bridge("adjustBrightness", "(D)V", &[JValue::Double(delta)]);
    }
    pub fn adjust_volume(delta: f64) {
        call_bridge("adjustVolume", "(D)V", &[JValue::Double(delta)]);
    }
    pub fn replay() { call_bridge("replay", "()V", &[]); }
    pub fn close_player() { call_bridge("closePlayer", "()V", &[]); }
    pub fn cycle_audio() { call_bridge("cycleAudio", "()V", &[]); }
    pub fn cycle_aspect() { call_bridge("cycleAspect", "()V", &[]); }
    pub fn set_video_transform(zoom: i32, scale_x: i32, scale_y: i32, pan_x: i32, pan_y: i32) {
        call_bridge("setVideoTransform", "(IIIII)V", &[
            JValue::Int(zoom), JValue::Int(scale_x), JValue::Int(scale_y),
            JValue::Int(pan_x), JValue::Int(pan_y),
        ]);
    }
    pub fn adjust_audio_delay(delta: f64) {
        call_bridge("adjustAudioDelay", "(D)V", &[JValue::Double(delta)]);
    }
    pub fn cycle_sleep() { call_bridge("cycleSleep", "()V", &[]); }
    pub fn cycle_subtitle_track() { call_bridge("cycleSubtitleTrack", "()V", &[]); }
    /// Open the native EditText entry sheet for one field.
    pub fn show_text_entry(
        field_id: &str,
        label: &str,
        initial: &str,
        kind: &str,
        hint: &str,
        action_label: &str,
    ) {
        let Some(vm) = VM.get() else { return };
        let Ok(mut env) = vm.attach_current_thread() else {
            return;
        };
        let Some(class) = bridge_class(&mut env) else {
            return;
        };
        let Ok(a) = env.new_string(field_id) else { return };
        let Ok(b) = env.new_string(label) else { return };
        let Ok(c) = env.new_string(initial) else { return };
        let Ok(d) = env.new_string(kind) else { return };
        let Ok(e) = env.new_string(hint) else { return };
        let Ok(f) = env.new_string(action_label) else { return };
        if env
            .call_static_method(
                &class,
                "showTextEntry",
                "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                &[
                    JValue::Object(&a),
                    JValue::Object(&b),
                    JValue::Object(&c),
                    JValue::Object(&d),
                    JValue::Object(&e),
                    JValue::Object(&f),
                ],
            )
            .is_err()
        {
            let _ = env.exception_clear();
            stage("text-entry-show-failed");
        }
    }

    pub fn set_secure_window(on: bool) {
        call_bridge(
            "setSecureWindow",
            "(Z)V",
            &[JValue::Bool(if on { 1 } else { 0 })],
        );
    }

    // SecureStore (Kotlin Keystore AES-GCM). Called from worker
    // threads only; plaintext crosses JNI as bytes and is wiped by
    // the caller after use.
    pub fn secure_store_get(slot: &str) -> Option<Vec<u8>> {
        let vm = VM.get()?;
        let mut env = vm.attach_current_thread().ok()?;
        let class = bridge_class(&mut env)?;
        let slot_obj = env.new_string(slot).ok()?;
        let value = env
            .call_static_method(
                &class,
                "secureStoreGet",
                "(Ljava/lang/String;)[B",
                &[JValue::Object(&slot_obj)],
            )
            .ok()?
            .l()
            .ok()?;
        if value.is_null() {
            return None;
        }
        let array = JByteArray::from(value);
        let len = env.get_array_length(&array).ok()?;
        let mut buf = vec![0i8; len as usize];
        env.get_byte_array_region(&array, 0, &mut buf).ok()?;
        Some(buf.into_iter().map(|b| b as u8).collect())
    }

    pub fn secure_store_put(slot: &str, bytes: &[u8]) -> bool {
        let Some(vm) = VM.get() else { return false };
        let Ok(mut env) = vm.attach_current_thread() else {
            return false;
        };
        let Some(class) = bridge_class(&mut env) else {
            return false;
        };
        let Ok(slot_obj) = env.new_string(slot) else {
            return false;
        };
        let Ok(array) = env.new_byte_array(bytes.len() as i32) else {
            return false;
        };
        let signed: Vec<i8> = bytes.iter().map(|b| *b as i8).collect();
        if env.set_byte_array_region(&array, 0, &signed).is_err() {
            return false;
        }
        env.call_static_method(
            &class,
            "secureStorePut",
            "(Ljava/lang/String;[B)Z",
            &[JValue::Object(&slot_obj), JValue::Object(&array)],
        )
        .and_then(|v| v.z())
        .unwrap_or(false)
    }

    pub fn secure_store_delete(slot: &str) {
        let Some(vm) = VM.get() else { return };
        let Ok(mut env) = vm.attach_current_thread() else {
            return;
        };
        let Some(class) = bridge_class(&mut env) else {
            return;
        };
        if let Ok(slot_obj) = env.new_string(slot) {
            let _ = env.call_static_method(
                &class,
                "secureStoreDelete",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&slot_obj)],
            );
            clear_pending(&mut env);
        }
    }

    /// Share plain text (perf-lab report) via Android share sheet.
    pub fn share_text(text: &str) {
        call_bridge_string_arg("shareText", text);
    }
    /// Phase 4: post/schedule a release notification (title/body
    /// only, no secrets). trigger_ms <= now posts immediately.
    pub fn notify_release(id: &str, title: &str, body: &str, trigger_ms: i64) {
        let Some(vm) = VM.get() else { return };
        let Ok(mut env) = vm.attach_current_thread() else { return };
        let Some(class) = bridge_class(&mut env) else { return };
        let (Ok(a), Ok(b), Ok(c)) = (env.new_string(id), env.new_string(title), env.new_string(body)) else { return };
        let _ = env.call_static_method(&class, "notifyRelease",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;J)V",
            &[JValue::Object(&a), JValue::Object(&b), JValue::Object(&c), JValue::Long(trigger_ms)]);
        clear_pending(&mut env);
    }
    pub fn add_calendar_event(title: &str, begin_ms: i64) {
        let Some(vm) = VM.get() else { return };
        let Ok(mut env) = vm.attach_current_thread() else { return };
        let Some(class) = bridge_class(&mut env) else { return };
        let Ok(a) = env.new_string(title) else { return };
        let _ = env.call_static_method(&class, "addCalendarEvent",
            "(Ljava/lang/String;J)V",
            &[JValue::Object(&a), JValue::Long(begin_ms)]);
        clear_pending(&mut env);
    }
    pub fn copy_text(text: &str) {
        call_bridge_string_arg("copyText", text);
    }
    fn call_bridge_string_arg(method: &str, value: &str) {
        let Some(vm) = VM.get() else { return };
        let Ok(mut env) = vm.attach_current_thread() else { return };
        let Some(class) = bridge_class(&mut env) else { return };
        if let Ok(obj) = env.new_string(value) {
            if env
                .call_static_method(
                    &class,
                    method,
                    "(Ljava/lang/String;)V",
                    &[JValue::Object(&obj)],
                )
                .is_err()
            {
                clear_pending(&mut env);
            }
        }
    }
    /// mpv reconnect trial toggle (SharedPreferences ember_player).
    pub fn set_reconnect_trial(on: bool) {
        let Some(vm) = VM.get() else { return };
        let Ok(mut env) = vm.attach_current_thread() else { return };
        let Some(class) = bridge_class(&mut env) else { return };
        if env
            .call_static_method(
                &class,
                "setReconnectTrial",
                "(Z)V",
                &[JValue::Bool(on as u8)],
            )
            .is_err()
        {
            clear_pending(&mut env);
        }
    }

    // ---- Kotlin -> Rust (Bridge.native*) ----

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativePlayerState(
        mut env: JNIEnv,
        _class: JClass,
        position_s: jdouble,
        duration_s: jdouble,
        playing: jboolean,
        hud: JString,
    ) {
        let hud: String = env
            .get_string(&hud)
            .map(Into::into)
            .unwrap_or_default();
        *PLAYER.lock().unwrap() = PlayerState {
            position_s,
            duration_s,
            playing: playing != 0,
            hud,
        };
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeSubtitleText(
        mut env: JNIEnv,
        _class: JClass,
        text: JString,
        name: JString,
    ) {
        let text: String = env.get_string(&text).map(Into::into).unwrap_or_default();
        let name: String = env.get_string(&name).map(Into::into).unwrap_or_default();
        super::set_subtitle_text(&text, &name);
        let count = super::cue_count();
        set_status(format!("ترجمة محملة: {count} سطر"));
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeStatus(
        mut env: JNIEnv,
        _class: JClass,
        text: JString,
    ) {
        let text: String = env.get_string(&text).map(Into::into).unwrap_or_default();
        set_status(text);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeTextResult(
        mut env: JNIEnv,
        _class: JClass,
        field_id: JString,
        value: JString,
        accepted: jboolean,
    ) {
        let field_id: String = env
            .get_string(&field_id)
            .map(Into::into)
            .unwrap_or_default();
        let value: String = env.get_string(&value).map(Into::into).unwrap_or_default();
        super::dispatch_text_result(field_id, value, accepted != 0);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeEmbeddedSubtitle(
        mut env: JNIEnv,
        _class: JClass,
        text: JString,
    ) {
        let text: String = env.get_string(&text).map(Into::into).unwrap_or_default();
        super::set_embedded_subtitle(text);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeSubtitleMode(
        mut env: JNIEnv,
        _class: JClass,
        mode: JString,
        offset: jdouble,
    ) {
        let mode: String = env.get_string(&mode).map(Into::into).unwrap_or_default();
        super::set_subtitle_mode(mode);
        super::set_subtitle_offset(offset);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeTrackList(
        mut env: JNIEnv,
        _class: JClass,
        json: JString,
    ) {
        let json: String = env.get_string(&json).map(Into::into).unwrap_or_default();
        super::set_track_json(json);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeChapterList(
        mut env: JNIEnv,
        _class: JClass,
        json: JString,
    ) {
        let json: String = env.get_string(&json).map(Into::into).unwrap_or_default();
        super::set_chapter_json(json);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativePlayerChrome(
        _env: JNIEnv,
        _class: JClass,
        stream_mode: jboolean,
        pip_mode: jboolean,
        finished: jboolean,
    ) {
        super::set_stream_mode(stream_mode != 0);
        super::set_pip_mode(pip_mode != 0);
        super::set_finished(finished != 0);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeAspectLabel(
        mut env: JNIEnv,
        _class: JClass,
        label: JString,
    ) {
        let label: String = env.get_string(&label).map(Into::into).unwrap_or_default();
        super::set_aspect_label(label);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeSleepLabel(
        mut env: JNIEnv,
        _class: JClass,
        label: JString,
    ) {
        let label: String = env.get_string(&label).map(Into::into).unwrap_or_default();
        super::set_sleep_label(label);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeVideoTransform(
        mut env: JNIEnv,
        _class: JClass,
        json: JString,
    ) {
        let json: String = env.get_string(&json).map(Into::into).unwrap_or_default();
        super::set_video_transform_json(json);
    }

    #[no_mangle]
    pub extern "system" fn Java_app_ember_bench_Bridge_nativeGesturePct(
        mut env: JNIEnv,
        _class: JClass,
        kind: JString,
        pct: jint,
    ) {
        let kind: String = env.get_string(&kind).map(Into::into).unwrap_or_default();
        super::set_gesture_pct(&kind, pct);
    }

    // Keep jobject import used across jni versions.
    #[allow(dead_code)]
    fn _unused(_: jobject) {}
}

#[cfg(target_os = "android")]
pub use android::{
    cache_dir_path, cycle_aspect, cycle_audio, cycle_sleep, cycle_speed, cycle_subtitle_track, export_log, files_dir_path,
    init, open_bench, open_diagnostics, play_stream, play_stream_with_record,
    pick_subtitle, pick_video,
    secure_store_delete, secure_store_get, secure_store_put, seek_by, seek_fraction,
    adjust_brightness, adjust_subtitle_offset, adjust_volume, close_player, copy_text, enter_pip, open_url,
    set_video_transform, adjust_audio_delay,
    replay, select_track, set_reconnect_trial, set_speed, share_text, notify_release, add_calendar_event,
    set_files_dir, set_secure_window, show_text_entry, stage, toggle_play, version_name,
};

#[cfg(not(target_os = "android"))]
pub fn stage(_name: &str) {}
#[cfg(not(target_os = "android"))]
pub fn pick_video() {}
#[cfg(not(target_os = "android"))]
pub fn pick_subtitle() {}
#[cfg(not(target_os = "android"))]
pub fn toggle_play() {}
#[cfg(not(target_os = "android"))]
pub fn seek_by(_seconds: f64) {}
#[cfg(not(target_os = "android"))]
pub fn seek_fraction(_fraction: f64) {}
#[cfg(not(target_os = "android"))]
pub fn export_log() {}
#[cfg(not(target_os = "android"))]
pub fn files_dir_path() -> Option<std::path::PathBuf> {
    None
}
#[cfg(not(target_os = "android"))]
pub fn cache_dir_path() -> Option<std::path::PathBuf> {
    None
}
#[cfg(not(target_os = "android"))]
pub fn version_name() -> String {
    "0.4.1-phase3".into()
}
#[cfg(not(target_os = "android"))]
pub fn open_bench() {}
#[cfg(not(target_os = "android"))]
pub fn open_diagnostics() {}
#[cfg(not(target_os = "android"))]
pub fn play_stream(_u: &str, _t: &str, _s: &str, _h: &str, _f: &str, _start: f64, _id: &str) {}
#[cfg(not(target_os = "android"))]
pub fn play_stream_with_record(
    _u: &str,
    _t: &str,
    _s: &str,
    _h: &str,
    _f: &str,
    _start: f64,
    _id: &str,
    _record: &str,
) {
    write_player_meta(_t, _id);
}
#[cfg(not(target_os = "android"))]
pub fn open_url(_url: &str) {}
#[cfg(not(target_os = "android"))]
pub fn adjust_brightness(_delta: f64) {}
#[cfg(not(target_os = "android"))]
pub fn adjust_volume(_delta: f64) {}
#[cfg(not(target_os = "android"))]
pub fn cycle_speed() {}
#[cfg(not(target_os = "android"))]
pub fn cycle_audio() {}
#[cfg(not(target_os = "android"))]
pub fn set_video_transform(_z: i32, _x: i32, _y: i32, _px: i32, _py: i32) {}
#[cfg(not(target_os = "android"))]
pub fn adjust_audio_delay(_delta: f64) {}
#[cfg(not(target_os = "android"))]
pub fn cycle_subtitle_track() {}
#[cfg(not(target_os = "android"))]
pub fn set_secure_window(_on: bool) {}
#[cfg(not(target_os = "android"))]
pub fn show_text_entry(
    _field_id: &str,
    _label: &str,
    _initial: &str,
    _kind: &str,
    _hint: &str,
    _action_label: &str,
) {
}
#[cfg(not(target_os = "android"))]
pub fn secure_store_get(_slot: &str) -> Option<Vec<u8>> {
    None
}
#[cfg(not(target_os = "android"))]
pub fn secure_store_put(_slot: &str, _bytes: &[u8]) -> bool {
    false
}
#[cfg(not(target_os = "android"))]
pub fn secure_store_delete(_slot: &str) {}
#[cfg(not(target_os = "android"))]
pub fn share_text(_text: &str) {}
#[cfg(not(target_os = "android"))]
pub fn notify_release(_id: &str, _t: &str, _b: &str, _ms: i64) {}
#[cfg(not(target_os = "android"))]
pub fn add_calendar_event(_t: &str, _ms: i64) {}
#[cfg(not(target_os = "android"))]
pub fn copy_text(_text: &str) {}
#[cfg(not(target_os = "android"))]
pub fn set_reconnect_trial(_on: bool) {}
#[cfg(not(target_os = "android"))]
pub fn select_track(_id: &str) {}
#[cfg(not(target_os = "android"))]
pub fn set_speed(_speed: f64) {}
#[cfg(not(target_os = "android"))]
pub fn adjust_subtitle_offset(_delta: f64) {}
#[cfg(not(target_os = "android"))]
pub fn enter_pip() {}
#[cfg(not(target_os = "android"))]
pub fn replay() {}
#[cfg(not(target_os = "android"))]
pub fn close_player() {}
#[cfg(not(target_os = "android"))]
pub fn cycle_aspect() {}
#[cfg(not(target_os = "android"))]
pub fn cycle_sleep() {}
