package io.n2k.sync

import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.content.edit

/** Keeps the Rust device listener alive with or without a Dioxus window. */
class SyncService : Service() {
    private val device by lazy { AndroidDevice(applicationContext) }

    private external fun nativeService(running: Boolean)
    private external fun nativeStop()

    fun platformInfo(): String = device.platformInfo()
    fun bindWifi(fd: Int): Boolean = device.bindWifi(fd)
    fun folderLabel(uri: String): String = device.folderLabel(uri)
    fun openTree(uri: String): DocumentTree = device.openTree(uri)
    fun openUsb(): Int = device.openUsb()

    private fun promote() {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL, "自動同期", NotificationManager.IMPORTANCE_LOW)
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            }, PendingIntent.FLAG_IMMUTABLE
        )
        val stop = PendingIntent.getService(
            this, 1, Intent(this, SyncService::class.java).setAction(STOP),
            PendingIntent.FLAG_IMMUTABLE
        )
        val notification = Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_sync_notification)
            .setContentTitle("自動同期を待機中")
            .setContentText("登録した機器との接続を待ち受けています")
            .setContentIntent(open)
            .setCategory(Notification.CATEGORY_SERVICE)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setShowWhen(false)
            .addAction(Notification.Action.Builder(null, "自動同期を停止", stop).build())
            .apply {
                if (Build.VERSION.SDK_INT >= 31) {
                    setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
                }
            }.build()
        startForeground(NOTIFICATION, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        notificationHidden = !manager.areNotificationsEnabled()
    }

    override fun onCreate() {
        super.onCreate()
        if (!enabled(this)) {
            stopSelf()
            return
        }
        try {
            // Promote before loading the library or doing any native work.
            promote()
            System.loadLibrary("n2k")
            running = true
            nativeService(true)
            error = ""
            announce(this)
        } catch (_: LinkageError) {
            failed("同期機能を読み込めない。アプリを更新して再起動")
        } catch (_: RuntimeException) {
            failed("Android が待受を開始できない。バックグラウンド実行の設定を確認")
        }
    }

    private fun failed(message: String) {
        running = false
        error = message
        announce(this)
        stopSelf()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == STOP && running) {
            // Unlike onDestroy(), this is a deliberate user choice. Mirror it
            // in the Rust settings and in the boot receiver's preference.
            remember(this, false)
            nativeStop()
        }
        if (!running || !enabled(this)) {
            stopSelf()
            return START_NOT_STICKY
        }
        if (notificationHidden && getSystemService(NotificationManager::class.java).areNotificationsEnabled()) {
            try {
                promote()
                error = ""
            } catch (_: RuntimeException) {
                error = NOTIFICATION_ERROR
            }
            announce(this)
        }
        // A system restart can have a null Intent and no activity.
        return START_STICKY
    }

    override fun onDestroy() {
        if (running) {
            running = false
            nativeService(false)
        }
        AndroidDevice.releaseWifi(this)
        stopForeground(STOP_FOREGROUND_REMOVE)
        announce(this)
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    companion object {
        private const val CHANNEL = "sync"
        private const val NOTIFICATION = 1
        private const val NOTIFICATION_ERROR = "通知を更新できない。アプリの設定から自動同期を再度オンにする"
        private const val STOP = "io.n2k.sync.STOP"
        const val CHANGED = "io.n2k.sync.RESIDENT_CHANGED"

        @Volatile var running = false
            private set
        @Volatile private var error = ""
        private var notificationHidden = false

        private fun prefs(context: Context) =
            context.getSharedPreferences("sync", Context.MODE_PRIVATE)

        private fun enabled(context: Context) = prefs(context).getBoolean("resident", false)

        private fun remember(context: Context, enabled: Boolean) {
            prefs(context).edit(commit = true) {
                putBoolean("resident", enabled)
                putLong("requested_at", System.currentTimeMillis())
            }
        }

        private fun announce(context: Context) {
            context.sendBroadcast(Intent(CHANGED).setPackage(context.packageName))
        }

        fun setEnabled(context: Context, enabled: Boolean) {
            remember(context, enabled)
            error = ""
            if (enabled) start(context)
            else context.stopService(Intent(context, SyncService::class.java))
        }

        fun restore(context: Context, action: String?) {
            if (!enabled(context)) return
            if (action == Intent.ACTION_BOOT_COMPLETED) {
                // Android's Task Manager can stop a process without callbacks.
                // Ignore separate WebView renderers which may exit afterwards.
                val exit = context.getSystemService(ActivityManager::class.java)
                    .getHistoricalProcessExitReasons(context.packageName, 0, 8)
                    .firstOrNull { it.processName == context.packageName }
                if (exit?.reason == ApplicationExitInfo.REASON_USER_REQUESTED &&
                    exit.timestamp >= prefs(context).getLong("requested_at", 0)) return
            }
            start(context)
        }

        private fun start(context: Context) {
            if (running) return
            try {
                context.startForegroundService(Intent(context, SyncService::class.java))
            } catch (_: RuntimeException) {
                error = "Android が待受の開始を制限中。電池設定を確認し、自動同期を再度オンにする"
                announce(context)
            }
        }

        // Android does not retroactively show a notification posted before
        // the first permission grant. Repost only on a change of permission.
        fun refreshNotification(context: Context) {
            if (!running) return
            if (!context.getSystemService(NotificationManager::class.java).areNotificationsEnabled()) {
                notificationHidden = true
            } else if (notificationHidden) {
                try {
                    context.startService(Intent(context, SyncService::class.java))
                } catch (_: RuntimeException) {
                    error = NOTIFICATION_ERROR
                    announce(context)
                }
            }
        }

        fun status(context: Context): String {
            if (!running || error.isNotEmpty()) return error
            val manager = context.getSystemService(NotificationManager::class.java)
            return when {
                !manager.areNotificationsEnabled() ||
                    manager.getNotificationChannel(CHANNEL)?.importance == NotificationManager.IMPORTANCE_NONE ->
                    "待受通知は非表示。Android の設定から N2K の通知を許可すると、通知から停止できる"
                context.getSystemService(ActivityManager::class.java).isBackgroundRestricted ->
                    "Android の電池設定でバックグラウンド実行が制限されている"
                else -> ""
            }
        }
    }
}

class SyncBootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        when (intent.action) {
            Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED ->
                SyncService.restore(context, intent.action)
        }
    }
}
