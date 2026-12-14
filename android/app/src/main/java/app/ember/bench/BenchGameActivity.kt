package app.ember.bench

import android.app.PictureInPictureParams
import android.app.RemoteAction
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.drawable.Icon
import android.util.Rational
import android.graphics.PixelFormat
import android.net.Uri
import android.os.Bundle
import android.provider.OpenableColumns
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.FrameLayout
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.FileProvider
import com.google.androidgamesdk.GameActivity
import java.io.File
import java.nio.ByteBuffer
import java.nio.charset.CharacterCodingException
import java.nio.charset.Charset
import java.nio.charset.CodingErrorAction

/**
 * Phase 0a shell.
 *
 * Transparency architecture (the Phase 0a gate):
 *  - GameActivity renders Slint into its own SurfaceView, which lives in
 *    the normal view hierarchy (unlike NativeActivity's window surface).
 *  - We insert a dedicated video SurfaceView *below* it and configure
 *    the Slint surface as translucent + z-order-on-top, so SurfaceFlinger
 *    composites Slint's alpha over the video plane. Slint's Window
 *    background is transparent; panels paint translucent charcoal.
 *  - libmpv drives the video surface directly (mediacodec_embed);
 *    no frame ever passes through this process.
 */
open class BenchGameActivity : GameActivity() {

    /** Bench pins the screen on; the player shell does not. */
    protected open val keepScreenOn: Boolean = true

    /** Player shell has no playback in Phase 1: skip video surface +
     * libmpv init/polling entirely (bench keeps the proven path). */
    protected open val useVideoSurface: Boolean = true

    private lateinit var videoSurface: SurfaceView

