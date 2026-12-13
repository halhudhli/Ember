package app.ember.bench

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder

/**
 * Foreground service (mediaPlayback) for stream playback in the
 * :bench process: keeps playback alive in background/PiP with a
 * media notification (play/pause). Platform APIs only, no deps.
 * Started by PlayerController on file-loaded, stopped on EOF /
 * shutdown. POST_NOTIFICATIONS is declared; if the owner has not
 * granted it the service still runs (system task entry shows it).
 */
class PlaybackService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_TOGGLE -> PlayerController.togglePlay()
            ACTION_STOP -> {
                PlayerController.pauseForBackground()
                stopSelf()
                return START_NOT_STICKY
            }
        }
        val title = intent?.getStringExtra(EXTRA_TITLE)
            ?: PlayerController.currentTitle()
        startForeground(
            NOTIFICATION_ID,
            buildNotification(title, PlayerController.isPlaying()),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK,
        )
        return START_STICKY
    }

    private fun buildNotification(title: String, playing: Boolean): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        if (manager.getNotificationChannel(CHANNEL_ID) == null) {
            manager.createNotificationChannel(
                NotificationChannel(
                    CHANNEL_ID,
                    "تشغيل EMBER",
                    NotificationManager.IMPORTANCE_LOW,
                ),
            )
        }
        val openIntent = PendingIntent.getActivity(
            this,
            0,
            Intent(this, BenchGameActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val toggleIntent = PendingIntent.getService(
            this,
            1,
            Intent(this, PlaybackService::class.java).setAction(ACTION_TOGGLE),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(title.ifEmpty { "EMBER" })
            .setContentText(if (playing) "يُشغَّل الآن" else "إيقاف مؤقت")
            .setSmallIcon(
                if (playing) android.R.drawable.ic_media_pause
                else android.R.drawable.ic_media_play,
            )
            .setContentIntent(openIntent)
            .setOngoing(true)
            .setVisibility(Notification.VISIBILITY_PUBLIC)
            .addAction(
                Notification.Action.Builder(
                    null,
                    if (playing) "إيقاف مؤقت" else "تشغيل",
                    toggleIntent,
                ).build(),
            )
            .setStyle(
                Notification.MediaStyle()
                    .setMediaSession(PlayerController.mediaSessionToken()),
            )
            .build()
    }

    companion object {
        private const val CHANNEL_ID = "ember_playback"
        private const val NOTIFICATION_ID = 4201
        private const val EXTRA_TITLE = "title"
        const val ACTION_TOGGLE = "app.ember.bench.action.TOGGLE_PLAY"
        const val ACTION_STOP = "app.ember.bench.action.STOP_PLAYBACK"

        fun start(context: Context, title: String) {
            try {
                context.startForegroundService(
                    Intent(context, PlaybackService::class.java)
                        .putExtra(EXTRA_TITLE, title),
                )
            } catch (e: Exception) {
                Breadcrumbs.mark("fgs-start-failed ${e.javaClass.simpleName}")
            }
        }

        fun stop(context: Context) {
            try {
                context.stopService(Intent(context, PlaybackService::class.java))
            } catch (_: Exception) {
            }
        }
    }
}
