package app.ember.bench

import android.content.Context
import android.content.Intent
import android.view.WindowManager
import java.io.File
import java.lang.ref.WeakReference

/**
 * JNI bridge between the Rust/Slint UI and the Kotlin shell.
 * Rust calls the @JvmStatic methods below; Kotlin calls the native*
 * externals implemented in bench/src/bridge.rs.
 */
object Bridge {
    private var activityRef: WeakReference<BenchGameActivity>? = null

    @Volatile
    private var appContext: Context? = null

    /** Application context from EmberApplication.onCreate (all
     * processes), so secure-store/cache calls never race attach(). */
    fun init(context: Context) {
        appContext = context.applicationContext
    }

    fun attach(activity: BenchGameActivity) {
        activityRef = WeakReference(activity)
        appContext = activity.applicationContext
    }

    fun detach(activity: BenchGameActivity) {
        if (activityRef?.get() === activity) activityRef = null
    }

    private fun activity(): BenchGameActivity? = activityRef?.get()

    @JvmStatic
    fun pickVideo() {
        activity()?.runOnUiThread { activity()?.pickVideo() }
    }

    @JvmStatic
    fun pickSubtitle() {
        activity()?.runOnUiThread { activity()?.pickSubtitle() }
    }

    @JvmStatic
    fun togglePlay() {
        PlayerController.togglePlay()
    }

    @JvmStatic
    fun seekBy(seconds: Double) {
        PlayerController.seekBy(seconds)
    }

    @JvmStatic
    fun seekFraction(fraction: Double) {
        PlayerController.seekFraction(fraction)
    }

    @JvmStatic
    fun shareWatchdogLog() {
        activity()?.runOnUiThread { activity()?.shareWatchdogLog() }
    }

    // ---- Phase 1 shell bridge (Rust -> Kotlin) ----

    @JvmStatic
    fun openBench() {
        activity()?.runOnUiThread {
            activity()?.startActivity(
                Intent(activity(), BenchActivity::class.java),
            )
        }
    }

    /** Phase 2: play stream URL in bench player. URLs are secrets,
     *  passed via intent extras only, never logged. */
    @JvmStatic
    fun playStream(
        url: String,
        title: String,
        subtitleUrl: String,
        headersJson: String,
        fallbacksJson: String,
        startSecs: Double,
        identityJson: String,
        recordPath: String,
    ) {
        activity()?.runOnUiThread {
            activity()?.startActivity(
                Intent(activity(), BenchActivity::class.java).apply {
                    putExtra("stream_url", url)
                    putExtra("stream_title", title)
                    putExtra("subtitle_url", subtitleUrl)
                    putExtra("headers_json", headersJson)
                    putExtra("fallbacks_json", fallbacksJson)
                    putExtra("start_secs", startSecs)
                    // Playback identity (profile/kind/id/episode):
                    // per-series memory + local progress in :bench.
                    putExtra("identity_json", identityJson)
                    // Live recording target (mpv stream-record);
                    // empty = no recording this playback.
                    putExtra("record_path", recordPath)
                },
            )
        }
    }

    /** Open https link externally (trailer/provider/homepage).
     *  Only https is honoured; anything else is dropped. */
    @JvmStatic
    fun openUrl(url: String) {
        val uri = try { android.net.Uri.parse(url) } catch (_: Exception) { return }
        if (uri.scheme != "https" || uri.host.isNullOrEmpty()) return
        activity()?.runOnUiThread {
            try {
                activity()?.startActivity(
                    Intent(Intent.ACTION_VIEW, uri)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                )
            } catch (_: Exception) {
                Bridge.nativeStatus("لا تطبيق متاح لفتح هذا الرابط")
            }
        }
    }

