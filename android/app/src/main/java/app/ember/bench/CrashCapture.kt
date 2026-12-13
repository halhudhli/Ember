package app.ember.bench

import android.app.Activity
import android.app.Application
import android.content.Context
import android.content.Intent
import android.content.ClipData
import android.content.ClipboardManager
import android.graphics.Color
import android.os.Bundle
import android.os.Process
import android.view.Gravity
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import java.io.File
import java.io.FileOutputStream
import java.io.PrintWriter
import java.io.StringWriter
import kotlin.system.exitProcess

/**
 * Phase 0a crash capture: a silent return to the home screen tells us
 * nothing, so every failure path leaves evidence on screen.
 *
 *  - Java/Kotlin uncaught exceptions: written to files/crash.txt and
 *    shown immediately in [CrashActivity].
 *  - Native crashes / Rust panics: [Breadcrumbs] records the last stage
 *    reached; on the next launch CrashActivity shows crash.txt,
 *    last-panic.txt, the breadcrumb trail and ApplicationExitInfo
 *    before starting GameActivity.
 *
 * The diagnostics screen itself must never ANR (it did on 2026-12-13:
 * the ANR trace was read and laid out synchronously on the main
 * thread). CrashActivity therefore renders instantly with a
 * placeholder and loads the report on a background thread.
 */
object Breadcrumbs {
    @Volatile
    private var file: File? = null

    /** Stores the path only; no IO. Safe on the main thread. */
    fun init(context: Context) {
        file = File(context.filesDir, "stage.txt")
    }

    /**
     * Append one stage and fsync before returning, so the last stage
     * survives a native crash / ANR kill that follows immediately.
     * Stage marks are tiny; this is the one deliberate main-thread IO.
     */
    @Synchronized
    fun mark(stage: String) {
        try {
            val target = file ?: return
            // Rotate: keep only the tail so stage.txt stays bounded
            // across processes and launches.
            if (target.length() > 256 * 1024) {
                val tail = target.readBytes()
                    .takeLast(64 * 1024)
                target.writeBytes(tail.toByteArray())
            }
            FileOutputStream(target, true).use { out ->
                out.write("${System.currentTimeMillis()} $stage\n".toByteArray())
                out.flush()
                out.fd.sync()
            }
        } catch (_: Exception) {
            // Diagnostics must never crash the app.
        }
    }

    fun trail(context: Context): String =
        try {
            val bytes = File(context.filesDir, "stage.txt").readBytes()
            String(bytes.takeLast(64 * 1024).toByteArray(), Charsets.UTF_8)
        } catch (_: Exception) {
            "(no breadcrumbs)"
        }
}

class EmberApplication : Application() {
    override fun onCreate() {
        super.onCreate()
        // No file IO / exit-info calls here: Application.onCreate runs
        // on the main thread before any UI exists.
        Breadcrumbs.init(this)
        Bridge.init(this)
        // BenchActivity/BenchGameActivity run in ":bench"; label the
        // process so the trail separates diagnostics from bench, and
        // do not install the crash-screen handler there (a bench
        // crash must leave the diagnostics process untouched; the
        // report is read on next launch).
        val process = getProcessName()
        val isNative = process.endsWith(":bench") || process.endsWith(":player")
        val label = when {
            process.endsWith(":bench") -> "bench-app-start"
            process.endsWith(":player") -> "player-app-start"
            else -> "app-start"
        }
        Thread { Breadcrumbs.mark(label) }.start()
        // CA bundle for mpv HTTPS, built in background at app start
        // so first playback never waits on it (Claude diagnosis).
        PlayerController.prebuildCaBundle(this)
        // Handler in ALL processes: a Kotlin crash in :player/:bench
        // must leave crash.txt and route to diagnostics, not loop.
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, error ->
            try {
                val sw = StringWriter()
                error.printStackTrace(PrintWriter(sw))
                val report = buildString {
                    appendLine("EMBER crash")
                    appendLine("thread: ${thread.name}")
                    appendLine()
                    appendLine(sw.toString())
                    appendLine("breadcrumbs:")
                    appendLine(Breadcrumbs.trail(this@EmberApplication))
                }
                File(filesDir, "crash.txt").writeText(report)
                startActivity(
                    Intent(this, CrashActivity::class.java).apply {
                        addFlags(
                            Intent.FLAG_ACTIVITY_NEW_TASK or
                                Intent.FLAG_ACTIVITY_CLEAR_TASK,
                        )
                    },
                )
            } catch (_: Exception) {
                previous?.uncaughtException(thread, error)
            } finally {
                Process.killProcess(Process.myPid())
                exitProcess(1)
            }
        }
    }
}

