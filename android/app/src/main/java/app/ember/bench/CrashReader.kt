package app.ember.bench

import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.content.Context
import java.io.File
import java.io.InputStream

/**
 * Crash/ANR reader basics (Phase 0a): surface the previous process
 * exit reason (ApplicationExitInfo) and any recorded Rust panic.
 *
 * ANR/native traces can be megabytes. Reading one whole and putting it
 * in a TextView on the main thread froze CrashActivity itself (ANR on
 * the diagnostics screen, 2026-12-13). So: reads are capped, the
 * useful parts (header + main-thread stack) are extracted, and callers
 * must invoke this off the main thread. [summaryLight] never touches
 * the trace and is safe for the HUD path.
 */
object CrashReader {
    /** Hard cap on trace bytes read from the system. */
    private const val MAX_TRACE_BYTES = 2 * 1024 * 1024

    /** Cap on trace characters included in the report. */
    private const val MAX_TRACE_CHARS = 48 * 1024

    fun summaryLight(context: Context): String = summary(context, includeTrace = false)

    fun summary(context: Context, includeTrace: Boolean = true): String {
        val parts = mutableListOf<String>()
        try {
            val am = context.getSystemService(ActivityManager::class.java)
            val exits = am?.getHistoricalProcessExitReasons(context.packageName, 0, 5)
            val last = exits?.firstOrNull()
            exits?.forEach { exit ->
                parts += "exit: process=${exit.processName} " +
                    "reason=${reasonName(exit.reason)} status=${exit.status} " +
                    "time=${exit.timestamp}"
            }
            if (last != null) {
                last.description?.let { parts += "description: $it" }
                if (includeTrace) {
                    try {
                        last.traceInputStream?.use { input ->
                            val trace = readCapped(input, MAX_TRACE_BYTES)
                            if (trace.isNotBlank()) {
                                parts += "trace (capped):\n" + condenseTrace(trace)
                            }
                        }
                    } catch (e: Exception) {
                        parts += "trace: unavailable (${e.javaClass.simpleName})"
                    }
                }
            } else {
                parts += "last-exit: none recorded"
            }
        } catch (e: Exception) {
            parts += "last-exit: unavailable (${e.javaClass.simpleName})"
        }
        try {
            val panicFile = File(context.filesDir, "last-panic.txt")
            if (panicFile.exists()) {
                val firstLine = panicFile.readText().lineSequence().firstOrNull().orEmpty()
                if (firstLine.isNotBlank()) parts += "last-panic: $firstLine"
            }
        } catch (_: Exception) {
            // Diagnostics must never crash the app.
        }
        return parts.joinToString("\n")
    }

    private fun readCapped(input: InputStream, maxBytes: Int): String {
        val buffer = ByteArray(maxBytes)
        var total = 0
        while (total < maxBytes) {
            val n = input.read(buffer, total, maxBytes - total)
            if (n < 0) break
            total += n
        }
        return String(buffer, 0, total, Charsets.UTF_8)
    }

    /**
     * Keep the trace header (subject/reason) plus the main thread's
     * stack — that is what pinpoints a hang — and drop the dozens of
     * daemon thread dumps that made the report huge and slow to lay out.
     */
    private fun condenseTrace(trace: String): String {
        val lines = trace.lineSequence().toList()
        val out = StringBuilder()
        // Header: everything before the thread dump starts.
        val dumpStart = lines.indexOfFirst { it.startsWith("DALVIK THREADS") }
        val headerEnd = if (dumpStart >= 0) dumpStart else minOf(lines.size, 40)
        lines.take(minOf(headerEnd, 40)).forEach { out.appendLine(it) }

        // Main thread block: starts with `"main"` at line start.
        val mainStart = lines.indexOfFirst { it.trimStart().startsWith("\"main\"") }
        if (mainStart >= 0) {
            out.appendLine()
            out.appendLine("--- main thread ---")
            var i = mainStart
            while (i < lines.size && i < mainStart + 120) {
                val line = lines[i]
                if (i > mainStart && line.trimStart().startsWith("\"")) break
                out.appendLine(line)
                i++
            }
        } else {
            // Native tombstone: keep the backtrace section if present.
            val btStart = lines.indexOfFirst { it.contains("backtrace:") }
            if (btStart >= 0) {
                out.appendLine()
                lines.subList(btStart, minOf(lines.size, btStart + 60))
                    .forEach { out.appendLine(it) }
            }
        }
        val result = out.toString()
        return if (result.length > MAX_TRACE_CHARS) {
            result.take(MAX_TRACE_CHARS) + "\n[trace truncated]"
        } else {
            result
        }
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