    @JvmStatic fun cycleSpeed() { PlayerController.cycleSpeed() }
    @JvmStatic fun cycleAspect() { PlayerController.cycleAspect() }
    @JvmStatic fun setVideoTransform(zoom: Int, scaleX: Int, scaleY: Int, panX: Int, panY: Int) {
        PlayerController.setVideoTransform(zoom, scaleX, scaleY, panX, panY)
    }
    @JvmStatic fun adjustAudioDelay(delta: Double) {
        PlayerController.adjustAudioDelay(delta)
    }
    @JvmStatic fun cycleSleep() { PlayerController.cycleSleep() }
    @JvmStatic fun cycleAudio() { PlayerController.cycleAudio() }
    @JvmStatic fun cycleSubtitleTrack() { PlayerController.cycleSubtitleTrack() }
    @JvmStatic fun selectTrack(id: String) { PlayerController.selectTrack(id) }
    @JvmStatic fun setSpeed(speed: Double) { PlayerController.setSpeed(speed) }
    @JvmStatic fun adjustSubtitleOffset(delta: Double) {
        PlayerController.adjustSubtitleOffset(delta)
    }
    @JvmStatic fun enterPip() {
        activity()?.runOnUiThread { activity()?.enterPipMode() }
    }
    @JvmStatic fun replay() { PlayerController.replay() }

    /** Vertical-swipe brightness (player gesture): window-level,
     *  clamped, never touches system settings. */
    @JvmStatic fun adjustBrightness(delta: Double) {
        val act = activity() ?: return
        act.runOnUiThread {
            val attrs = act.window.attributes
            val current = if (attrs.screenBrightness < 0f) 0.6f
                else attrs.screenBrightness
            attrs.screenBrightness =
                (current + delta.toFloat()).coerceIn(0.05f, 1f)
            act.window.attributes = attrs
            nativeGesturePct(
                "brightness", (attrs.screenBrightness * 100).toInt())
        }
    }

    /** Vertical-swipe volume (player gesture): music stream. */
    @JvmStatic fun adjustVolume(delta: Double) {
        val ctx = appContext ?: return
        val audio = ctx.getSystemService(
            android.media.AudioManager::class.java) ?: return
        val max = audio.getStreamMaxVolume(
            android.media.AudioManager.STREAM_MUSIC)
        val current = audio.getStreamVolume(
            android.media.AudioManager.STREAM_MUSIC)
        val next = (current + (delta * max).toInt())
            .coerceIn(0, max)
        audio.setStreamVolume(
            android.media.AudioManager.STREAM_MUSIC, next, 0)
        if (max > 0) nativeGesturePct("volume", next * 100 / max)
    }
    @JvmStatic fun closePlayer() {
        activity()?.runOnUiThread { activity()?.finish() }
    }

    @JvmStatic
    fun openDiagnostics() {
        activity()?.runOnUiThread {
            activity()?.startActivity(
                Intent(activity(), CrashActivity::class.java),
            )
        }
    }

    /**
     * Native text entry sheet (real EditText + IME). Slint TextInput
     * does not receive typed letters through GameActivity on the
     * owner's tablet, so every text field routes through here.
     * Result returns via nativeTextResult.
     */
    @JvmStatic
    fun showTextEntry(
        fieldId: String,
        label: String,
        initial: String,
        kind: String,
        hint: String,
        actionLabel: String,
    ) {
        activity()?.runOnUiThread {
            activity()?.let {
                TextEntryOverlay.show(it, fieldId, label, initial, kind, hint, actionLabel)
            }
        }
    }

    /** FLAG_SECURE while login/PIN/key entry is visible. */
    @JvmStatic
    fun setSecureWindow(on: Boolean) {
        activity()?.runOnUiThread {
            val window = activity()?.window ?: return@runOnUiThread
            if (on) {
                window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
            } else {
                window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
            }
        }
    }

    @JvmStatic
    fun cacheDirPath(): String? =
        appContext?.let { File(it.cacheDir, "ember").apply { mkdirs() }.absolutePath }

    @JvmStatic
    fun versionName(): String = try {
        appContext?.packageManager
            ?.getPackageInfo(appContext!!.packageName, 0)?.versionName
            ?: "0.5.0-phase4"
    } catch (_: Exception) {
        "0.5.0-phase4"
    }