/** Plain platform activity: must work even if AppCompat/GameActivity is the problem. */
class CrashActivity : Activity() {

    @Volatile
    private var report: String = "جارٍ تحميل التقرير…"
    private var previousHandler: Thread.UncaughtExceptionHandler? = null

    override fun onDestroy() {
        Thread.setDefaultUncaughtExceptionHandler(previousHandler)
        super.onDestroy()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Never loop through the crash handler from the crash screen;
        // restored in onDestroy so capture is not permanently disarmed.
        previousHandler = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler(null)
        Breadcrumbs.mark("crash-activity-oncreate")

        val text = TextView(this).apply {
            this.text = report
            setTextColor(Color.WHITE)
            textSize = 13f
            setPadding(32, 32, 32, 32)
            setTextIsSelectable(true)
        }
        fun launch(target: Class<*>, mark: String) {
            // Only a launcher-routed report is consumed; opening
            // diagnostics voluntarily from Settings must not delete
            // evidence. Acknowledge exit-reason routing either way.
            if (intent.getBooleanExtra("from_launcher", false)) {
                File(filesDir, "crash.txt").delete()
                File(filesDir, "last-panic.txt").delete()
                File(filesDir, "stage.txt").delete()
            }
            getSharedPreferences("ember-diag", MODE_PRIVATE).edit()
                .putLong("ack_exit_ts", System.currentTimeMillis())
                .apply()
            Breadcrumbs.init(this@CrashActivity)
            Breadcrumbs.mark(mark)
            startActivity(
                Intent(this@CrashActivity, target).addFlags(
                    Intent.FLAG_ACTIVITY_CLEAR_TOP or
                        Intent.FLAG_ACTIVITY_SINGLE_TOP,
                ),
            )
            finish()
        }
        val run = Button(this).apply {
            this.text = "تشغيل EMBER"
            setOnClickListener { launch(PlayerLoaderActivity::class.java, "run-player-tapped") }
        }
        val runBench = Button(this).apply {
            this.text = "تشغيل الاختبار (Bench)"
            setOnClickListener { launch(BenchActivity::class.java, "run-test-tapped") }
        }
        val copy = Button(this).apply {
            this.text = "نسخ التقرير"
            setOnClickListener {
                val cm = getSystemService(ClipboardManager::class.java)
                cm?.setPrimaryClip(ClipData.newPlainText("ember-crash", report))
            }
        }
        val share = Button(this).apply {
            this.text = "مشاركة التقرير"
            setOnClickListener {
                startActivity(
                    Intent.createChooser(
                        Intent(Intent.ACTION_SEND).apply {
                            type = "text/plain"
                            putExtra(Intent.EXTRA_SUBJECT, "EMBER crash report")
                            putExtra(Intent.EXTRA_TEXT, report)
                        },
                        "مشاركة التقرير",
                    ),
                )
            }
        }
        val clear = Button(this).apply {
            this.text = "مسح التقرير"
            setOnClickListener {
                Thread {
                    File(filesDir, "crash.txt").delete()
                    File(filesDir, "last-panic.txt").delete()
                    File(filesDir, "stage.txt").delete()
                    runOnUiThread { recreate() }
                }.start()
            }
        }
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.rgb(24, 8, 8))
            gravity = Gravity.TOP
            addView(run)
            addView(runBench)
            addView(copy)
            addView(share)
            addView(clear)
            addView(
                ScrollView(this@CrashActivity).apply { addView(text) },
                LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    0,
                    1f,
                ),
            )
        }
        // UI first, report second: buttons stay responsive even if the
        // system trace is huge or slow to produce.
        setContentView(root)
        Breadcrumbs.mark("crash-activity-ui-shown")

        Thread {
            val loaded = try {
                buildReport()
            } catch (e: Exception) {
                "تعذر تحميل التقرير: ${e.javaClass.simpleName}: ${e.message}"
            }
            report = loaded
            runOnUiThread {
                if (!isFinishing && !isDestroyed) {
                    // Cap what the TextView must lay out; copy/share keep
                    // the full (already capped) report.
                    text.text = if (loaded.length > MAX_DISPLAY_CHARS) {
                        loaded.take(MAX_DISPLAY_CHARS) +
                            "\n[العرض مقصوص — النسخ/المشاركة يحتويان التقرير كاملًا]"
                    } else {
                        loaded
                    }
                }
            }
        }.start()
    }

    /** Runs on a background thread only. */
    private fun buildReport(): String = buildString {
        val crash = File(filesDir, "crash.txt")
        val panic = File(filesDir, "last-panic.txt")
        val hasCrash = crash.exists()
        val hasPanic = panic.exists()
        if (hasCrash) appendLine(crash.readText().take(MAX_FILE_CHARS))
        if (hasPanic) {
            appendLine("rust panic:")
            appendLine(panic.readText().take(MAX_FILE_CHARS))
        }
        appendLine(CrashReader.summary(this@CrashActivity))
        appendLine()
        appendLine("breadcrumbs:")
        appendLine(Breadcrumbs.trail(this@CrashActivity))
        if (!hasCrash && !hasPanic) {
            appendLine("(no crash file; previous exit info above)")
        }
    }

    private companion object {
        const val MAX_DISPLAY_CHARS = 48 * 1024
        const val MAX_FILE_CHARS = 64 * 1024
    }
}

