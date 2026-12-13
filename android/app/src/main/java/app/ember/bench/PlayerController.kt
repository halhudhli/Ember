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
object PlayerController : MPVLib.EventObserver, MPVLib.LogObserver {
    private const val TAG = "EmberPlayer"

    // Last mpv log lines (URLs redacted to host) for on-screen
    // error explanation + diagnostics export.
    private val logTail = ArrayDeque<String>()
    @Volatile private var appContextRef: Context? = null

    override fun logMessage(prefix: String, level: Int, text: String) {
        val clean = redactUrls(text.trim())
        if (clean.isEmpty()) return
        synchronized(logTail) {
            logTail.addLast("[$prefix] $clean")
            while (logTail.size > 60) logTail.removeFirst()
        }
    }

    fun logTailText(): String = synchronized(logTail) { logTail.joinToString("\n") }

    private fun redactUrls(s: String): String =
        s.replace(Regex("https?://([^/\\s'\"]+)[^\\s'\"]*"), "https://$1/…")

    /**
     * The libmpv AAR's FFmpeg uses mbedTLS with NO CA bundle, so
     * tls-verify=yes fails every HTTPS stream (-13). Build a PEM
     * bundle from Android's system CA store and point mpv at it.
     */
    @Volatile private var caBundlePath: String? = null

    /** Build CA bundle at app start on a background thread (Claude
     *  diagnosis): first playback must not wait on ~140 certs. */
    fun prebuildCaBundle(context: Context) {
        Thread { systemCaBundle(context.applicationContext) }.start()
    }

    @Synchronized
    private fun systemCaBundle(context: Context): String? {
        caBundlePath?.let { return it }
        return try {
            val out = File(context.filesDir, "cacert.pem")
            // Rebuild every launch (~140 roots) in background so
            // Mainline CA updates/revocations are never frozen.
            val sb = StringBuilder()
            val ks = java.security.KeyStore.getInstance("AndroidCAStore")
            ks.load(null, null)
            val encoder = java.util.Base64.getEncoder()
            for (alias in ks.aliases()) {
                if (!alias.startsWith("system:")) continue
                val cert = ks.getCertificate(alias) ?: continue
                sb.append("-----BEGIN CERTIFICATE-----\n")
                sb.append(
                    encoder.encodeToString(cert.encoded)
                        .chunked(64).joinToString("\n"),
                )
                sb.append("\n-----END CERTIFICATE-----\n")
            }
            if (sb.length < 10_000) return null
            // Atomic publish: other processes may read concurrently.
            val tmp = File(context.filesDir, "cacert.pem.tmp-${android.os.Process.myPid()}")
            tmp.writeText(sb.toString())
            if (!tmp.renameTo(out)) { tmp.delete(); return null }
            Breadcrumbs.mark("cacert-bundle bytes=${sb.length}")
            caBundlePath = out.absolutePath
            out.absolutePath
        } catch (e: Exception) {
            Breadcrumbs.mark("cacert-bundle-failed ${e.javaClass.simpleName}")
            null
        }
    }

