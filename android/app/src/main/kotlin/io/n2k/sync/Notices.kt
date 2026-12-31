package io.n2k.sync

import android.Manifest
import android.app.KeyguardManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.format.Formatter
import androidx.core.content.edit
import java.util.UUID

/** Protocol-free, device-local presentation. Values match Rust NoticeKind. */
internal object Notices {
    const val CONNECTIONS = 1
    const val TRANSFER = 2
    const val RECEIPT = 4
    const val APPROVAL = 8
    const val EXCLUDED = 16
    const val ERROR = 32
    const val REGISTRATION = 64
    const val SYNC_CHANNEL = "sync"
    const val PROGRESS_CHANNEL = "transfer"
    private const val CLIP_CHANNEL = "clipboard"
    private const val COPY = "io.n2k.sync.COPY_RECEIVED"
    private const val ZIP = "io.n2k.sync.ZIP_RECEIVED"
    private const val ACCEPT = "io.n2k.sync.ACCEPT_TRANSFER"
    private const val REJECT = "io.n2k.sync.REJECT_TRANSFER"
    private val main = Handler(Looper.getMainLooper())

    private data class Category(val channel: String, val label: String, val id: Int)
    private val categories = mapOf(
        RECEIPT to Category(CLIP_CHANNEL, "クリップボード受信", 3),
        APPROVAL to Category("clipboard_approval", "転送の確認依頼", 4),
        EXCLUDED to Category("clipboard_excluded", "個人情報・機密情報の除外", 5),
        ERROR to Category("sync_error", "エラー", 6),
        REGISTRATION to Category("registration", "登録依頼", 7)
    )

    // Identifiers invalidate old buttons without putting authority, names,
    // paths or clipboard data in broadcasts. Process death invalidates all.
    private data class ActionTarget<T>(val value: T, val deadline: Long) {
        val id: String = UUID.randomUUID().toString()
        fun matches(key: String) = id == key && SystemClock.elapsedRealtime() < deadline
    }
    private var approval: ActionTarget<String>? = null
    private var receipt: ActionTarget<Long>? = null
    @JvmStatic private external fun nativeDecide(token: String, accept: Boolean)

    @Volatile private var flags = -1
    // Apply only after native settings have loaded, including on a cold boot.
    @Volatile var autoCopy = false
        private set

    private fun preferences(context: Context) = context.getSharedPreferences("sync", Context.MODE_PRIVATE)

    fun enabled(context: Context, kind: Int): Boolean {
        // A newly started foreground service must post before Rust has loaded.
        val value = flags.takeIf { it >= 0 } ?: preferences(context).getInt("notice_mask", 127)
        return value and kind != 0
    }

    fun configure(context: Context, mask: Int, automatic: Boolean) {
        val starting = flags < 0
        flags = mask
        autoCopy = automatic
        preferences(context).edit { putInt("notice_mask", mask) }
        main.post {
            val manager = context.getSystemService(NotificationManager::class.java)
            runCatching { ensureChannels(manager) }
            if (starting) reset(context)
            for (kind in categories.keys) {
                if (!enabled(context, kind)) cancel(context, kind)
            }
            SyncService.refreshDisplay(context)
        }
    }

    fun ensureChannels(manager: NotificationManager) {
        val low = NotificationManager.IMPORTANCE_LOW
        val channels = mutableListOf(
            NotificationChannel(SYNC_CHANNEL, "接続状況と常駐通知", low),
            NotificationChannel(PROGRESS_CHANNEL, "転送進捗", low)
        )
        for ((kind, category) in categories) {
            val level = if (kind == RECEIPT || kind == EXCLUDED) low else NotificationManager.IMPORTANCE_DEFAULT
            channels.add(NotificationChannel(category.channel, category.label, level))
        }
        manager.createNotificationChannels(channels)
    }

    fun blocked(manager: NotificationManager, channel: String): Boolean =
        manager.getNotificationChannel(channel)?.importance == NotificationManager.IMPORTANCE_NONE

    private fun cancel(context: Context, kind: Int) {
        if (kind == RECEIPT) receipt = null
        if (kind == APPROVAL) approval = null
        val category = categories[kind] ?: return
        runCatching { context.getSystemService(NotificationManager::class.java).cancel(category.id) }
    }

    fun reset(context: Context) {
        cancel(context, RECEIPT)
        cancel(context, APPROVAL)
        cancel(context, REGISTRATION)
    }

    private fun action(context: Context, key: String, type: String, label: String): Notification.Action {
        val intent = Intent(context, NoticeActionReceiver::class.java).setAction(type).setIdentifier(key)
        val target = PendingIntent.getBroadcast(context, 0, intent, PendingIntent.FLAG_IMMUTABLE)
        return Notification.Action.Builder(null, label, target).apply {
            if (Build.VERSION.SDK_INT >= 31) setAuthenticationRequired(true)
        }.build()
    }