    // SecureStore: called from Rust worker threads only.
    @JvmStatic
    fun secureStoreGet(slot: String): ByteArray? =
        appContext?.let { SecureStore.get(it, slot) }

    @JvmStatic
    fun secureStorePut(slot: String, bytes: ByteArray): Boolean =
        appContext?.let { SecureStore.put(it, slot, bytes) } ?: false

    @JvmStatic
    fun secureStoreDelete(slot: String) {
        appContext?.let { SecureStore.delete(it, slot) }
    }

    /** Phase 4 release notification / scheduled alarm. */
    @JvmStatic
    fun notifyRelease(id: String, title: String, body: String, triggerMs: Long) {
        val ctx = appContext ?: return
        ReleaseNotifier.notifyOrSchedule(ctx, id, title, body, triggerMs)
        activity()?.runOnUiThread { activity()?.requestNotificationPermission() }
    }

    /** Phase 4: add release to the user's calendar app. */
    @JvmStatic
    fun addCalendarEvent(title: String, beginMs: Long) {
        activity()?.runOnUiThread {
            try {
                val intent = Intent(Intent.ACTION_INSERT).apply {
                    data = android.provider.CalendarContract.Events.CONTENT_URI
                    putExtra(android.provider.CalendarContract.Events.TITLE, title)
                    putExtra(android.provider.CalendarContract.EXTRA_EVENT_BEGIN_TIME, beginMs)
                    putExtra(android.provider.CalendarContract.EXTRA_EVENT_END_TIME, beginMs + 3600_000L)
                }
                activity()?.startActivity(intent)
            } catch (_: Exception) {
                Bridge.nativeStatus("لا تطبيق تقويم متاح")
            }
        }
    }

    /** Share plain text (perf-lab report). */
    @JvmStatic
    fun shareText(text: String) {
        activity()?.runOnUiThread {
            activity()?.let { act ->
                val intent = Intent(Intent.ACTION_SEND).apply {
                    type = "text/plain"
                    putExtra(Intent.EXTRA_SUBJECT, "EMBER — مختبر الأداء")
                    putExtra(Intent.EXTRA_TEXT, text)
                }
                act.startActivity(Intent.createChooser(intent, "مشاركة تقرير الأداء"))
            }
        }
    }

    @JvmStatic
    fun copyText(text: String) {
        val ctx = appContext ?: return
        val cm = ctx.getSystemService(android.content.ClipboardManager::class.java)
        cm?.setPrimaryClip(
            android.content.ClipData.newPlainText("EMBER perf", text),
        )
    }

    /** mpv reconnect trial toggle, read by PlayerController. */
    @JvmStatic
    fun setReconnectTrial(on: Boolean) {
        appContext?.getSharedPreferences("ember_player", Context.MODE_PRIVATE)
            ?.edit()?.putBoolean("reconnect_trial", on)?.apply()
    }

    // Implemented in Rust (bench/src/bridge.rs).
    @JvmStatic
    external fun nativePlayerState(
        positionSeconds: Double,
        durationSeconds: Double,
        playing: Boolean,
        hud: String,
    )

    @JvmStatic
    external fun nativeSubtitleText(text: String, name: String)

    @JvmStatic
    external fun nativeStatus(text: String)

    @JvmStatic
    external fun nativeTextResult(fieldId: String, value: String, accepted: Boolean)

    @JvmStatic
    external fun nativeEmbeddedSubtitle(text: String)

    @JvmStatic
    external fun nativeSubtitleMode(mode: String, offset: Double)

    @JvmStatic
    external fun nativeTrackList(json: String)

    @JvmStatic
    external fun nativeChapterList(json: String)

    @JvmStatic
    external fun nativeAspectLabel(label: String)

    @JvmStatic
    external fun nativeSleepLabel(label: String)

    @JvmStatic
    external fun nativeGesturePct(kind: String, pct: Int)
    external fun nativeVideoTransform(json: String)

    @JvmStatic
    external fun nativePlayerChrome(
        streamMode: Boolean,
        pipMode: Boolean,
        finished: Boolean,
    )
}
