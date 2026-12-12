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
 *    reached; on the next launch BenchActivity shows crash.txt,
 *    last-panic.txt, the breadcrumb trail and ApplicationExitInfo
 *    before starting GameActivity.
 */
object Breadcrumbs {
    @Volatile
    private var file: File? = null

    fun init(context: Context) {
        file = File(context.filesDir, "stage.txt")
        mark("app-start")
    }

    fun mark(stage: String) {
        try {
            file?.appendText("${System.currentTimeMillis()} $stage\n")
        } catch (_: Exception) {
            // Diagnostics must never crash the app.
        }
    }

    fun trail(context: Context): String =
        try {
            File(context.filesDir, "stage.txt").readText()
        } catch (_: Exception) {
            "(no breadcrumbs)"
        }
}

class EmberApplication : Application() {
    override fun onCreate() {
        super.onCreate()
        Breadcrumbs.init(this)
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, error ->
            try {
                val sw = StringWriter()
                error.printStackTrace(PrintWriter(sw))
                val report = buildString {
                    appendLine("EMBER Bench crash")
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
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Never loop through the crash handler from the crash screen.
        Thread.setDefaultUncaughtExceptionHandler(null)

        val report = buildString {
            val crash = File(filesDir, "crash.txt")
            val panic = File(filesDir, "last-panic.txt")
            if (crash.exists()) appendLine(crash.readText())
            if (panic.exists()) {
                appendLine("rust panic:")
                appendLine(panic.readText())
            }
            appendLine(CrashReader.summary(this@CrashActivity))
            appendLine()
            appendLine("breadcrumbs:")
            appendLine(Breadcrumbs.trail(this@CrashActivity))
            if (!crash.exists() && !panic.exists()) {
                appendLine("(no crash file; previous exit info above)")
            }
        }

        val text = TextView(this).apply {
            this.text = report
            setTextColor(Color.WHITE)
            textSize = 13f
            setPadding(32, 32, 32, 32)
            setTextIsSelectable(true)
        }
        fun clearReports() {
            File(filesDir, "crash.txt").delete()
            File(filesDir, "last-panic.txt").delete()
            File(filesDir, "stage.txt").delete()
        }
        val run = Button(this).apply {
            this.text = "تشغيل الاختبار"
            setOnClickListener {
                clearReports()
                Breadcrumbs.init(this@CrashActivity)
                startActivity(Intent(this@CrashActivity, BenchActivity::class.java))
            }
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
                            putExtra(Intent.EXTRA_SUBJECT, "EMBER Bench crash report")
                            putExtra(Intent.EXTRA_TEXT, report)
                        },
                        "مشاركة التقرير",
                    ),
                )
            }
        }
        val clear = Button(this).apply {
            this.text = "مسح التقرير"
            setOnClickListener { clearReports(); recreate() }
        }
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.rgb(24, 8, 8))
            gravity = Gravity.TOP
            addView(run)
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
        setContentView(root)
    }
}