    private var mpv: MPVLib? = null
    private var surface: Surface? = null
    // True only after attachSurface + vo set on main thread. loadfile
    // is gated on this: loading before attach burned retry/fallback
    // attempts and could start paused (surface race).
    @Volatile private var surfaceAttached: Boolean = false
    @Volatile private var pendingPlay: Boolean = false
    @Volatile private var wantPlaying: Boolean = true
    private var loadedPath: String? = null
    private var videoFd: ParcelFileDescriptor? = null
    private var resumePositionSeconds: Double = 0.0
    private var exitSummary: String = ""
    private var surfaceWidth: Int = 0
    private var surfaceHeight: Int = 0
    private var fallbacks: List<Pair<String, Map<String, String>>> = emptyList()
    private var currentHeaders: Map<String, String> = emptyMap()
    private var streamTitle: String = "EMBER"
    private var retriesLeft: Int = 0
    @Volatile private var loadStartedAtMs: Long = 0L
    private var lastPosition: Double = -1.0
    private var stalledSinceMs: Long = 0L
    private var speedIndex: Int = 2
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
                surfaceAttached = true
                Breadcrumbs.mark("mpv-attach-done")
                if (pendingPlay || loadedPath != null) {
                    // First play queued before attach, or surface
                    // regained: (re)open at saved spot, playing state
                    // preserved (queued first play wants playing).
                    pendingPlay = false
                    startLoad(player)
                }
                startPolling()
            }
        }.start()
    }

    fun onSurfaceDestroyed() {
        polling = false
        surfaceAttached = false
        val player = mpv
        if (player == null) {
            surface = null
            return
        }
        // Only a real playing file updates resume/wantPlaying: a
        // queued first play must keep its startSecs + wantPlaying.
        val pos = player.getPropertyDouble("time-pos") ?: 0.0
        val dur = player.getPropertyDouble("duration") ?: 0.0
        if (dur > 0 && pos > 0.5) resumePositionSeconds = pos
        if (dur > 0) wantPlaying = player.getPropertyBoolean("pause") == false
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
        player.setOptionString("cache-secs", "60")
        player.setOptionString("demuxer-max-bytes", "150MiB")
        player.setOptionString("demuxer-max-back-bytes", "50MiB")
        player.setOptionString("network-timeout", "30")
        // mawj network method, translated to mpv (tvApp fast-start
        // values + phone LoadControl spirit): readahead, pause to
        // refill instead of stuttering, exact seek, Arabic-first
        // track language, reconnect on dropped debrid links.
        player.setOptionString("alang", "ara,ar,eng,en")
        player.setOptionString("slang", "ara,ar,eng,en")
        player.setOptionString("tls-verify", "yes")
        appContextRef = context.applicationContext
        val caFile = caBundlePath
            ?: File(context.filesDir, "cacert.pem")
                .takeIf { it.length() > 10_000 }?.absolutePath
            ?: systemCaBundle(context)
        // Verification stays ON even if the bundle build failed:
        // silently disabling TLS checks is never the fallback.
        caFile?.let {
            player.setOptionString("tls-ca-file", it)
        } ?: Breadcrumbs.mark("cacert-missing-tls-verify-stays-on")
        // Debrid link reconnect trial, behind toggle (default off):
        // SharedPreferences ember_player/reconnect_trial.
        val reconnectTrial = context.getSharedPreferences("ember_player", Context.MODE_PRIVATE)
            .getBoolean("reconnect_trial", false)
        if (reconnectTrial) {
            player.setOptionString(
                "stream-lavf-o",
                "reconnect=1,reconnect_streamed=1,reconnect_on_network_error=1,reconnect_delay_max=5",
            )
            Breadcrumbs.mark("reconnect-trial-on")
        }
        player.setOptionString("ytdl", "no")
        player.setOptionString("audio-fallback-to-null", "yes")
        player.setOptionString("volume-max", "200")
        Breadcrumbs.mark("mpv-init-start")
        player.init()
        Breadcrumbs.mark("mpv-init-done")
        player.addObserver(this)
        player.addLogObserver(this)
        player.requestLogMessages("warn")
        // Light summary only: never read the exit trace on this path.
        exitSummary = CrashReader.summaryLight(context)
        mpv = player
        return player
    }

    /** Single loadfile gate: only called with surface attached.
     *  start position is set before loadfile (no seek race), pause
     *  state applied after. Headers re-applied so a queued/recovered
     *  load never inherits a previous source's headers. */
    private fun startLoad(player: MPVLib) {
        val path = loadedPath ?: return
        applyHeaders(player, currentHeaders)
        val start = if (resumePositionSeconds > 1.0) resumePositionSeconds else 0.0
        player.setPropertyDouble("start", start)
        Breadcrumbs.mark(
            "stream-load host=" + runCatching { java.net.URI(path).host }.getOrNull(),
        )
        loadStartedAtMs = System.currentTimeMillis()
        player.command(arrayOf("loadfile", path))
        player.setPropertyBoolean("pause", !wantPlaying)
        Bridge.nativeStatus(
            if (start > 1.0) "استئناف من ${fmtTime(start)} — $streamTitle"
            else "يُشغَّل: $streamTitle",
        )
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
        streamTitle = displayName
        currentHeaders = emptyMap()
        fallbacks = emptyList()
        retriesLeft = 0
        wantPlaying = true
        if (!surfaceAttached) {
            pendingPlay = true
            Bridge.nativeStatus("بانتظار سطح الفيديو…")
            return
        }
        startLoad(player)
    }

    /** Phase 2 stream playback (mawj method): direct URL with
     *  proxyHeaders, resume position, ranked fallbacks. Subtitle
     *  arrives sidecar from Rust; legacy subtitleUrl still fetched
     *  here with timeout + cp1256 fallback. */
    fun loadUrl(
        context: Context,
        url: String,
        title: String,
        subtitleUrl: String,
        headers: Map<String, String> = emptyMap(),
        fallbackList: List<Pair<String, Map<String, String>>> = emptyList(),
        startSecs: Double = 0.0,
    ) {
        Thread {
            val player = ensurePlayer(context) ?: return@Thread
            loadedPath = url
            currentHeaders = headers
            fallbacks = fallbackList
            streamTitle = title
            retriesLeft = 1
            resumePositionSeconds = startSecs
            wantPlaying = true
            if (!surfaceAttached) {
                // Queue, do not loadfile: attach will startLoad once.
                pendingPlay = true
                Bridge.nativeStatus("بانتظار سطح الفيديو…")
            } else {
                startLoad(player)
            }
            if (subtitleUrl.isNotEmpty()) fetchSubtitle(subtitleUrl)
        }.start()
    }

    private fun applyHeaders(player: MPVLib, headers: Map<String, String>) {
        val ua = headers.entries.firstOrNull { it.key.equals("User-Agent", true) }?.value
        player.setPropertyString(
            "user-agent",
            ua ?: "Mozilla/5.0 (Linux; Android 17) AppleWebKit/537.36 Chrome/120 Mobile Safari/537.36",
        )
        // Clear previous source's headers, then append one by one:
        // change-list append does not split on commas, so Cookie /
        // Accept values containing commas survive (Claude diagnosis:
        // dropping them caused 403 -> -13). CR/LF still rejected.
        player.setPropertyString("http-header-fields", "")
        for ((k, v) in headers) {
            if (k.equals("User-Agent", true) || k.equals("Range", true)) continue
            if (k.any { it == ':' || it == '\r' || it == '\n' }) continue
            if (v.any { it == '\r' || it == '\n' }) continue
            player.command(
                arrayOf("change-list", "http-header-fields", "append", "$k: $v"),
            )
        }
    }

    private fun fetchSubtitle(subtitleUrl: String) {
        try {
            val conn = java.net.URL(subtitleUrl).openConnection() as java.net.HttpURLConnection
            conn.connectTimeout = 8000
            conn.readTimeout = 12000
            conn.setRequestProperty("Accept-Encoding", "gzip")
            val raw = if (conn.contentEncoding?.contains("gzip") == true) {
                java.util.zip.GZIPInputStream(conn.inputStream)
            } else {
                conn.inputStream
            }
            val bytes = raw.readBytes().take(8 * 1024 * 1024).toByteArray()
            if (bytes.size > 4 && bytes[0] == 'P'.code.toByte() && bytes[1] == 'K'.code.toByte()) {
                Bridge.nativeStatus("ترجمة مضغوطة ZIP غير مدعومة")
                return
            }
            val text = try {
                Charsets.UTF_8.newDecoder()
                    .onMalformedInput(java.nio.charset.CodingErrorAction.REPORT)
                    .decode(java.nio.ByteBuffer.wrap(bytes)).toString()
            } catch (e: Exception) {
                String(bytes, charset("windows-1256"))
            }
            Bridge.nativeSubtitleText(text, "subtitle")
        } catch (e: Exception) {
            Bridge.nativeStatus("تعذر جلب الترجمة")
        }
    }

    private fun fmtTime(secs: Double): String {
        val s = secs.toInt()
        return String.format(Locale.US, "%d:%02d", s / 60, s % 60)
    }

    /** Error/freeze recovery (mawj spirit + source fallback mawj
     *  lacks): retry same link once at position, then next ranked
     *  fallback at same position. */
    private fun recover(reason: String) {
        val player = mpv ?: return
        if (!surfaceAttached) {
            // Never burn retry/fallbacks on a surface race: queue
            // the same load for when the surface attaches.
            pendingPlay = true
            Breadcrumbs.mark("recover-queued-no-surface")
            return
        }
        if (retriesLeft > 0 && loadedPath != null) {
            retriesLeft--
            Bridge.nativeStatus("إعادة محاولة التشغيل… ($reason)")
            wantPlaying = true
            startLoad(player)
            return
        }
        val next = fallbacks.firstOrNull()
        if (next != null) {
            fallbacks = fallbacks.drop(1)
            loadedPath = next.first
            currentHeaders = next.second
            retriesLeft = 1
            Bridge.nativeStatus("تبديل لمصدر بديل… ($reason)")
            wantPlaying = true
            startLoad(player)
        } else {
            val lines = logTailText().lines()
            val cause = lines.lastOrNull {
                it.contains("HTTP error", true) || it.contains("403") ||
                    it.contains("404") || it.contains("TLS", true) ||
                    it.contains("certificate", true) ||
                    it.contains("Failed to open", true) ||
                    it.contains("error", true)
            }?.take(180)
            val tail = lines.takeLast(6).joinToString("\n")
            appContextRef?.let { ctx ->
                runCatching {
                    File(ctx.filesDir, "mpv-log.txt").writeText(
                        "reason=$reason\n" + logTailText(),
                    )
                }
            }
            Bridge.nativeStatus(
                "تعذر التشغيل: $reason — جرّب مصدرًا آخر من القائمة" +
                    (cause?.let { "\nالسبب: $it" } ?: "") + "\n$tail",
            )
        }
    }

    fun cycleSpeed() {
        val speeds = listOf(0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0)
        speedIndex = (speedIndex + 1) % speeds.size
        val speed = speeds[speedIndex]
        mpv?.setPropertyDouble("speed", speed)
        Bridge.nativeStatus("السرعة ${speed}×")
    }

    fun cycleAudio() {
        mpv?.command(arrayOf("cycle", "audio"))
        Bridge.nativeStatus("تبديل مسار الصوت")
    }

    fun cycleSubtitleTrack() {
        mpv?.command(arrayOf("cycle", "sub"))
        Bridge.nativeStatus("تبديل مسار الترجمة المضمّنة")
    }

    fun togglePlay() {
        val player = mpv ?: return
        val paused = player.getPropertyBoolean("pause") ?: true
        wantPlaying = paused
        player.setPropertyBoolean("pause", !paused)
    }

    fun seekBy(seconds: Double) {
        mpv?.command(
            arrayOf("seek", String.format(Locale.US, "%.3f", seconds), "relative+exact"),
        )
    }

    fun seekFraction(fraction: Double) {
        val player = mpv ?: return
        val duration = player.getPropertyDouble("duration") ?: return
        if (duration <= 0) return
        val target = (fraction.coerceIn(0.0, 1.0)) * duration
        player.command(
            arrayOf("seek", String.format(Locale.US, "%.3f", target), "absolute+exact"),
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
        wantPlaying = true
        pendingPlay = false
        surfaceAttached = false
        surface = null
    }

    // ---- mpv events ----

    override fun event(eventId: Int) {
        when (eventId) {
            MPVLib.MpvEvent.MPV_EVENT_FILE_LOADED -> {
                Log.i(TAG, "file loaded")
                // Perf lab: loadfile -> file-loaded (first frame
                // proxy), host only, for the Settings report.
                val started = loadStartedAtMs
                if (started > 0) {
                    val ms = System.currentTimeMillis() - started
                    val host = runCatching {
                        java.net.URI(loadedPath ?: "").host
                    }.getOrNull() ?: "-"
                    Breadcrumbs.mark("playback-first-frame-ms=$ms host=$host")
                    appContextRef?.let { ctx ->
                        runCatching {
                            File(ctx.filesDir, "perf-playback.txt")
                                .writeText("${ms}ms host=$host")
                        }
                    }
                    loadStartedAtMs = 0L
                }
            }
            MPVLib.MpvEvent.MPV_EVENT_VIDEO_RECONFIG ->
                Log.i(TAG, "video reconfig")
        }
    }

    override fun eventEndFile(reason: Int, error: Int) {
        if (reason == MPVLib.MpvEndFileReason.MPV_END_FILE_REASON_ERROR) {
            Breadcrumbs.mark("mpv-end-file-error code=$error")
            handler.post { recover("خطأ شبكة/ملف $error") }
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
        val buffering = player.getPropertyBoolean("paused-for-cache") == true
        val cachePct = player.getPropertyLong("cache-buffering-state") ?: -1
        if (buffering) {
            Bridge.nativeStatus(
                if (cachePct >= 0) "جارٍ التحميل… $cachePct%" else "جارٍ التحميل…",
            )
        }
        // Freeze guard (mawj): playing, not buffering, position
        // stuck 12s -> recover (retry, then fallback source).
        val now = System.currentTimeMillis()
        if (playing && !buffering && duration > 0) {
            if (kotlin.math.abs(position - lastPosition) < 0.05) {
                if (stalledSinceMs == 0L) stalledSinceMs = now
                if (now - stalledSinceMs > 12_000) {
                    stalledSinceMs = 0L
                    recover("تجمّد الصورة")
                }
            } else {
                stalledSinceMs = 0L
            }
        } else {
            stalledSinceMs = 0L
        }
        lastPosition = position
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