    private val pickVideoLauncher =
        registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
            if (uri != null) openVideo(uri)
        }

    private val notificationLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { }

    fun requestNotificationPermission() {
        if (android.os.Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) !=
                android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            notificationLauncher.launch(android.Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    private val pickSubtitleLauncher =
        registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
            if (uri != null) openSubtitle(uri)
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        Breadcrumbs.mark("game-oncreate-start")
        // The Rust cdylib is already loaded by BenchActivity (the
        // loader activity) on a background thread; GameActivity's own
        // loadLibrary call inside super.onCreate is then a no-op and
        // can never block this main thread for seconds (the v3 ANR:
        // System.loadLibrary on the main thread hung past the ANR
        // timeout and took the diagnostics screen down with it).
        window.setFormat(PixelFormat.TRANSLUCENT)
        if (keepScreenOn) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
        Breadcrumbs.mark("before-super-oncreate")
        super.onCreate(savedInstanceState)
        Breadcrumbs.mark("gameactivity-oncreate-done")
        Bridge.attach(this)
        Breadcrumbs.mark("bridge-attached")
        if (useVideoSurface) installVideoSurfaceBelowSlint()
        Breadcrumbs.mark("video-surface-installed")
        Breadcrumbs.mark("bench-oncreate-done")
        handleStreamIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleStreamIntent(intent)
    }

    private fun handleStreamIntent(intent: Intent) {
        val url = intent.getStringExtra("stream_url") ?: return
        fun parseHeaders(json: String?): Map<String, String> {
            if (json.isNullOrEmpty()) return emptyMap()
            return try {
                val obj = org.json.JSONObject(json)
                obj.keys().asSequence().associateWith { obj.optString(it) }
            } catch (e: Exception) { emptyMap() }
        }
        val fallbacks = try {
            val arr = org.json.JSONArray(intent.getStringExtra("fallbacks_json") ?: "[]")
            (0 until arr.length()).mapNotNull { i ->
                val o = arr.optJSONObject(i) ?: return@mapNotNull null
                val u = o.optString("url")
                if (u.isEmpty()) null
                else u to parseHeaders(o.optJSONObject("headers")?.toString())
            }
        } catch (e: Exception) { emptyList() }
        PlayerController.loadUrl(
            this, url,
            intent.getStringExtra("stream_title") ?: "EMBER",
            intent.getStringExtra("subtitle_url") ?: "",
            parseHeaders(intent.getStringExtra("headers_json")),
            fallbacks,
            intent.getDoubleExtra("start_secs", 0.0),
            intent.getStringExtra("identity_json") ?: "",
            intent.getStringExtra("record_path") ?: "",
        )
    }

    // PiP remote actions (play/pause, ±10s) via broadcast.
    private val pipReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                ACTION_PIP_TOGGLE -> PlayerController.togglePlay()
                ACTION_PIP_BACK -> PlayerController.seekBy(-10.0)
                ACTION_PIP_FORWARD -> PlayerController.seekBy(10.0)
            }
        }
    }
    private var pipReceiverRegistered = false

    private fun pipParams(): PictureInPictureParams {
        val (w, h) = PlayerController.videoAspect()
        // Android requires aspect within [0.418, 2.39].
        val ratio = (w.toFloat() / h.toFloat()).coerceIn(0.42f, 2.39f)
        val aspect = Rational((ratio * 1000).toInt(), 1000)
        fun action(actionName: String, title: String, iconRes: Int, code: Int): RemoteAction {
            val pending = android.app.PendingIntent.getBroadcast(
                this,
                code,
                Intent(actionName).setPackage(packageName),
                android.app.PendingIntent.FLAG_UPDATE_CURRENT or
                    android.app.PendingIntent.FLAG_IMMUTABLE,
            )
            return RemoteAction(
                Icon.createWithResource(this, iconRes),
                title,
                title,
                pending,
            )
        }
        return PictureInPictureParams.Builder()
            .setAspectRatio(aspect)
            .setAutoEnterEnabled(useVideoSurface)
            .setActions(
                listOf(
                    action(ACTION_PIP_BACK, "إرجاع 10 ثوانٍ", android.R.drawable.ic_media_rew, 1),
                    action(
                        ACTION_PIP_TOGGLE,
                        if (PlayerController.isPlaying()) "إيقاف مؤقت" else "تشغيل",
                        if (PlayerController.isPlaying()) {
                            android.R.drawable.ic_media_pause
                        } else {
                            android.R.drawable.ic_media_play
                        },
                        2,
                    ),
                    action(ACTION_PIP_FORWARD, "تقديم 10 ثوانٍ", android.R.drawable.ic_media_ff, 3),
                ),
            )
            .build()
    }

    fun enterPipMode() {
        if (!useVideoSurface) return
        try {
            setPictureInPictureParams(pipParams())
            enterPictureInPictureMode(pipParams())
        } catch (e: Exception) {
            Breadcrumbs.mark("pip-enter-failed ${e.javaClass.simpleName}")
            Bridge.nativeStatus("صورة داخل صورة غير متاحة الآن")
        }
    }

    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        // Auto-enter PiP when leaving during playback (params also
        // carry setAutoEnterEnabled; this covers older paths).
        if (useVideoSurface && PlayerController.isPlaying() &&
            !isInPictureInPictureMode
        ) {
            enterPipMode()
        }
    }

    override fun onPictureInPictureModeChanged(
        isInPictureInPictureMode: Boolean,
        newConfig: android.content.res.Configuration,
    ) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        PlayerController.setPipMode(isInPictureInPictureMode)
        if (isInPictureInPictureMode) {
            try {
                setPictureInPictureParams(pipParams())
            } catch (_: Exception) {
            }
        }
    }

    override fun onStart() {
        Breadcrumbs.mark("bench-onstart")
        super.onStart()
        if (useVideoSurface) {
            PlayerController.resumeFromBackground()
            if (!pipReceiverRegistered) {
                registerReceiver(
                    pipReceiver,
                    IntentFilter().apply {
                        addAction(ACTION_PIP_TOGGLE)
                        addAction(ACTION_PIP_BACK)
                        addAction(ACTION_PIP_FORWARD)
                    },
                    Context.RECEIVER_NOT_EXPORTED,
                )
                pipReceiverRegistered = true
            }
            try {
                setPictureInPictureParams(pipParams())
            } catch (_: Exception) {
            }
        }
    }

    override fun onStop() {
        // Pause on background except PiP (playback continues there,
        // backed by the mediaPlayback foreground service).
        if (useVideoSurface && !isInPictureInPictureMode) {
            PlayerController.pauseForBackground()
        }
        super.onStop()
    }

    companion object {
        private const val ACTION_PIP_TOGGLE = "app.ember.bench.action.PIP_TOGGLE"
        private const val ACTION_PIP_BACK = "app.ember.bench.action.PIP_BACK"
        private const val ACTION_PIP_FORWARD = "app.ember.bench.action.PIP_FORWARD"
    }

    override fun onResume() {
        Breadcrumbs.mark("bench-onresume")
        super.onResume()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        Breadcrumbs.mark("bench-focus-$hasFocus")
        super.onWindowFocusChanged(hasFocus)
    }

    @Suppress("DEPRECATION")
    override fun onBackPressed() {
        // Native text-entry sheet open: back cancels entry instead of
        // leaving the screen / closing the app.
        if (TextEntryOverlay.dismissAsCancel()) return
        super.onBackPressed()
    }

    override fun onDestroy() {
        TextEntryOverlay.dismissSilently()
        if (pipReceiverRegistered) {
            try {
                unregisterReceiver(pipReceiver)
            } catch (_: Exception) {
            }
            pipReceiverRegistered = false
        }
        if (useVideoSurface) PlayerController.shutdown()
        Bridge.detach(this)
        super.onDestroy()
    }

    /**
     * Find GameActivity's rendering SurfaceView, put a video SurfaceView
     * underneath it in the same parent, and make the Slint surface
     * translucent and on top.
     */
    private fun installVideoSurfaceBelowSlint() {
        Breadcrumbs.mark("install-surface-start")
        val content = findViewById<ViewGroup>(android.R.id.content)
        val slintSurface = findSurfaceView(content)
            ?: error("GameActivity SurfaceView not found in view hierarchy")
        Breadcrumbs.mark("slint-surface-found")
        val parent = slintSurface.parent as? ViewGroup
            ?: error("GameActivity SurfaceView has no parent")

        videoSurface = SurfaceView(this).apply {
            isClickable = false
            isFocusable = false
            holder.addCallback(object : SurfaceHolder.Callback {
                override fun surfaceCreated(holder: SurfaceHolder) {
                    PlayerController.onSurfaceCreated(this@BenchGameActivity, holder.surface)
                }

                override fun surfaceChanged(
                    holder: SurfaceHolder,
                    format: Int,
                    width: Int,
                    height: Int,
                ) {
                    PlayerController.onSurfaceSizeChanged(width, height)
                }

                override fun surfaceDestroyed(holder: SurfaceHolder) {
                    PlayerController.onSurfaceDestroyed()
                }
            })
        }
        val index = parent.indexOfChild(slintSurface)
        parent.addView(
            videoSurface,
            index,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            ),
        )

        Breadcrumbs.mark("video-surface-added")
        // Slint surface: alpha-blended above the video plane.
        slintSurface.holder.setFormat(PixelFormat.TRANSLUCENT)
        slintSurface.setZOrderOnTop(true)
        slintSurface.setZOrderMediaOverlay(true)
        Breadcrumbs.mark("slint-surface-zorder-done")
    }

    private fun findSurfaceView(root: View): SurfaceView? {
        if (root is SurfaceView) return root
        if (root is ViewGroup) {
            for (i in 0 until root.childCount) {
                findSurfaceView(root.getChildAt(i))?.let { return it }
            }
        }
        return null
    }

    // ---- SAF pickers (called from Rust via Bridge) ----

    fun pickVideo() {
        pickVideoLauncher.launch(arrayOf("video/*", "application/octet-stream"))
    }

    fun pickSubtitle() {
        pickSubtitleLauncher.launch(arrayOf("*/*"))
    }

    private fun openVideo(uri: Uri) {
        // Provider IO off the main thread; failures surface as status,
        // never as an uncaught crash in the native process.
        Thread {
            try {
                val name = displayName(uri)
                val pfd = contentResolver.openFileDescriptor(uri, "r")
                if (pfd == null) {
                    Bridge.nativeStatus("تعذر فتح الملف: $name")
                    return@Thread
                }
                PlayerController.loadVideo(this, pfd, name)
            } catch (e: Exception) {
                Bridge.nativeStatus("تعذر فتح الملف: ${e.message}")
            }
        }.start()
    }

    private fun openSubtitle(uri: Uri) {
        val name = displayName(uri)
        Thread {
            try {
                val bytes = contentResolver.openInputStream(uri)?.readBytes()
                    ?: throw IllegalStateException("empty stream")
                Bridge.nativeSubtitleText(decodeSubtitle(bytes), name)
            } catch (e: Exception) {
                Bridge.nativeStatus("تعذر قراءة الترجمة: ${e.message}")
            }
        }.start()
    }

    /** UTF-8 first (strict), Windows-1256 fallback for legacy Arabic SRT. */
    private fun decodeSubtitle(bytes: ByteArray): String {
        val utf8 = Charset.forName("UTF-8").newDecoder()
            .onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT)
        return try {
            utf8.decode(ByteBuffer.wrap(bytes)).toString()
        } catch (e: CharacterCodingException) {
            String(bytes, Charset.forName("windows-1256"))
        }
    }

    private fun displayName(uri: Uri): String {
        contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val idx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (idx >= 0) return cursor.getString(idx) ?: "video"
                }
            }
        return uri.lastPathSegment ?: "video"
    }

    // ---- Watchdog log export via share sheet ----

    fun shareWatchdogLog() {
        // Diagnostics bundle: crash + panic + breadcrumbs + watchdog.
        val files = listOf(
            "crash.txt", "last-panic.txt", "stage.txt",
            "watchdog.csv", "watchdog.json", "mpv-log.txt",
        )
            .map { File(filesDir, it) }
            .filter { it.exists() && it.length() > 0 }
        if (files.isEmpty()) {
            Bridge.nativeStatus("لا يوجد سجل بعد — انتظر أول عينة مراقب")
            return
        }
        val uris = ArrayList(
            files.map {
                FileProvider.getUriForFile(this, "app.ember.player.fileprovider", it)
            },
        )
        val intent = Intent(Intent.ACTION_SEND_MULTIPLE).apply {
            type = "text/plain"
            putParcelableArrayListExtra(Intent.EXTRA_STREAM, uris)
            clipData = android.content.ClipData.newUri(
                contentResolver, "EMBER diagnostics", uris.first(),
            ).apply {
                uris.drop(1).forEach { addItem(android.content.ClipData.Item(it)) }
            }
            putExtra(Intent.EXTRA_SUBJECT, "EMBER diagnostics")
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        startActivity(Intent.createChooser(intent, "تصدير سجل المراقب"))
    }
}
