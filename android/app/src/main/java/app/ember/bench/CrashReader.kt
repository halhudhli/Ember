package app.ember.bench

import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.content.Context
import java.io.File

/**
 * Crash/ANR reader basics (Phase 0a): on launch, surface the previous
 * process exit reason (ApplicationExitInfo) and any recorded Rust panic.
 */
object CrashReader {
    fun summary(context: Context): String {
        val parts = mutableListOf<String>()
        try {
            val am = context.getSystemService(ActivityManager::class.java)
            val exits = am?.getHistoricalProcessExitReasons(context.packageName, 0, 1)
            val last = exits?.firstOrNull()
            if (last != null) {
                parts += "last-exit: ${reasonName(last.reason)} status=${last.status}"
                last.description?.let { parts += "description: $it" }
                // Native crash tombstone (API 30+), no adb needed.
                try {
                    last.traceInputStream?.use { input ->
                        val trace = input.readBytes().decodeToString()
                        if (trace.isNotBlank()) {
                            parts += "tombstone:\n" + trace.take(8000)
                        }
                    }
                } catch (e: Exception) {
                    parts += "tombstone: unavailable (${e.javaClass.simpleName})"
                }
            } else {
                parts += "last-exit: none recorded"
            }
        } catch (e: Exception) {
            parts += "last-exit: unavailable (${e.javaClass.simpleName})"
        }
        val panicFile = File(context.filesDir, "last-panic.txt")
        if (panicFile.exists()) {
            val firstLine = panicFile.readText().lineSequence().firstOrNull().orEmpty()
            if (firstLine.isNotBlank()) parts += "last-panic: $firstLine"
        }
        return parts.joinToString("  ")
    }

    private fun reasonName(reason: Int): String = when (reason) {
        ApplicationExitInfo.REASON_EXIT_SELF -> "exit-self"
        ApplicationExitInfo.REASON_SIGNALED -> "signaled"
        ApplicationExitInfo.REASON_LOW_MEMORY -> "low-memory"
        ApplicationExitInfo.REASON_CRASH -> "crash"
        ApplicationExitInfo.REASON_CRASH_NATIVE -> "crash-native"
        ApplicationExitInfo.REASON_ANR -> "anr"
        ApplicationExitInfo.REASON_INITIALIZATION_FAILURE -> "init-failure"
        ApplicationExitInfo.REASON_PERMISSION_CHANGE -> "permission-change"
        ApplicationExitInfo.REASON_EXCESSIVE_RESOURCE_USAGE -> "excessive-resource"
        ApplicationExitInfo.REASON_USER_REQUESTED -> "user-requested"
        ApplicationExitInfo.REASON_USER_STOPPED -> "user-stopped"
        ApplicationExitInfo.REASON_DEPENDENCY_DIED -> "dependency-died"
        ApplicationExitInfo.REASON_OTHER -> "other"
        else -> "unknown($reason)"
    }
}
