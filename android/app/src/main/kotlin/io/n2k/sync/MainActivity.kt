package io.n2k.sync

import android.Manifest
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.drawable.LayerDrawable
import android.hardware.usb.UsbManager
import android.os.Build
import android.os.Bundle
import android.provider.DocumentsContract
import android.provider.Settings
import android.view.Gravity
import android.view.WindowManager
import android.webkit.WebView
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.core.content.edit
import androidx.core.graphics.drawable.toDrawable
import androidx.core.net.toUri
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import dev.dioxus.main.WryActivity

class MainActivity : WryActivity() {
    private val device by lazy { AndroidDevice(applicationContext) }
    private val permissionAction by lazy { "$packageName.USB_PERMISSION" }
    private val permissions by lazy { getSharedPreferences("permissions", MODE_PRIVATE) }
    private val themePrefs by lazy { getSharedPreferences("display", MODE_PRIVATE) }
    private val askPermissions = registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
        nativeEvent(RESUMED)
        wakeRenderer()
    }
    @Volatile private var resumed = false
    private var pendingResident: Boolean? = null
    private val clips = ClipboardBridge(this)
    private external fun nativeResident(): Boolean
    fun shareClip(serial: Long) = runOnUiThread { clips.share(serial) }
    fun sendClipFolder() = runOnUiThread { clips.sendFolder() }
    fun saveClip(serial: Long) = runOnUiThread { clips.save(serial) }
    fun notificationSettings() = runOnUiThread {
        runCatching {
            startActivity(Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
                .putExtra(Settings.EXTRA_APP_PACKAGE, packageName))
        }.onFailure { Toast.makeText(this, "通知設定を開けなかった", Toast.LENGTH_SHORT).show() }
        Unit
    }
    private var view: WebView? = null
    internal var dark = false
        private set
    private val selectFolder = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val intent = result.data?.takeIf { result.resultCode == RESULT_OK }
        device.folderResult(intent?.data, intent?.flags ?: 0)
        publishSelection()
    }
    private var usbDenied = false

    private external fun nativeInit()
    private external fun nativeEvent(event: Int)

    companion object {
        private const val RESUMED = 1
        private const val BACK = 2
        private const val DETACHED = 3
        private const val DESTROYED = 4
        private const val ATTACHED = 5
        private const val DRAIN_EVENTS = 6
        private const val FOLDER_RESULT = 7
    }

    private val receiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            when (intent.action) {
                SyncService.CHANGED -> {
                    nativeEvent(RESUMED)
                    wakeRenderer()
                }
                permissionAction -> synchronized(this@MainActivity) {
                    // Trust UsbManager, never data supplied by an intent.
                    usbDenied = !device.hasUsbPermission()
                    ScannerBridge.usbPermissionPending = false
                }
                UsbManager.ACTION_USB_ACCESSORY_DETACHED -> {
                    synchronized(this@MainActivity) {
                        ScannerBridge.usbPermissionPending = false
                        usbDenied = false
                    }
                    nativeEvent(DETACHED)
                }
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        nativeInit()
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) clips.intent(intent)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        applyTheme()
        ContextCompat.registerReceiver(this, receiver, IntentFilter().apply {
            addAction(permissionAction)
            addAction(UsbManager.ACTION_USB_ACCESSORY_DETACHED)
            addAction(SyncService.CHANGED)
        }, ContextCompat.RECEIVER_NOT_EXPORTED)
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() = nativeEvent(BACK)
        })
    }

    override fun onWebViewCreate(webView: WebView) {
        webView.settings.allowFileAccess = false
        webView.settings.allowContentAccess = false
        webView.settings.setGeolocationEnabled(false)
        view = webView
        val content = findViewById<android.view.View>(android.R.id.content)
        ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
            val safe = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
            val keyboard = insets.getInsets(WindowInsetsCompat.Type.ime())
            val tab = getColor(if (dark) R.color.tab_dark else R.color.tab_light)
            view.background = LayerDrawable(arrayOf(tab.toDrawable())).apply {
                setLayerGravity(0, Gravity.BOTTOM or Gravity.FILL_HORIZONTAL)
                setLayerHeight(0, safe.bottom)
            }
            view.setPadding(safe.left, safe.top, safe.right, maxOf(safe.bottom, keyboard.bottom))
            WindowInsetsCompat.CONSUMED
        }
        applyTheme()
    }

    private fun applyTheme() {
        dark = when (themePrefs.getString("theme", "auto")) {
            "light" -> false
            "dark" -> true
            else -> device.dark
        }
        val surface = getColor(if (dark) R.color.surface_dark else R.color.surface_light)
        window.setBackgroundDrawable(surface.toDrawable())
        view?.setBackgroundColor(surface)
        WindowInsetsControllerCompat(window, window.decorView).apply {
            isAppearanceLightStatusBars = !dark
            isAppearanceLightNavigationBars = !dark
        }
        ViewCompat.requestApplyInsets(window.decorView)
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        applyTheme()
        nativeEvent(RESUMED)
        wakeRenderer()
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        pendingResident?.let { setResident(it) }
        SyncService.refreshNotification(this)
        nativeEvent(RESUMED)
        wakeRenderer()
    }

    override fun onPause() {
        resumed = false
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        clips.focus(hasFocus)
        if (hasFocus) wakeRenderer()
    }

    private fun wakeRenderer() {
        // A Tao wake can coincide with a lifecycle event on Android's looper.
        // Drain queued UI work once more after the foreground transition.
        window.decorView.postOnAnimationDelayed({
            if (!isDestroyed) nativeEvent(DRAIN_EVENTS)
        }, 64)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        clips.intent(intent)
        if (intent.action == UsbManager.ACTION_USB_ACCESSORY_ATTACHED && device.accessory() != null) {
            nativeEvent(ATTACHED)
        }
    }

    override fun onDestroy() {
        clips.focus(false)
        unregisterReceiver(receiver)
        ScannerBridge.usbPermissionPending = false
        val old = view
        view = null
        nativeEvent(DESTROYED)
        super.onDestroy()
        // The service can keep the process alive after the task is removed.
        // Release this window's WebView once Wry has detached from it.
        old?.let {
            (it.parent as? android.view.ViewGroup)?.removeView(it)
            it.destroy()
        }
    }

    // Called by Rust through JNI. No Javascript interface is exposed to the WebView.
    fun scanStart() {
        synchronized(this) { usbDenied = false }
        ScannerBridge.start(this)
    }

    fun setThemeMode(mode: String) = runOnUiThread {
        if (isDestroyed || mode !in setOf("auto", "light", "dark")) return@runOnUiThread
        themePrefs.edit { putString("theme", mode) }
        applyTheme()
    }

    fun setResident(enabled: Boolean) = runOnUiThread {
        // A stale UI callback can outlive a stop from the notification.
        pendingResident = null
        if (isDestroyed || enabled != nativeResident()) return@runOnUiThread
        pendingResident = if (resumed) null else enabled
        if (isDestroyed || (enabled && !resumed)) return@runOnUiThread
        SyncService.setEnabled(this, enabled)
        if (!resumed) return@runOnUiThread
        // Only a visible activity asks, once. Denying notifications does not
        // prevent automatic or manual transfers from running.
        val requests = mutableListOf<String>()
        if (enabled && Build.VERSION.SDK_INT >= 37 && !device.lan && !permissions.getBoolean("lan", false)) {
            permissions.edit { putBoolean("lan", true) }
            requests.add(Manifest.permission.ACCESS_LOCAL_NETWORK)
        }
        if (Build.VERSION.SDK_INT >= 33 && !permissions.getBoolean("notifications", false) &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            permissions.edit { putBoolean("notifications", true) }
            requests.add(Manifest.permission.POST_NOTIFICATIONS)
        }
        if (requests.isNotEmpty()) askPermissions.launch(requests.toTypedArray())
    }

    fun requestLan() = runOnUiThread {
        if (resumed && Build.VERSION.SDK_INT >= 37 && !device.lan) {
            if (permissions.getBoolean("lan", false) &&
                !shouldShowRequestPermissionRationale(Manifest.permission.ACCESS_LOCAL_NETWORK)) {
                openSettings(Settings.ACTION_APPLICATION_DETAILS_SETTINGS)
            } else {
                permissions.edit { putBoolean("lan", true) }
                askPermissions.launch(arrayOf(Manifest.permission.ACCESS_LOCAL_NETWORK))
            }
        }
    }

    private fun openSettings(action: String) {
        val target = Intent(action, "package:$packageName".toUri())
        if (runCatching { startActivity(target) }.isFailure) {
            runCatching { startActivity(Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION)) }
        }
    }

    fun storageSettings() = runOnUiThread {
        openSettings(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION)
    }

    private fun publishSelection() {
        nativeEvent(FOLDER_RESULT)
        wakeRenderer()
    }

    fun chooseInbox() = openFolderPicker("", SharedInbox.DOCUMENTS)

    fun chooseFolder(current: String) = openFolderPicker(current,
        if (device.inboxAuthorized()) SharedInbox.ROOT else SharedInbox.DOCUMENTS)

    private fun openFolderPicker(current: String, defaultId: String) = runOnUiThread {
        try {
            val initial = if (current.isEmpty()) {
                DocumentsContract.buildDocumentUri(DocumentTree.STORAGE, defaultId)
            } else {
                val tree = current.toUri()
                DocumentsContract.buildDocumentUriUsingTree(tree, DocumentTree.documentId(tree))
            }
            selectFolder.launch(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).apply {
                putExtra(Intent.EXTRA_LOCAL_ONLY, true)
                putExtra(DocumentsContract.EXTRA_INITIAL_URI, initial)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                    Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or Intent.FLAG_GRANT_PREFIX_URI_PERMISSION)
            })
        } catch (_: Exception) {
            device.folderResult(null, 0, "Android のフォルダー選択画面を開けない。")
            publishSelection()
        }
    }

    fun minimize() = runOnUiThread { moveTaskToBack(true) }

    fun openFolder(path: String, grant: String) {
        val folderIntent = device.folderIntent(path, grant)
        runOnUiThread {
            if (!resumed || isDestroyed) return@runOnUiThread
            try {
                startActivity(folderIntent)
            } catch (_: Exception) {
                Toast.makeText(this, "この場所に対応するファイル管理アプリを開けない。", Toast.LENGTH_LONG).show()
            }
        }
    }

    fun keepScreen(active: Boolean) = runOnUiThread {
        if (active) window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        else window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
    }

    @Synchronized
    fun openUsb(): Int = device.openUsb request@{ usb, accessory ->
        if (ScannerBridge.usbPermissionPending) return@request -2
        if (usbDenied || !(resumed || ScannerBridge.canRequestUsb)) return@request -3
        val action = Intent(permissionAction).setPackage(packageName)
        val pending = PendingIntent.getBroadcast(
            this, 0, action, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        ScannerBridge.usbPermissionPending = true
        try {
            usb.requestPermission(accessory, pending)
            -2
        } catch (_: Exception) {
            ScannerBridge.usbPermissionPending = false
            -3
        }
    }
}
