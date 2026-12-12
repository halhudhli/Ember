package app.ember.bench

import android.app.Activity
import android.content.Intent
import android.graphics.Color
import android.os.Bundle
import android.os.SystemClock
import android.view.Gravity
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
 */
class BenchActivity : Activity() {

    @Volatile
    private var loadFinished = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Breadcrumbs.init(this)
        Breadcrumbs.mark("bench-loader-oncreate")

        val label = TextView(this).apply {
            text = "جارٍ تحميل مكتبة EMBER الأصلية…"
            setTextColor(Color.WHITE)
            textSize = 18f
            gravity = Gravity.CENTER
            setPadding(48, 48, 48, 48)
        }
        setContentView(
            LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                gravity = Gravity.CENTER
                setBackgroundColor(Color.BLACK)
                addView(label)
            },
        )
        Breadcrumbs.mark("bench-loader-ui-shown")

        Thread {
            val started = SystemClock.elapsedRealtime()
            Breadcrumbs.mark("lib-load-start")
            try {
                System.loadLibrary("ember_bench")
                val elapsed = SystemClock.elapsedRealtime() - started
                loadFinished = true
                Breadcrumbs.mark("lib-load-done-${elapsed}ms")
                runOnUiThread {
                    if (!isFinishing && !isDestroyed) {
                        Breadcrumbs.mark("starting-game-activity")
                        startActivity(
                            Intent(this@BenchActivity, BenchGameActivity::class.java),
                        )
                        finish()
                    }
                }
            } catch (t: Throwable) {
                loadFinished = true
                Breadcrumbs.mark("lib-load-failed-${t.javaClass.simpleName}")
                runOnUiThread {
                    if (!isFinishing && !isDestroyed) {
                        label.text =
                            "تعذر تحميل المكتبة الأصلية:\n${t.javaClass.simpleName}: ${t.message}"
                    }
                }
            }
        }.start()

        Thread {
            var waited = 0
            while (!loadFinished && waited < 60) {
                Thread.sleep(5_000)
                waited += 5
                if (!loadFinished) {
                    Breadcrumbs.mark("lib-load-still-running-${waited}s")
                }
            }
        }.start()
    }
}
