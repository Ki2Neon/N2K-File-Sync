package io.n2k.sync

import android.Manifest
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
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.BatteryManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import androidx.core.content.ContextCompat
import androidx.core.content.edit

/** Keeps the Rust device listener alive with or without a Dioxus window. */
class SyncService : Service() {
    private val device by lazy { AndroidDevice(applicationContext) }

    private external fun nativeService(running: Boolean)
    private external fun nativeStop()
    private external fun nativePowerChanged()

    // Wake the patrol even after boot without an Activity. Rust fetches
    // isCharging() again, so a delayed broadcast cannot override live state.
    private val power = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (running) nativePowerChanged()
        }
    }
    private var powerRegistered = false

    fun platformInfo(): String = device.platformInfo()
    fun bindWifi(fd: Int): Boolean = device.bindWifi(fd)
    fun folderLabel(uri: String): String = device.folderLabel(uri)
    fun openTree(uri: String): DocumentTree = device.openTree(uri)
    fun openUsb(): Int = device.openUsb()

    private fun promote(resident: Boolean) {
        val manager = getSystemService(NotificationManager::class.java)
        ensureChannel(manager)
        manager.cancel(TEMPORARY)
        val notification = notification(this, resident)
        startForeground(NOTIFICATION, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        notificationHidden = !manager.areNotificationsEnabled()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == STOP) {
            // Unlike onDestroy(), this is a deliberate user choice. Mirror it
            // in the Rust settings and in the boot receiver's preference.
            generation++
            remember(this, false)
            System.loadLibrary("n2k")
            nativeStop()
            transfer = null
            idle = null
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return START_NOT_STICKY
        }
        val resident = enabled(this)
        if (!resident && transfer == null) {
            stopSelf(startId)
            return START_NOT_STICKY
        }
        try {
            // A manual request needs foreground priority while connected, but
            // must not enable the listener or change the boot preference.
            promote(resident)
            temporary = !resident
            if (resident && !running) {
                System.loadLibrary("n2k")
                running = true
                nativeService(true)
                if (!powerRegistered) {
                    powerRegistered = runCatching {
                        ContextCompat.registerReceiver(this, power, IntentFilter().apply {
                            addAction(BatteryManager.ACTION_CHARGING)
                            addAction(BatteryManager.ACTION_DISCHARGING)
                        }, ContextCompat.RECEIVER_NOT_EXPORTED)
                    }.isSuccess
                }
            }
            if (resident) {
                error = ""
                announce(this)
            }
            return if (resident) START_STICKY else START_NOT_STICKY
        } catch (_: LinkageError) {
            error = "同期機能を読み込めない。アプリを更新して再起動"
        } catch (_: RuntimeException) {
            error = "Android が待受を開始できない。バックグラウンド実行の設定を確認"
        }
        running = false
        temporary = false
        announce(this)
        stopSelf(startId)
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        temporary = false
        if (powerRegistered) unregisterReceiver(power)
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
        private const val TEMPORARY = 2
        private const val NOTIFICATION_ERROR = "通知を更新できない。アプリの設定から自動同期を再度オンにする"
        private const val STOP = "io.n2k.sync.STOP"
        const val CHANGED = "io.n2k.sync.RESIDENT_CHANGED"

        @Volatile var running = false
            private set
        @Volatile private var error = ""
        private var temporary = false
        private var notificationHidden = false
        private val main = Handler(Looper.getMainLooper())
        private const val COUNTS = "転送中(0)・接続中(0)・中断中(0)"
        private const val CLIP = 3
        @Volatile private var generation = 0L
        private data class Progress(val title: String, val text: String, val percent: Int, val live: Boolean, val clipboard: Boolean)
        private var idle: Progress? = null
        private var transfer: Progress? = null

        private fun ensureChannel(manager: NotificationManager) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL, "同期", NotificationManager.IMPORTANCE_LOW)
            )
        }

        private fun notification(context: Context, resident: Boolean, foreground: Boolean = true): Notification {
            val open = PendingIntent.getActivity(
                context, 0, Intent(context, MainActivity::class.java).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
                }, PendingIntent.FLAG_IMMUTABLE
            )
            val current = transfer
            val state = current ?: idle
            return Notification.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_sync_notification)
                .setContentTitle(state?.title ?: COUNTS)
                .setContentText(state?.text ?: "自動同期を待機中")
                .setContentIntent(open)
                .setCategory(if (current == null) Notification.CATEGORY_SERVICE else Notification.CATEGORY_PROGRESS)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setShowWhen(false)
                .apply {
                    if (current != null) {
                        setProgress(100, current.percent.coerceIn(0, 100), current.percent < 0)
                        if (Build.VERSION.SDK_INT >= 36 && current.live && foreground &&
                            runCatching { context.getSystemService(NotificationManager::class.java).canPostPromotedNotifications() }.getOrDefault(false)) {
                            // API 36 supports the extra, while the public constant
                            // and builder convenience method arrive later.
                            addExtras(android.os.Bundle().apply { putBoolean("android.requestPromotedOngoing", true) })
                            setShortCriticalText(current.percent.toString() + "%")
                        }
                    }
                    if (state?.clipboard == true) {
                        addAction(Notification.Action.Builder(null, "クリップボード", open).build())
                    }
                    if (resident) {
                        val stop = PendingIntent.getService(
                            context, 1, Intent(context, SyncService::class.java).setAction(STOP),
                            PendingIntent.FLAG_IMMUTABLE
                        )
                        addAction(Notification.Action.Builder(null, "自動同期を停止", stop).build())
                    }
                    if (!foreground) {
                        // Fallback if Android refused foreground promotion.
                        setTimeoutAfter(15_000)
                    } else if (Build.VERSION.SDK_INT >= 31) {
                        setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
                    }
                }.build()
        }

        // Rust sends one update per second, independently of the WebView.
        // Serialize with foreground-service startup, shutdown and permission changes.
        fun updateProgress(context: Context, title: String, text: String, percent: Int, live: Boolean, clipboard: Boolean) {
            val epoch = generation
            main.post {
                if (epoch != generation) return@post
                val previous = transfer ?: idle
                val state = if (title.isEmpty()) null else Progress(title, text, percent, live, clipboard)
                idle = state?.takeIf { percent == -2 }
                transfer = state?.takeIf { percent != -2 }
                val manager = context.getSystemService(NotificationManager::class.java)
                try {
                    if (!running && transfer == null) {
                        manager.cancel(TEMPORARY)
                        if (temporary && !enabled(context)) {
                            temporary = false
                            context.stopService(Intent(context, SyncService::class.java))
                        }
                        return@post
                    }
                    val foreground = running || temporary
                    if (!foreground && transfer != null && (previous == null || previous.percent == -2)) {
                        // Permission to show notifications is independent from
                        // foreground execution. Try even if the user declined it.
                        val started = runCatching {
                            context.startForegroundService(Intent(context, SyncService::class.java))
                        }.getOrNull()
                        if (started != null) return@post
                    }
                    if (Build.VERSION.SDK_INT >= 33 &&
                        context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
                    ) {
                        notificationHidden = true
                        return@post
                    }
                    if (foreground && previous == state && !notificationHidden) return@post
                    if (!foreground) ensureChannel(manager)
                    manager.notify(if (foreground) NOTIFICATION else TEMPORARY, notification(context, running, foreground))
                    notificationHidden = !manager.areNotificationsEnabled()
                } catch (_: RuntimeException) {
                    // Posting a notification must never interrupt the transfer.
                    notificationHidden = true
                }
            }
        }

        fun clipNotice(context: Context, message: String) {
            if (Build.VERSION.SDK_INT >= 33 &&
                context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) return
            val manager = context.getSystemService(NotificationManager::class.java)
            runCatching {
                if (message.isEmpty()) {
                    manager.cancel(CLIP)
                    return
                }
                manager.createNotificationChannel(NotificationChannel("clipboard", "クリップボード", NotificationManager.IMPORTANCE_DEFAULT))
                val open = PendingIntent.getActivity(context, 3, Intent(context, MainActivity::class.java)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP), PendingIntent.FLAG_IMMUTABLE)
                manager.notify(CLIP, Notification.Builder(context, "clipboard")
                    .setSmallIcon(R.drawable.ic_sync_notification)
                    .setContentTitle("N2K · クリップボード").setContentText(message)
                    .setOnlyAlertOnce(true).setAutoCancel(true).setTimeoutAfter(90_000)
                    .setContentIntent(open).build())
            }
        }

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
            if (!enabled && enabled(context)) generation++
            remember(context, enabled)
            error = ""
            if (enabled) start(context)
            else if (!temporary || transfer == null) context.stopService(Intent(context, SyncService::class.java))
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
            if (!running && !temporary) return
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