    private fun post(context: Context, kind: Int, text: String, timeout: Long,
                     decorate: Notification.Builder.() -> Unit = {}) {
        val category = categories[kind] ?: return
        if (!enabled(context, kind) || text.isEmpty()) {
            cancel(context, kind)
            return
        }
        if (Build.VERSION.SDK_INT >= 33 &&
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) return
        val manager = context.getSystemService(NotificationManager::class.java)
        runCatching {
            if (!manager.areNotificationsEnabled() || blocked(manager, category.channel)) return
            val open = PendingIntent.getActivity(context, category.id, Intent(context, MainActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP), PendingIntent.FLAG_IMMUTABLE)
            val notification = Notification.Builder(context, category.channel)
                .setSmallIcon(R.drawable.ic_sync_notification)
                .setContentTitle("N2K · " + category.label)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setContentText(text)
                .setStyle(Notification.BigTextStyle().bigText(text))
                .setOnlyAlertOnce(true).setAutoCancel(kind != APPROVAL)
                .setTimeoutAfter(timeout).setContentIntent(open)
                .apply {
                    // Open the in-app review. A notification never grants access.
                    if (kind == REGISTRATION) addAction(Notification.Action.Builder(null, "依頼を確認", open).build())
                }
                .apply(decorate).build()
            manager.notify(category.id, notification)
        }
    }

    fun message(context: Context, kind: Int, text: String) {
        main.post { post(context, kind, text, if (kind == REGISTRATION) 180_000 else 90_000) }
    }

    fun approval(context: Context, token: String, peer: String, sending: Boolean, bytes: Long, count: Int) {
        val deadline = SystemClock.elapsedRealtime() + 90_000
        main.post {
            if (token.isEmpty() || !enabled(context, APPROVAL)) {
                cancel(context, APPROVAL)
                return@post
            }
            val request = ActionTarget(token, deadline)
            approval = request
            val direction = if (sending) "送信" else "受信"
            val size = Formatter.formatShortFileSize(context, bytes)
            val device = if (peer.isEmpty()) "" else " · $peer"
            post(context, APPROVAL, "$direction · $count 項目 · $size$device", 90_000) {
                addAction(action(context, request.id, REJECT, "拒否"))
                addAction(action(context, request.id, ACCEPT, "転送を許可"))
            }
        }
    }

    enum class CopyState { WAITING, ORIGINAL, ZIP }

    fun receipt(context: Context, serial: Long, text: String, folders: Boolean, state: CopyState) {
        if (!enabled(context, RECEIPT)) return
        val target = ActionTarget(serial, SystemClock.elapsedRealtime() + 120_000)
        receipt = target
        post(context, RECEIPT, text, 120_000) {
            if (state != CopyState.ORIGINAL) {
                val label = if (state == CopyState.ZIP) "元の形式でコピー" else "コピー"
                addAction(action(context, target.id, COPY, label))
            }
            if (folders && state != CopyState.ZIP) addAction(action(context, target.id, ZIP, "ZIPとしてコピー"))
        }
    }

    fun withdraw(context: Context, serial: Long) {
        if (receipt?.value == serial) cancel(context, RECEIPT)
    }

    fun dispatch(context: Context, intent: Intent, retry: Int = 0) {
        val key = intent.identifier ?: return
        // API 30 lacks setAuthenticationRequired. Also recheck on 31+ in
        // case the screen locked between authentication and this call.
        val lock = context.getSystemService(KeyguardManager::class.java)
        if (lock.isDeviceLocked || lock.isKeyguardLocked) {
            // System UI can deliver an authenticated action while the
            // keyguard's dismissal animation is still running. Never act
            // until both lock checks pass. API 30 requires a fresh tap.
            if (Build.VERSION.SDK_INT >= 31 && retry < 10) {
                main.postDelayed({ dispatch(context, intent, retry + 1) }, 100)
            }
            return
        }
        when (intent.action) {
            ACCEPT, REJECT -> {
                val current = approval?.takeIf { it.matches(key) } ?: return
                if (!enabled(context, APPROVAL)) return
                cancel(context, APPROVAL)
                nativeDecide(current.value, intent.action == ACCEPT)
            }
            COPY, ZIP -> {
                val current = receipt?.takeIf { it.matches(key) } ?: return
                if (!enabled(context, RECEIPT)) return
                ClipboardBridge.copyReceived(context, current.value, intent.action == ZIP)
            }
        }
    }
}

class NoticeActionReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        Notices.dispatch(context.applicationContext, intent)
    }
}
