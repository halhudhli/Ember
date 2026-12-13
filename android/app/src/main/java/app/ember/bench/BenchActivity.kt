package app.ember.bench

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.os.Bundle
import android.os.SystemClock
import android.view.Gravity
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView

/**
 * Loader activity for the Phase 0a bench, running in the ":bench"
 * process (see AndroidManifest).
 *
 * Why this exists: on the MagicPad 3 (Android 17) the v3 build hung
 * inside System.loadLibrary("ember_bench") on the main thread for
 * >10 s (breadcrumbs: lib-load-start, then nothing), ANR-killing the
 * whole app including the diagnostics screen. The library itself has
 * only system DT_NEEDED entries and trivial .init_array constructors,
 * so the load should be fast; whatever the device linker is doing,
 * it must never block a main thread or take diagnostics down.
 *
 * So: this plain activity shows a loading label, loads the Rust
 * cdylib on a background thread (breadcrumb before/after, with the
 * elapsed time), and only then starts [BenchGameActivity], whose
 * GameActivity loadLibrary call is a no-op. If the load hangs, this
 * screen stays responsive, the diagnostics process stays alive, and
 * the breadcrumb trail shows exactly where it stopped. A watchdog
 * thread marks "lib-load-still-running" every 5 s while loading.
 *
 * v4 then failed fast with UnsatisfiedLinkError: the GameActivity
 * C++ glue references std::__ndk1::__hash_memory but libc++_shared
 * was not in the cdylib's DT_NEEDED. That is fixed at link time
 * (bench/build.rs), resolving against the libmpv AAR's
 * libc++_shared.so; the explicit preload below is belt-and-braces and its
 * breadcrumb separates "c++_shared missing" from "ember_bench
 * failed". On failure the full error message (not just the class
 * name) goes into the breadcrumb and on screen with copy/share, so
 * a screenshot is enough to diagnose the next failure.
 */
open class BenchActivity : Activity() {

    /** GameActivity to start after the cdylib loads. */
    protected open fun targetActivity(): Class<*> = BenchGameActivity::class.java

    protected open val modeName: String = "bench"

    @Volatile
    private var loadFinished = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Breadcrumbs.init(this)
        Breadcrumbs.mark("$modeName-loader-oncreate")

        val label = TextView(this).apply {
            text = "جارٍ تحميل مكتبة EMBER الأصلية…"
            setTextColor(Color.WHITE)
            textSize = 18f
            gravity = Gravity.CENTER
            setPadding(48, 48, 48, 48)
        }
        val container = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setBackgroundColor(Color.BLACK)
            addView(label)
        }
        setContentView(container)
        Breadcrumbs.mark("$modeName-loader-ui-shown")

        Thread {
            val started = SystemClock.elapsedRealtime()
            Breadcrumbs.mark("lib-load-start")
            try {
                Breadcrumbs.mark("lib-load-cxx-start")
                System.loadLibrary("c++_shared")
                Breadcrumbs.mark("lib-load-cxx-done")
                System.loadLibrary("ember_bench")
                val elapsed = SystemClock.elapsedRealtime() - started
                loadFinished = true
                Breadcrumbs.mark("lib-load-done-${elapsed}ms")
                runOnUiThread {
                    if (!isFinishing && !isDestroyed) {
                        Breadcrumbs.mark("starting-game-activity")
                        startActivity(
                            Intent(this@BenchActivity, targetActivity()).putExtras(intent),
                        )
                        finish()
                    }
                }
            } catch (t: Throwable) {
                loadFinished = true
                val detail = "${t.javaClass.name}: ${t.message}"
                // Full message in the breadcrumb (single line, capped):
                // it distinguishes library-not-found from missing
                // DT_NEEDED / symbol / alignment failures.
                Breadcrumbs.mark(
                    "lib-load-failed " +
                        detail.replace(Regex("\\s+"), " ").take(500),
                )
                runOnUiThread {
                    if (!isFinishing && !isDestroyed) {
                        label.text = "تعذر تحميل المكتبة الأصلية:\n$detail"
                        container.addView(Button(this@BenchActivity).apply {
                            text = "نسخ الخطأ"
                            setOnClickListener {
                                val clipboard = getSystemService(
                                    Context.CLIPBOARD_SERVICE,
                                ) as ClipboardManager
                                clipboard.setPrimaryClip(
                                    ClipData.newPlainText("ember-load-error", detail),
                                )
                            }
                        })
                        container.addView(Button(this@BenchActivity).apply {
                            text = "مشاركة الخطأ"
                            setOnClickListener {
                                startActivity(
                                    Intent.createChooser(
                                        Intent(Intent.ACTION_SEND).apply {
                                            type = "text/plain"
                                            putExtra(Intent.EXTRA_TEXT, detail)
                                        },
                                        "مشاركة خطأ التحميل",
                                    ),
                                )
                            }
                        })
                    }
                }
            }
        }.start()

        Thread {
            var waited = 0
            while (!loadFinished && waited < 120) {
                Thread.sleep(5_000)
                waited += 5
                if (!loadFinished) {
                    Breadcrumbs.mark("lib-load-still-running-${waited}s")
                    if (waited == 15) {
                        // Escape hatch: a hung loadLibrary must not
                        // trap the owner on a label with no support path.
                        runOnUiThread {
                            if (!isFinishing && !isDestroyed && !loadFinished) {
                                label.text =
                                    "التحميل يستغرق وقتًا طويلًا. افتح قارئ الأعطال وشارك التقرير."
                                container.addView(Button(this@BenchActivity).apply {
                                    text = "فتح قارئ الأعطال"
                                    setOnClickListener {
                                        startActivity(
                                            Intent(
                                                this@BenchActivity,
                                                CrashActivity::class.java,
                                            ),
                                        )
                                    }
                                })
                            }
                        }
                    }
                }
            }
        }.start()
    }
}
