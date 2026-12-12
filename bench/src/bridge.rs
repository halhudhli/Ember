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
    let cues = CUES.lock().unwrap();
    srt::cue_at(&cues, (position_s * 1000.0) as u64)
        .map(|c| c.text.clone())
        .unwrap_or_default()
}

pub fn subtitle_name() -> String {
    SUBTITLE_NAME.lock().unwrap().clone()
}

pub fn cue_count() -> usize {
    CUES.lock().unwrap().len()
}

#[cfg(target_os = "android")]
mod android {
    use super::*;
    use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
    use jni::sys::{jboolean, jdouble, jobject};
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
    static ACTIVITY: OnceLock<GlobalRef> = OnceLock::new();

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
            if let Ok(global) = env.new_global_ref(&activity) {
                let _ = ACTIVITY.set(global);
            }
            stage("bridge-activity-ref");
            // Hand the files dir to the watchdog + crash reader.
            if let Some(dir) = files_dir(&mut env) {
                let _ = FILES_DIR.set(dir.clone());
                stage("bridge-files-dir");
                crate::watchdog::start(dir.clone());
                stage("watchdog-started");
                crate::install_panic_hook(dir);
                stage("panic-hook-installed");
            }
        }
        let _ = VM.set(vm);
        stage("bridge-init-done");
    }

    fn files_dir(env: &mut JNIEnv) -> Option<PathBuf> {
        let activity = ACTIVITY.get()?;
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

    fn bridge_class<'a>(env: &mut JNIEnv<'a>) -> Option<JClass<'a>> {
        let activity = ACTIVITY.get()?;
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
        let cues = srt::parse_srt(&text);
        let count = cues.len();
        *CUES.lock().unwrap() = cues;
        *SUBTITLE_NAME.lock().unwrap() = name;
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

    // Keep jobject import used across jni versions.
    #[allow(dead_code)]
    fn _unused(_: jobject) {}
}

#[cfg(target_os = "android")]
pub use android::{
    export_log, init, pick_subtitle, pick_video, seek_by, seek_fraction, set_files_dir, stage,
    toggle_play,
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
