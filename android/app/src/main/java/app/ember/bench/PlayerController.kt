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
    /** Playback identity JSON from :player (profile/kind/id/…).
     *  Drives per-series memory + local progress; never logged. */
    @Volatile var streamIdentityJson: String = ""
    @Volatile private var isLive: Boolean = false
        private set
    private var retriesLeft: Int = 0
    // Freeze/reconnect policy mirror (policy.rs FreezePolicy):
    // stall 12s, buffering grace 20s, 3 reconnects, backoff 1/3/7s.
    private var reconnectsDone: Int = 0
    private var bufferingSinceMs: Long = 0L
    private var lastRecoverMs: Long = 0L
    /** Live-recording target for this playback ("" = none).
     *  mpv stream-record writes the playing stream: one
     *  connection, never a second download. */
    @Volatile private var liveRecordPath: String = ""
    @Volatile private var loadStartedAtMs: Long = 0L
    private var lastPosition: Double = -1.0
    private var stalledSinceMs: Long = 0L
    private var speedIndex: Int = 2
    // Player batch 1: aspect override + sleep timer state.
    private var aspectIndex: Int = 0
    private var aspectLabel: String = "تلقائي"
    // Batch B live panels: per-channel manual zoom (percents) and
    // audio delay, persisted in playback memory by channel identity.
    private var zoomPct: Int = 100
    private var scaleXPct: Int = 100
    private var scaleYPct: Int = 100
    private var panXPct: Int = 0
    private var panYPct: Int = 0
    private var audioDelaySeconds: Double = 0.0
    private var sleepIndex: Int = 0
    private var sleepLabel: String = "بدون مؤقت"
    private val handler = Handler(Looper.getMainLooper())
    private val sleepRunnable = Runnable {
        sleepIndex = 0
        sleepLabel = "بدون مؤقت"
        Bridge.nativeSleepLabel(sleepLabel)
        mpv?.setPropertyBoolean("pause", true)
        wantPlaying = false
        saveLocalProgress(finishedOverride = null)
        Bridge.nativeStatus("انتهى مؤقت النوم — أُوقف التشغيل")
        mpv?.let { publishTracks(it) }
    }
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
                if (pendingPlay) {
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
        if (loadedPath != null && streamMode) pendingPlay = true
        val player = mpv
        if (player == null) {
            surface = null
            return
        }
        // Only a real playing file updates resume/wantPlaying: a
        // queued first play must keep its startSecs + wantPlaying.
        val pos = player.getPropertyDouble("time-pos") ?: 0.0
        val dur = player.getPropertyDouble("duration") ?: 0.0
        if (dur > 0 && pos > 0.5 && !isLive) resumePositionSeconds = pos
        saveLocalProgress(finishedOverride = null)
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
        applyMemoryBeforeLoad(player)
        val start = if (!isLive && resumePositionSeconds > 1.0) resumePositionSeconds else 0.0
        if (start > 1.0) player.setPropertyDouble("start", start)
        else player.setPropertyString("start", "none")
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
        streamIdentityJson = ""
        isLive = false
        streamMode = false
        finished = false
        pushChrome()
        currentHeaders = emptyMap()
        fallbacks = emptyList()
        retriesLeft = 0
        stopLiveRecording()
        liveRecordPath = ""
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
        identityJson: String = "",
        recordPath: String = "",
    ) {
        Thread {
            val player = ensurePlayer(context) ?: return@Thread
            loadedPath = url
            currentHeaders = headers
            fallbacks = fallbackList
            streamTitle = title
            streamIdentityJson = identityJson
            isLive = identityJson.contains("\"live\":true")
            streamMode = true
            finished = false
            lastEmbeddedSub = "\u0000"
            lastTrackJson = ""
            lastChapterJson = ""
            pushChrome()
            stopLiveRecording()
            liveRecordPath = recordPath
            retriesLeft = 3
            reconnectsDone = 0
            bufferingSinceMs = 0L
            stalledSinceMs = 0L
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
        lastRecoverMs = System.currentTimeMillis()
        val log = logTailText()
        if ((log.contains("403") || log.contains("404")) && fallbacks.isNotEmpty()) {
            retriesLeft = 0
        }
        if (retriesLeft > 0 && loadedPath != null) {
            retriesLeft--
            reconnectsDone++
            val delaySecs = when (reconnectsDone) {
                1 -> 1L
                2 -> 3L
                else -> 7L
            }
            Bridge.nativeStatus(
                "إعادة اتصال بالبث… محاولة $reconnectsDone من 3 ($reason)",
            )
            wantPlaying = true
            handler.postDelayed({ startLoad(player) }, delaySecs * 1000)
            return
        }
        val next = fallbacks.firstOrNull()
        if (next != null) {
            fallbacks = fallbacks.drop(1)
            loadedPath = next.first
            currentHeaders = next.second
            retriesLeft = 3
            reconnectsDone = 0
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
                "تعذّر استمرار البث بعد 3 محاولات إعادة اتصال: $reason — " +
                    "تُعاد المحاولة من زر التشغيل" +
                    (cause?.let { "\nالسبب: $it" } ?: "") + "\n$tail",
            )
        }
    }

    /** Start mpv stream-record for the armed live recording. */
    private fun startLiveRecording(player: MPVLib) {
        val path = liveRecordPath
        if (path.isEmpty()) return
        runCatching {
            File(path).parentFile?.mkdirs()
            if (player.getPropertyString("stream-record") != path) {
                player.setPropertyString("stream-record", path)
                Bridge.nativeStatus("يُسجَّل البث الحي على الجهاز…")
                Breadcrumbs.mark("live-record-start")
            }
        }
    }

    private fun stopLiveRecording() {
        val player = mpv ?: return
        runCatching {
            val current = player.getPropertyString("stream-record")
            if (!current.isNullOrEmpty()) {
                player.setPropertyString("stream-record", "")
                Breadcrumbs.mark("live-record-stop")
            }
        }
    }

    fun cycleSpeed() {
        // Cycle from the *actual* mpv speed, not a stale index:
        // memory-applied speeds used to reset to 1.25 on first tap.
        val speeds = listOf(0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0)
        val current = mpv?.getPropertyDouble("speed") ?: speeds[speedIndex]
        syncSpeedIndex(current)
        speedIndex = (speedIndex + 1) % speeds.size
        setSpeed(speeds[speedIndex])
    }

    /** Cycle mpv video-aspect-override: auto/16:9/4:3/21:9. */
    fun cycleAspect() {
        val values = listOf("-1", "16:9", "4:3", "21:9")
        val labels = listOf("تلقائي", "16:9", "4:3", "21:9")
        aspectIndex = (aspectIndex + 1) % values.size
        aspectLabel = labels[aspectIndex]
        mpv?.setPropertyString("video-aspect-override", values[aspectIndex])
        Bridge.nativeAspectLabel(aspectLabel)
        Bridge.nativeStatus("نسبة العرض: $aspectLabel")
        mpv?.let { publishTracks(it) }
    }

    /** Cycle sleep timer: off/15/30/60 min; pauses at expiry. */
    fun cycleSleep() {
        val minutes = listOf(0, 15, 30, 60)
        sleepIndex = (sleepIndex + 1) % minutes.size
        val mins = minutes[sleepIndex]
        handler.removeCallbacks(sleepRunnable)
        if (mins > 0) {
            handler.postDelayed(sleepRunnable, mins * 60_000L)
        }
        sleepLabel = if (mins == 0) "بدون مؤقت" else "$mins دقيقة"
        Bridge.nativeSleepLabel(sleepLabel)
        Bridge.nativeStatus("مؤقت النوم: $sleepLabel")
        mpv?.let { publishTracks(it) }
    }

    /** Apply manual zoom to mpv: video-zoom is log2 scale, pan is
     *  a fraction of the video size. */
    private fun applyVideoTransform(player: MPVLib) {
        player.setPropertyDouble(
            "video-zoom", kotlin.math.log2(zoomPct.coerceIn(50, 300) / 100.0))
        player.setPropertyDouble("video-scale-x", scaleXPct.coerceIn(50, 200) / 100.0)
        player.setPropertyDouble("video-scale-y", scaleYPct.coerceIn(50, 200) / 100.0)
        player.setPropertyDouble("video-pan-x", panXPct.coerceIn(-50, 50) / 100.0)
        player.setPropertyDouble("video-pan-y", panYPct.coerceIn(-50, 50) / 100.0)
    }

    private fun publishVideoTransform() {
        Bridge.nativeVideoTransform(
            org.json.JSONObject()
                .put("zoom", zoomPct).put("scale_x", scaleXPct)
                .put("scale_y", scaleYPct).put("pan_x", panXPct)
                .put("pan_y", panYPct).put("audio_delay", audioDelaySeconds)
                .toString(),
        )
    }

    /** Zoom panel step: applies live over playing video and is
     *  saved for this channel only. */
    fun setVideoTransform(zoom: Int, scaleX: Int, scaleY: Int, panX: Int, panY: Int) {
        zoomPct = zoom.coerceIn(50, 300)
        scaleXPct = scaleX.coerceIn(50, 200)
        scaleYPct = scaleY.coerceIn(50, 200)
        panXPct = panX.coerceIn(-50, 50)
        panYPct = panY.coerceIn(-50, 50)
        mpv?.let { applyVideoTransform(it) }
        saveMemory {
            it.put("zoomPct", zoomPct).put("scaleXPct", scaleXPct)
                .put("scaleYPct", scaleYPct).put("panXPct", panXPct)
                .put("panYPct", panYPct)
        }
        publishVideoTransform()
    }

    /** Audio panel delay step (seconds), saved per channel. */
    fun adjustAudioDelay(delta: Double) {
        audioDelaySeconds = (audioDelaySeconds + delta).coerceIn(-10.0, 10.0)
        mpv?.setPropertyDouble("audio-delay", audioDelaySeconds)
        saveMemory { it.put("audioDelay", audioDelaySeconds) }
        publishVideoTransform()
        Bridge.nativeStatus(
            "تأخير الصوت ${String.format(Locale.US, "%+.1f", audioDelaySeconds)}ث")
    }

    fun cycleAudio() {
        mpv?.command(arrayOf("cycle", "audio"))
        handler.postDelayed({ mpv?.let { publishTracks(it) } }, 300)
        Bridge.nativeStatus("تبديل مسار الصوت")
    }

    fun cycleSubtitleTrack() {
        subMode = "embedded"
        mpv?.command(arrayOf("cycle", "sub"))
        saveMemory { it.put("subMode", subMode) }
        Bridge.nativeSubtitleMode(subMode, subOffsetSeconds)
        handler.postDelayed({ mpv?.let { publishTracks(it) } }, 300)
        Bridge.nativeStatus("تبديل مسار الترجمة المضمّنة")
    }

    fun togglePlay() {
        val player = mpv ?: return
        if (finished) {
            replay()
            return
        }
        val paused = player.getPropertyBoolean("pause") ?: true
        wantPlaying = paused
        player.setPropertyBoolean("pause", !paused)
        if (!paused) saveLocalProgress(finishedOverride = null)
        updateMediaSession(force = true)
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


    // ---- Phase 3 player gaps -------------------------------------
    // Embedded subtitles render in Slint from polled mpv sub-text
    // (sub-visibility=no keeps video clean); track/chapter lists
    // come from mpv subproperties; per-series memory and local
    // progress live in filesDir JSON owned by this :bench process.
    // Player stays in :bench for isolation from the shell.

    @Volatile private var streamMode: Boolean = false
    @Volatile private var pipMode: Boolean = false
    @Volatile private var finished: Boolean = false
    @Volatile private var subMode: String = "" // sidecar|embedded|off
    @Volatile private var subOffsetSeconds: Double = 0.0
    private var lastEmbeddedSub: String = "\u0000"
    private var lastTrackJson: String = ""
    private var lastChapterJson: String = ""
    private var lastProgressSaveMs: Long = 0L
    private var lastSessionUpdateMs: Long = 0L
    private var wasPlayingBeforeBackground: Boolean = false
    private var audioFocusRequest: android.media.AudioFocusRequest? = null
    private var mediaSession: android.media.session.MediaSession? = null

    fun currentTitle(): String = streamTitle
    fun isPlaying(): Boolean =
        mpv?.getPropertyBoolean("pause") == false && !finished
    fun mediaSessionToken(): android.media.session.MediaSession.Token? =
        mediaSession?.sessionToken
    fun videoAspect(): Pair<Int, Int> {
        val w = (mpv?.getPropertyLong("dwidth") ?: 16L).toInt().coerceAtLeast(1)
        val h = (mpv?.getPropertyLong("dheight") ?: 9L).toInt().coerceAtLeast(1)
        return w to h
    }

    private fun identity(): org.json.JSONObject =
        try {
            org.json.JSONObject(streamIdentityJson.ifEmpty { "{}" })
        } catch (_: Exception) {
            org.json.JSONObject()
        }

    private fun memoryKey(): String {
        val id = identity()
        val kind = id.optString("kind")
        val itemId = id.optString("id")
        return if (kind.isNotEmpty() && itemId.isNotEmpty()) {
            "${id.optInt("profile", 0)}:$kind/$itemId"
        } else {
            "local:$streamTitle"
        }
    }

    private fun memoryFile(): File? =
        appContextRef?.let { File(it.filesDir, "playback-memory.json") }

    private fun readMemory(): org.json.JSONObject {
        val file = memoryFile() ?: return org.json.JSONObject()
        return try {
            if (file.exists()) org.json.JSONObject(file.readText())
            else org.json.JSONObject()
        } catch (_: Exception) {
            org.json.JSONObject()
        }
    }

    private fun currentMemory(): org.json.JSONObject =
        readMemory().optJSONObject(memoryKey()) ?: org.json.JSONObject()

    private fun saveMemory(update: (org.json.JSONObject) -> Unit) {
        val file = memoryFile() ?: return
        try {
            val all = readMemory()
            val entry = all.optJSONObject(memoryKey()) ?: org.json.JSONObject()
            update(entry)
            all.put(memoryKey(), entry)
            val tmp = File(file.parentFile, "playback-memory.json.tmp")
            tmp.writeText(all.toString())
            if (!tmp.renameTo(file)) tmp.delete()
        } catch (_: Exception) {
        }
    }

    /** Apply per-series memory before loadfile: language prefs +
     * speed + subtitle offset/mode (aid/sid corrected on loaded). */
    private fun applyMemoryBeforeLoad(player: MPVLib) {
        val memory = currentMemory()
        val audioLang = memory.optString("audioLang")
        if (audioLang.isNotEmpty()) {
            player.setPropertyString("alang", "$audioLang,ara,ar,eng,en")
        }
        val subLang = memory.optString("subLang")
        if (subLang.isNotEmpty()) {
            player.setPropertyString("slang", "$subLang,ara,ar,eng,en")
        }
        val speed = memory.optDouble("speed", 0.0)
        if (speed in 0.25..3.0) {
            player.setPropertyDouble("speed", speed)
            syncSpeedIndex(speed)
        }
        zoomPct = memory.optInt("zoomPct", 100).coerceIn(50, 300)
        scaleXPct = memory.optInt("scaleXPct", 100).coerceIn(50, 200)
        scaleYPct = memory.optInt("scaleYPct", 100).coerceIn(50, 200)
        panXPct = memory.optInt("panXPct", 0).coerceIn(-50, 50)
        panYPct = memory.optInt("panYPct", 0).coerceIn(-50, 50)
        applyVideoTransform(player)
        audioDelaySeconds = memory.optDouble("audioDelay", 0.0).coerceIn(-10.0, 10.0)
        player.setPropertyDouble("audio-delay", audioDelaySeconds)
        publishVideoTransform()
        subOffsetSeconds = memory.optDouble("offset", 0.0).coerceIn(-30.0, 30.0)
        player.setPropertyDouble("sub-delay", subOffsetSeconds)
        subMode = memory.optString("subMode")
        pushChrome()
        Bridge.nativeSubtitleMode(subMode, subOffsetSeconds)
    }

    private data class TrackInfo(
        val id: Long,
        val type: String,
        val lang: String,
        val title: String,
        val selected: Boolean,
        val detail: String,
    )

    private fun readTracks(player: MPVLib): List<TrackInfo> {
        val count = (player.getPropertyLong("track-list/count") ?: 0L).toInt()
        val out = mutableListOf<TrackInfo>()
        for (i in 0 until count.coerceAtMost(64)) {
            val prefix = "track-list/$i"
            val type = player.getPropertyString("$prefix/type") ?: continue
            if (type != "audio" && type != "sub") continue
            val codec = player.getPropertyString("$prefix/codec") ?: ""
            val channels = player.getPropertyLong("$prefix/demux-channel-count") ?: 0L
            val detail = listOf(
                codec,
                if (channels > 0) "${channels}ch" else "",
                if (player.getPropertyBoolean("$prefix/default") == true) "افتراضي" else "",
                if (player.getPropertyBoolean("$prefix/forced") == true) "قسري" else "",
            ).filter { it.isNotEmpty() }.joinToString(" • ")
            out.add(
                TrackInfo(
                    id = player.getPropertyLong("$prefix/id") ?: -1L,
                    type = type,
                    lang = player.getPropertyString("$prefix/lang") ?: "",
                    title = player.getPropertyString("$prefix/title") ?: "",
                    selected = player.getPropertyBoolean("$prefix/selected") == true,
                    detail = detail,
                ),
            )
        }
        return out
    }

    private fun trackLabel(track: TrackInfo): String {
        val langName = when (track.lang.lowercase()) {
            "ara", "ar" -> "العربية"
            "eng", "en" -> "الإنجليزية"
            "jpn", "ja" -> "اليابانية"
            "kor", "ko" -> "الكورية"
            "fra", "fr" -> "الفرنسية"
            "spa", "es" -> "الإسبانية"
            "deu", "ger", "de" -> "الألمانية"
            "hin", "hi" -> "الهندية"
            "tur", "tr" -> "التركية"
            "" -> ""
            else -> track.lang
        }
        return listOf(langName, track.title)
            .filter { it.isNotEmpty() }
            .joinToString(" — ")
            .ifEmpty { "مسار ${track.id}" }
    }

    /** Publish track sheet data + current labels/speed to Rust. */
    private fun publishTracks(player: MPVLib) {
        val tracks = readTracks(player)
        val speed = player.getPropertyDouble("speed") ?: 1.0
        val audio = tracks.firstOrNull { it.type == "audio" && it.selected }
        val sub = tracks.firstOrNull { it.type == "sub" && it.selected }
        val arr = org.json.JSONArray()
        for (track in tracks.filter { it.type == "audio" }) {
            arr.put(
                org.json.JSONObject()
                    .put("id", "audio:${track.id}")
                    .put("kind", "audio")
                    .put("label", trackLabel(track))
                    .put("detail", track.detail)
                    .put("selected", track.selected),
            )
        }
        // Subtitle choices: sidecar (addon SRT), embedded tracks, off.
        arr.put(
            org.json.JSONObject()
                .put("id", "sub:-2")
                .put("kind", "sub")
                .put("label", "ترجمة الإضافة (عربية)")
                .put("detail", "ملف ترجمة خارجي عبر الإضافات")
                .put("selected", subMode == "sidecar"),
        )
        for (track in tracks.filter { it.type == "sub" }) {
            arr.put(
                org.json.JSONObject()
                    .put("id", "sub:${track.id}")
                    .put("kind", "sub")
                    .put("label", trackLabel(track))
                    .put("detail", track.detail)
                    .put("selected", subMode == "embedded" && track.selected),
            )
        }
        arr.put(
            org.json.JSONObject()
                .put("id", "sub:-1")
                .put("kind", "sub")
                .put("label", "بدون ترجمة")
                .put("detail", "")
                .put("selected", subMode == "off"),
        )
        val subtitleLabel = when (subMode) {
            "off" -> "بدون"
            "sidecar" -> "الإضافة"
            "embedded" -> sub?.let { trackLabel(it) } ?: "مضمّنة"
            else -> sub?.let { trackLabel(it) } ?: "تلقائي"
        }
        // Clock time playback ends at current speed (VOD only).
        val duration = player.getPropertyDouble("duration") ?: 0.0
        val position = player.getPropertyDouble("time-pos") ?: 0.0
        val endTime = if (isLive || duration <= 0 || position >= duration) {
            ""
        } else {
            val remaining = (duration - position) / speed.coerceAtLeast(0.25)
            val cal = java.util.Calendar.getInstance()
            cal.add(java.util.Calendar.SECOND, remaining.toInt())
            String.format(
                Locale.US, "ينتهي %02d:%02d",
                cal.get(java.util.Calendar.HOUR_OF_DAY),
                cal.get(java.util.Calendar.MINUTE),
            )
        }
        val json = org.json.JSONObject()
            .put("speed", speed)
            .put("aspect_label", aspectLabel)
            .put("sleep_label", sleepLabel)
            .put("end_time", endTime)
            .put("audio_label", audio?.let { trackLabel(it) } ?: "")
            .put("subtitle_label", subtitleLabel)
            .put("tracks", arr)
            .toString()
        if (json != lastTrackJson) {
            lastTrackJson = json
            Bridge.nativeTrackList(json)
        }
    }

    private fun publishChapters(player: MPVLib) {
        val duration = player.getPropertyDouble("duration") ?: 0.0
        val count = (player.getPropertyLong("chapter-list/count") ?: 0L).toInt()
        val arr = org.json.JSONArray()
        if (duration > 0) {
            for (i in 0 until count.coerceAtMost(128)) {
                val time = player.getPropertyDouble("chapter-list/$i/time") ?: continue
                val title = player.getPropertyString("chapter-list/$i/title")
                    ?: "فصل ${i + 1}"
                arr.put(
                    org.json.JSONObject()
                        .put("label", fmtTime(time))
                        .put("title", title)
                        .put("fraction", (time / duration).coerceIn(0.0, 1.0)),
                )
            }
        }
        val json = arr.toString()
        if (json != lastChapterJson) {
            lastChapterJson = json
            Bridge.nativeChapterList(json)
        }
    }

    /** Correct aid/sid from memory once tracks are known. */
    private fun applyMemoryAfterLoad(player: MPVLib) {
        val memory = currentMemory()
        val tracks = readTracks(player)
        val audioLang = memory.optString("audioLang")
        val audioTitle = memory.optString("audioTitle")
        if (audioLang.isNotEmpty() || audioTitle.isNotEmpty()) {
            val match = tracks.firstOrNull {
                it.type == "audio" &&
                    ((audioTitle.isNotEmpty() && it.title == audioTitle) ||
                        (audioLang.isNotEmpty() && it.lang.equals(audioLang, true)))
            }
            if (match != null) player.setPropertyString("aid", match.id.toString())
        }
        when (subMode) {
            "off" -> player.setPropertyString("sid", "no")
            "embedded" -> {
                val subLang = memory.optString("subLang")
                val subTitle = memory.optString("subTitle")
                val match = tracks.firstOrNull {
                    it.type == "sub" &&
                        ((subTitle.isNotEmpty() && it.title == subTitle) ||
                            (subLang.isNotEmpty() && it.lang.equals(subLang, true)))
                } ?: tracks.firstOrNull { it.type == "sub" }
                if (match != null) player.setPropertyString("sid", match.id.toString())
            }
        }
        player.setPropertyDouble("sub-delay", subOffsetSeconds)
        publishTracks(player)
        publishChapters(player)
    }

    fun selectTrack(id: String) {
        val player = mpv ?: return
        val parts = id.split(":", limit = 2)
        if (parts.size != 2) return
        val trackId = parts[1].toLongOrNull() ?: return
        when (parts[0]) {
            "audio" -> {
                player.setPropertyString("aid", trackId.toString())
                val track = readTracks(player)
                    .firstOrNull { it.type == "audio" && it.id == trackId }
                saveMemory {
                    it.put("audioLang", track?.lang ?: "")
                    it.put("audioTitle", track?.title ?: "")
                }
                Bridge.nativeStatus("الصوت: ${track?.let { t -> trackLabel(t) } ?: trackId}")
            }
            "sub" -> {
                when (trackId) {
                    -1L -> {
                        subMode = "off"
                        player.setPropertyString("sid", "no")
                        Bridge.nativeStatus("الترجمة: بدون")
                    }
                    -2L -> {
                        subMode = "sidecar"
                        Bridge.nativeStatus("الترجمة: من الإضافة")
                    }
                    else -> {
                        subMode = "embedded"
                        player.setPropertyString("sid", trackId.toString())
                        val track = readTracks(player)
                            .firstOrNull { it.type == "sub" && it.id == trackId }
                        saveMemory {
                            it.put("subLang", track?.lang ?: "")
                            it.put("subTitle", track?.title ?: "")
                        }
                        Bridge.nativeStatus(
                            "الترجمة المضمّنة: ${track?.let { t -> trackLabel(t) } ?: trackId}",
                        )
                    }
                }
                saveMemory { it.put("subMode", subMode) }
                Bridge.nativeSubtitleMode(subMode, subOffsetSeconds)
            }
        }
        publishTracks(player)
    }

    private fun syncSpeedIndex(speed: Double) {
        val speeds = listOf(0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0)
        speedIndex = speeds.indices.minByOrNull {
            kotlin.math.abs(speeds[it] - speed)
        } ?: 2
    }

    fun setSpeed(speed: Double) {
        val clamped = speed.coerceIn(0.25, 3.0)
        mpv?.setPropertyDouble("speed", clamped)
        syncSpeedIndex(clamped)
        saveMemory { it.put("speed", clamped) }
        Bridge.nativeStatus("السرعة ${clamped}×")
        mpv?.let { publishTracks(it) }
        updateMediaSession(force = true)
    }

    fun adjustSubtitleOffset(delta: Double) {
        subOffsetSeconds = (subOffsetSeconds + delta).coerceIn(-30.0, 30.0)
        mpv?.setPropertyDouble("sub-delay", subOffsetSeconds)
        saveMemory { it.put("offset", subOffsetSeconds) }
        Bridge.nativeSubtitleMode(subMode, subOffsetSeconds)
        Bridge.nativeStatus(
            "إزاحة الترجمة ${String.format(Locale.US, "%+.1f", subOffsetSeconds)}ث",
        )
    }

    fun setPipMode(on: Boolean) {
        pipMode = on
        pushChrome()
    }

    private fun pushChrome() {
        Bridge.nativePlayerChrome(streamMode, pipMode, finished)
    }

    fun replay() {
        val player = mpv ?: return
        finished = false
        pushChrome()
        player.command(arrayOf("seek", "0", "absolute+exact"))
        player.setPropertyBoolean("pause", false)
        wantPlaying = true
        appContextRef?.let { PlaybackService.start(it, streamTitle) }
    }

    /** Background (not PiP): pause + persist; resume on return if
     * it was playing. PiP keeps playing. */
    fun pauseForBackground() {
        val player = mpv ?: return
        wasPlayingBeforeBackground = isPlaying()
        if (wasPlayingBeforeBackground) {
            player.setPropertyBoolean("pause", true)
        }
        saveLocalProgress(finishedOverride = null)
        updateMediaSession(force = true)
    }

    fun resumeFromBackground() {
        if (wasPlayingBeforeBackground && !finished) {
            mpv?.setPropertyBoolean("pause", false)
        }
        wasPlayingBeforeBackground = false
    }

    /** Local progress shared-file back to :player (no Nuvio write). */
    fun saveLocalProgress(finishedOverride: Boolean?) {
        val context = appContextRef ?: return
        val player = mpv ?: return
        val position = player.getPropertyDouble("time-pos") ?: 0.0
        val duration = player.getPropertyDouble("duration") ?: 0.0
        if (duration <= 0 || position < 0) return
        val id = identity()
        val key = id.optString("key")
        if (key.isEmpty()) return
        val isFinished = finishedOverride
            ?: (duration > 0 && position / duration >= 0.97)
        try {
            val file = File(context.filesDir, "local-progress.json")
            val existing = try {
                if (file.exists()) org.json.JSONArray(file.readText())
                else org.json.JSONArray()
            } catch (_: Exception) {
                org.json.JSONArray()
            }
            val out = org.json.JSONArray()
            for (i in 0 until existing.length()) {
                val record = existing.optJSONObject(i) ?: continue
                if (record.optString("key") != key ||
                    record.optInt("profile", -1) != id.optInt("profile", 0)
                ) {
                    out.put(record)
                }
            }
            val season = id.optInt("season", 0)
            val episode = id.optInt("episode", 0)
            out.put(
                org.json.JSONObject()
                    .put("profile", id.optInt("profile", 0))
                    .put("key", key)
                    .put("kind", id.optString("kind"))
                    .put("id", id.optString("episode_id").ifEmpty { id.optString("id") })
                    .put("name", id.optString("name").ifEmpty { streamTitle })
                    .put("poster", id.optString("poster").ifEmpty { null })
                    .put("background", id.optString("background").ifEmpty { null })
                    .put("position_ms", (position * 1000).toLong())
                    .put("duration_ms", (duration * 1000).toLong())
                    .put("updated", System.currentTimeMillis() / 1000)
                    .put("finished", isFinished)
                    .put(
                        "episode_label",
                        if (season > 0 && episode > 0) {
                            "الموسم $season الحلقة $episode"
                        } else {
                            ""
                        },
                    ),
            )
            val tmp = File(context.filesDir, "local-progress.json.tmp")
            tmp.writeText(out.toString())
            if (!tmp.renameTo(file)) tmp.delete()
        } catch (_: Exception) {
        }
    }

    // ---- Audio focus + MediaSession (platform, minSdk 35) ----

    private fun requestAudioFocus() {
        val context = appContextRef ?: return
        val manager = context.getSystemService(android.media.AudioManager::class.java)
            ?: return
        if (audioFocusRequest == null) {
            val attributes = android.media.AudioAttributes.Builder()
                .setUsage(android.media.AudioAttributes.USAGE_MEDIA)
                .setContentType(android.media.AudioAttributes.CONTENT_TYPE_MOVIE)
                .build()
            audioFocusRequest = android.media.AudioFocusRequest.Builder(
                android.media.AudioManager.AUDIOFOCUS_GAIN,
            )
                .setAudioAttributes(attributes)
                .setOnAudioFocusChangeListener({ change ->
                    when (change) {
                        android.media.AudioManager.AUDIOFOCUS_LOSS,
                        android.media.AudioManager.AUDIOFOCUS_LOSS_TRANSIENT,
                        -> {
                            wasPlayingBeforeBackground = isPlaying()
                            mpv?.setPropertyBoolean("pause", true)
                            updateMediaSession(force = true)
                        }
                        android.media.AudioManager.AUDIOFOCUS_GAIN -> {
                            if (wasPlayingBeforeBackground && !finished) {
                                mpv?.setPropertyBoolean("pause", false)
                            }
                            wasPlayingBeforeBackground = false
                            updateMediaSession(force = true)
                        }
                    }
                }, handler)
                .build()
        }
        manager.requestAudioFocus(audioFocusRequest!!)
    }

    private fun abandonAudioFocus() {
        val context = appContextRef ?: return
        val manager = context.getSystemService(android.media.AudioManager::class.java)
        audioFocusRequest?.let { manager?.abandonAudioFocusRequest(it) }
    }

    private fun ensureMediaSession() {
        val context = appContextRef ?: return
        if (mediaSession != null) return
        mediaSession = android.media.session.MediaSession(context, "EMBER").apply {
            setCallback(
                object : android.media.session.MediaSession.Callback() {
                    override fun onPlay() {
                        finished = false
                        pushChrome()
                        mpv?.setPropertyBoolean("pause", false)
                        wantPlaying = true
                        updateMediaSession(force = true)
                    }
                    override fun onPause() {
                        mpv?.setPropertyBoolean("pause", true)
                        wantPlaying = false
                        saveLocalProgress(finishedOverride = null)
                        updateMediaSession(force = true)
                    }
                    override fun onSeekTo(pos: Long) {
                        mpv?.command(
                            arrayOf(
                                "seek",
                                String.format(Locale.US, "%.3f", pos / 1000.0),
                                "absolute+exact",
                            ),
                        )
                    }
                    override fun onStop() {
                        pauseForBackground()
                    }
                },
                handler,
            )
            isActive = true
        }
    }

    private fun updateMediaSession(force: Boolean = false) {
        val now = System.currentTimeMillis()
        if (!force && now - lastSessionUpdateMs < 1000) return
        lastSessionUpdateMs = now
        ensureMediaSession()
        val session = mediaSession ?: return
        val player = mpv ?: return
        val positionMs = ((player.getPropertyDouble("time-pos") ?: 0.0) * 1000).toLong()
        val durationMs = ((player.getPropertyDouble("duration") ?: 0.0) * 1000).toLong()
        val speed = (player.getPropertyDouble("speed") ?: 1.0).toFloat()
        session.setMetadata(
            android.media.MediaMetadata.Builder()
                .putString(android.media.MediaMetadata.METADATA_KEY_TITLE, streamTitle)
                .putLong(android.media.MediaMetadata.METADATA_KEY_DURATION, durationMs)
                .build(),
        )
        session.setPlaybackState(
            android.media.session.PlaybackState.Builder()
                .setState(
                    if (isPlaying()) {
                        android.media.session.PlaybackState.STATE_PLAYING
                    } else {
                        android.media.session.PlaybackState.STATE_PAUSED
                    },
                    positionMs,
                    speed,
                )
                .setActions(
                    android.media.session.PlaybackState.ACTION_PLAY or
                        android.media.session.PlaybackState.ACTION_PAUSE or
                        android.media.session.PlaybackState.ACTION_SEEK_TO or
                        android.media.session.PlaybackState.ACTION_STOP,
                )
                .build(),
        )
    }

    private fun onFileLoaded() {
        finished = false
        pushChrome()
        val player = mpv ?: return
        startLiveRecording(player)
        // A load that stayed up a minute earns a fresh reconnect
        // budget; an immediate reload loop does not.
        if (System.currentTimeMillis() - lastRecoverMs > 60_000) {
            retriesLeft = 3
            reconnectsDone = 0
        }
        applyMemoryAfterLoad(player)
        requestAudioFocus()
        ensureMediaSession()
        updateMediaSession(force = true)
        if (streamMode) {
            appContextRef?.let { PlaybackService.start(it, streamTitle) }
        }
    }

    private fun onPlaybackFinished() {
        finished = true
        wantPlaying = false
        pushChrome()
        saveLocalProgress(finishedOverride = true)
        updateMediaSession(force = true)
        appContextRef?.let { PlaybackService.stop(it) }
        Bridge.nativeStatus("انتهى التشغيل — حُفظ تقدمك محليًا")
    }

    fun shutdown() {
        stopLiveRecording()
        liveRecordPath = ""
        saveLocalProgress(finishedOverride = null)
        appContextRef?.let { PlaybackService.stop(it) }
        abandonAudioFocus()
        mediaSession?.isActive = false
        mediaSession?.release()
        mediaSession = null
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
                handler.post { onFileLoaded() }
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
        // mpv_end_file_reason: EOF=0, STOP=2, QUIT=3, ERROR=4.
        if (reason == 0 && isLive && streamMode) {
            Breadcrumbs.mark("mpv-live-eof-recover")
            handler.post { recover("انقطع البث") }
        } else if (reason == 0) {
            handler.post { onPlaybackFinished() }
        } else if (reason == MPVLib.MpvEndFileReason.MPV_END_FILE_REASON_ERROR) {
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
        if (position > 0 && !isLive) resumePositionSeconds = position
        val buffering = player.getPropertyBoolean("paused-for-cache") == true
        val cachePct = player.getPropertyLong("cache-buffering-state") ?: -1
        if (buffering) {
            Bridge.nativeStatus(
                if (cachePct >= 0) "جارٍ التحميل… $cachePct%" else "جارٍ التحميل…",
            )
        }
        // Freeze guard (policy.rs FreezePolicy): playing and
        // position stuck 12s -> reconnect with backoff. Live
        // streams often report duration 0, so duration does not
        // gate this; paused-for-cache beyond 20s also reconnects
        // instead of buffering forever.
        val now = System.currentTimeMillis()
        if (buffering && streamMode) {
            if (bufferingSinceMs == 0L) bufferingSinceMs = now
            if (now - bufferingSinceMs > 20_000) {
                bufferingSinceMs = 0L
                recover("توقف التحميل المؤقت")
            }
        } else {
            bufferingSinceMs = 0L
        }
        if (playing && !buffering && streamMode) {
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
        // Embedded subtitle text for Slint rendering.
        val embedded = player.getPropertyString("sub-text") ?: ""
        if (embedded != lastEmbeddedSub) {
            lastEmbeddedSub = embedded
            Bridge.nativeEmbeddedSubtitle(embedded)
        }
        publishTracks(player)
        publishChapters(player)
        updateMediaSession()
        if (now - lastProgressSaveMs > 5000 && duration > 0 && position > 1) {
            lastProgressSaveMs = now
            saveLocalProgress(finishedOverride = null)
        }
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
