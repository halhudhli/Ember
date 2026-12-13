package app.ember.bench

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.util.Log
import android.view.Surface
import dev.jdtech.mpv.MPVLib
import java.io.File
import java.util.Locale

/**
 * Owns the single libmpv instance for the bench.
 *
 * Hard rules from the plan, enforced here:
 *  - vo=mediacodec_embed + hwdec=mediacodec only. Never vo=gpu,
 *    never mediacodec-copy, never a frame-copy path.
 *  - mpv draws video only: sub-visibility=no, osd-level=0.
 *    Subtitles and HUD are Slint UI above the video surface.
 *  - Output changes (surface lost/regained) stop the VO, re-attach,
 *    and resume at the saved position; hwdec/vo are never changed
 *    on a playing file beyond that stop/reopen cycle.
 */
object PlayerController : MPVLib.EventObserver {
    private const val TAG = "EmberPlayer"

    private var mpv: MPVLib? = null
    private var surface: Surface? = null
    private var loadedPath: String? = null
    private var videoFd: ParcelFileDescriptor? = null
    private var resumePositionSeconds: Double = 0.0
    private var wasPlayingBeforeSurfaceLoss: Boolean = false
    private var exitSummary: String = ""
    private var surfaceWidth: Int = 0
    private var surfaceHeight: Int = 0
    private val handler = Handler(Looper.getMainLooper())
    private var polling = false

    /**
     * Called by BenchActivity when the video SurfaceView is ready.
     * libmpv create/init loads FFmpeg and can block for a long time;
     * it runs on a background thread so it can never ANR the main
     * thread or delay the first Slint frame. Surface attach and
     * playback commands hop back to the main thread.
     */
    fun onSurfaceCreated(context: Context, newSurface: Surface) {
        Breadcrumbs.mark("video-surface-created")
        surface = newSurface
        val appContext = context.applicationContext
        Thread {
            val player = ensurePlayer(appContext) ?: return@Thread
            handler.post {
                if (surface !== newSurface) return@post
                Breadcrumbs.mark("mpv-attach-start")
                player.attachSurface(newSurface)
                if (surfaceWidth > 0 && surfaceHeight > 0) {
                    player.setPropertyString(
                        "android-surface-size", "${surfaceWidth}x$surfaceHeight",
                    )
                }
                player.setPropertyString("force-window", "yes")
                player.setPropertyString("vo", "mediacodec_embed")
                Breadcrumbs.mark("mpv-attach-done")
                val path = loadedPath
                if (path != null) {
                    // Surface regained (rotation/background): reopen at saved spot.
                    player.command(arrayOf("loadfile", path))
                    if (resumePositionSeconds > 0.5) {
                        player.command(
                            arrayOf(
                                "seek",
                                String.format(Locale.US, "%.3f", resumePositionSeconds),
                                "absolute",
                            ),
                        )
                    }
                    player.setPropertyBoolean("pause", !wasPlayingBeforeSurfaceLoss)
                }
                startPolling()
            }
        }.start()
    }

    fun onSurfaceDestroyed() {
        polling = false
        val player = mpv
        if (player == null) {
            surface = null
            return
        }
        resumePositionSeconds = player.getPropertyDouble("time-pos") ?: resumePositionSeconds
        wasPlayingBeforeSurfaceLoss = player.getPropertyBoolean("pause") == false
        // Stop the VO before detaching so libmpv is done with the surface.
        player.setPropertyString("vo", "null")
        player.setPropertyString("force-window", "no")
        player.detachSurface()
        surface = null
    }

    fun onSurfaceSizeChanged(width: Int, height: Int) {
        surfaceWidth = width
        surfaceHeight = height
        mpv?.setPropertyString("android-surface-size", "${width}x$height")
    }

