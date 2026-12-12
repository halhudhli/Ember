package app.ember.bench

import java.lang.ref.WeakReference

/**
 * JNI bridge between the Rust/Slint UI and the Kotlin shell.
 * Rust calls the @JvmStatic methods below; Kotlin calls the native*
 * externals implemented in bench/src/bridge.rs.
 */
object Bridge {
    private var activityRef: WeakReference<BenchGameActivity>? = null

    fun attach(activity: BenchGameActivity) {
        activityRef = WeakReference(activity)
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
}