/**
 * Launcher entry (main process, no native load, no report reads):
 * straight to the player unless a crash/panic report is waiting, in
 * which case the diagnostics screen is the support channel (the
 * owner has no computer/adb).
 */
class LauncherActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Breadcrumbs.init(this)
        val hasReport = File(filesDir, "crash.txt").exists() ||
            File(filesDir, "last-panic.txt").exists()
        if (hasReport) {
            route(CrashActivity::class.java, fromLauncher = true)
            return
        }
        // Native crash/ANR in :player/:bench writes no crash file:
        // check historical exit reasons off the main thread and route
        // to diagnostics once per incident (acknowledged timestamp).
        Thread {
            var crashed = false
            try {
                val ack = getSharedPreferences("ember-diag", MODE_PRIVATE)
                    .getLong("ack_exit_ts", 0L)
                val am = getSystemService(
                    android.app.ActivityManager::class.java,
                )
                val exits = am?.getHistoricalProcessExitReasons(
                    packageName, 0, 5,
                ).orEmpty()
                crashed = exits.any { exit ->
                    exit.timestamp > ack &&
                        (exit.processName.endsWith(":player") ||
                            exit.processName.endsWith(":bench")) &&
                        exit.reason in intArrayOf(
                            android.app.ApplicationExitInfo.REASON_CRASH_NATIVE,
                            android.app.ApplicationExitInfo.REASON_ANR,
                            android.app.ApplicationExitInfo.REASON_CRASH,
                        )
                }
            } catch (_: Exception) {
            }
            runOnUiThread {
                if (!isFinishing && !isDestroyed) {
                    if (crashed) {
                        route(CrashActivity::class.java, fromLauncher = true)
                    } else {
                        route(PlayerLoaderActivity::class.java, fromLauncher = false)
                    }
                }
            }
        }.start()
    }

    private fun route(target: Class<*>, fromLauncher: Boolean) {
        startActivity(
            Intent(this, target).apply {
                putExtra("from_launcher", fromLauncher)
            },
        )
        finish()
    }
}