    @Synchronized
    private fun ensurePlayer(context: Context): MPVLib? {
        mpv?.let { return it }
        return try {
            ensurePlayerOrThrow(context)
        } catch (e: Throwable) {
            // libmpv failing must not kill the UI: surface it in status
            // and breadcrumbs so the HUD/screenshot shows the cause.
            Breadcrumbs.mark("mpv-init-failed: ${e.javaClass.name}: ${e.message}")
            Log.e(TAG, "libmpv init failed", e)
            Bridge.nativeStatus("خطأ libmpv: ${e.javaClass.simpleName}: ${e.message}")
            null
        }
    }

    private fun ensurePlayerOrThrow(context: Context): MPVLib? {
        Breadcrumbs.mark("mpv-create-start")
        val player = MPVLib.create(context.applicationContext)
        if (player == null) {
            Bridge.nativeStatus("تعذر إنشاء libmpv")
            return null
        }
        // Options must be set between create() and init().
        player.setOptionString("vo", "mediacodec_embed")
        player.setOptionString("hwdec", "mediacodec")
        player.setOptionString("sub-visibility", "no")
        player.setOptionString("osd-level", "0")
        player.setOptionString("idle", "yes")
        player.setOptionString("keep-open", "yes")
        player.setOptionString("force-window", "no")
        player.setOptionString("input-default-bindings", "no")
        player.setOptionString("terminal", "no")
        player.setOptionString("msg-level", "all=warn")
        player.setOptionString("cache-dir", File(context.cacheDir, "mpv").absolutePath)
        // Fastest start + freeze prevention: generous forward cache so
        // brief network dips never stall the picture, bounded memory.
        player.setOptionString("cache", "yes")
        player.setOptionString("cache-secs", "120")
        player.setOptionString("demuxer-max-bytes", "150MiB")
        player.setOptionString("demuxer-max-back-bytes", "50MiB")
        player.setOptionString("network-timeout", "30")
        Breadcrumbs.mark("mpv-init-start")
        player.init()
        Breadcrumbs.mark("mpv-init-done")
        player.addObserver(this)
        // Light summary only: never read the exit trace on this path.
        exitSummary = CrashReader.summaryLight(context)
        mpv = player
        return player
    }

    /** Load a SAF-picked video via its file descriptor (no copy).
     * mpv create/init runs on a background thread, never main. */
    fun loadVideo(context: Context, pfd: ParcelFileDescriptor, displayName: String) {
        Thread { loadVideoBlocking(context, pfd, displayName) }.start()
    }

    private fun loadVideoBlocking(
        context: Context,
        pfd: ParcelFileDescriptor,
        displayName: String,
    ) {
        val player = ensurePlayer(context) ?: run {
            pfd.close()
            return
        }
        videoFd?.close()
        videoFd = pfd
        val path = "fd://${pfd.fd}"
        loadedPath = path
        resumePositionSeconds = 0.0
        if (surface == null) {
            Bridge.nativeStatus("بانتظار سطح الفيديو…")
            return
        }
        player.command(arrayOf("loadfile", path))
        player.setPropertyBoolean("pause", false)
        Bridge.nativeStatus("يُشغَّل: $displayName")
    }

    /** Phase 2 stream playback: direct URL (debrid/cloud) on the
     *  same mediacodec_embed path; Arabic subtitle fetched and
     *  handed to the Slint overlay renderer. */
    fun loadUrl(context: Context, url: String, title: String, subtitleUrl: String) {
        Thread {
            val player = ensurePlayer(context) ?: return@Thread
            loadedPath = url
            resumePositionSeconds = 0.0
            if (surface == null) {
                Bridge.nativeStatus("بانتظار سطح الفيديو…")
            } else {
                player.command(arrayOf("loadfile", url))
                player.setPropertyBoolean("pause", false)
                Bridge.nativeStatus("يُشغَّل: $title")
            }
            if (subtitleUrl.isNotEmpty()) {
                try {
                    val text = java.net.URL(subtitleUrl).openStream()
                        .bufferedReader(Charsets.UTF_8).readText()
                    Bridge.nativeSubtitleText(text, "subtitle")
                } catch (e: Exception) {
                    Bridge.nativeStatus("تعذر جلب الترجمة")
                }
            }
        }.start()
    }

