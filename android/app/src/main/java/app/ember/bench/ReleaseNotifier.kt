package app.ember.bench

import android.app.AlarmManager
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.Build

/** Phase 4 release notifications: immediate post or inexact alarm
 *  (no exact-alarm permission; release reminders tolerate drift). */
object ReleaseNotifier {
    private const val CHANNEL = "ember_releases"

    fun notifyOrSchedule(ctx: Context, id: String, title: String, body: String, triggerMs: Long) {
        if (triggerMs <= System.currentTimeMillis() + 60_000L) {
            post(ctx, id, title, body)
            return
        }
        val intent = Intent(ctx, ReleaseReceiver::class.java).apply {
            putExtra("id", id); putExtra("title", title); putExtra("body", body)
        }
        val pi = PendingIntent.getBroadcast(
            ctx, id.hashCode(), intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val am = ctx.getSystemService(Context.ALARM_SERVICE) as AlarmManager
        am.setAndAllowWhileIdle(AlarmManager.RTC_WAKEUP, triggerMs, pi)
    }

    fun post(ctx: Context, id: String, title: String, body: String) {
        val nm = ctx.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (Build.VERSION.SDK_INT >= 26) {
            nm.createNotificationChannel(
                NotificationChannel(CHANNEL, "إصدارات EMBER", NotificationManager.IMPORTANCE_DEFAULT)
            )
        }
        val open = PendingIntent.getActivity(
            ctx, id.hashCode(),
            Intent(ctx, LauncherActivity::class.java),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val n = android.app.Notification.Builder(ctx, CHANNEL)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle(title)
            .setContentText(body)
            .setStyle(android.app.Notification.BigTextStyle().bigText(body))
            .setContentIntent(open)
            .setAutoCancel(true)
            .build()
        try { nm.notify(id.hashCode(), n) } catch (_: SecurityException) { }
    }
}

class ReleaseReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        ReleaseNotifier.post(
            context,
            intent.getStringExtra("id") ?: "release",
            intent.getStringExtra("title") ?: "EMBER",
            intent.getStringExtra("body") ?: "",
        )
    }
}