    fun togglePlay() {
        val player = mpv ?: return
        val paused = player.getPropertyBoolean("pause") ?: true
        player.setPropertyBoolean("pause", !paused)
    }

    fun seekBy(seconds: Double) {
        mpv?.command(
            arrayOf("seek", String.format(Locale.US, "%.3f", seconds), "relative"),
        )
    }

    fun seekFraction(fraction: Double) {
        val player = mpv ?: return
        val duration = player.getPropertyDouble("duration") ?: return
        if (duration <= 0) return
        val target = (fraction.coerceIn(0.0, 1.0)) * duration
        player.command(
            arrayOf("seek", String.format(Locale.US, "%.3f", target), "absolute"),
        )
    }

    fun shutdown() {
        polling = false
        handler.removeCallbacksAndMessages(null)
        mpv?.removeObserver(this)
        mpv?.destroy()
        mpv = null
        videoFd?.close()
        videoFd = null
        // Never reopen a stale fd:// path (fd number may be reused).
        loadedPath = null
        resumePositionSeconds = 0.0
        wasPlayingBeforeSurfaceLoss = false
        surface = null
    }

    // ---- mpv events ----

    override fun event(eventId: Int) {
        when (eventId) {
            MPVLib.MpvEvent.MPV_EVENT_FILE_LOADED ->
                Log.i(TAG, "file loaded")
            MPVLib.MpvEvent.MPV_EVENT_VIDEO_RECONFIG ->
                Log.i(TAG, "video reconfig")
        }
    }

    override fun eventEndFile(reason: Int, error: Int) {
        if (reason == MPVLib.MpvEndFileReason.MPV_END_FILE_REASON_ERROR) {
            Bridge.nativeStatus("خطأ تشغيل libmpv: $error")
        }
    }

    // ---- HUD polling (4 Hz, main thread; property reads are cheap) ----

    private fun startPolling() {
        if (polling) return
        polling = true
        handler.post(object : Runnable {
            override fun run() {
                if (!polling) return
                pushState()
                handler.postDelayed(this, 250)
            }
        })
    }

    private fun pushState() {
        val player = mpv ?: return
        val position = player.getPropertyDouble("time-pos") ?: 0.0
        val duration = player.getPropertyDouble("duration") ?: 0.0
        val playing = player.getPropertyBoolean("pause") == false
        if (position > 0) resumePositionSeconds = position
        val hud = buildString {
            append("current-vo: ").append(player.getPropertyString("current-vo") ?: "-")
            append("\nhwdec-current: ").append(player.getPropertyString("hwdec-current") ?: "-")
            append("\ncodec: ").append(player.getPropertyString("video-codec") ?: "-")
            append("  ").append(player.getPropertyLong("dwidth") ?: 0)
            append("x").append(player.getPropertyLong("dheight") ?: 0)
            append("  fps: ").append(fmt(player.getPropertyDouble("container-fps")))
            append("\nHDR: ").append(hdrLabel(player))
            append("  dropped: ").append(player.getPropertyLong("frame-drop-count") ?: 0)
            append("  decoder-dropped: ")
            append(player.getPropertyLong("decoder-frame-drop-count") ?: 0)
            if (exitSummary.isNotEmpty()) append("\n").append(exitSummary)
        }
        Bridge.nativePlayerState(position, duration, playing, hud)
    }

    private fun hdrLabel(player: MPVLib): String {
        val gamma = player.getPropertyString("video-params/gamma") ?: return "-"
        val peak = player.getPropertyDouble("video-params/sig-peak")
        return when (gamma) {
            "pq" -> "HDR10/PQ" + (peak?.let { " peak=${fmt(it)}" } ?: "")
            "hlg" -> "HLG"
            else -> "SDR ($gamma)"
        }
    }

    private fun fmt(value: Double?): String =
        if (value == null) "-" else String.format(Locale.US, "%.2f", value)
}
