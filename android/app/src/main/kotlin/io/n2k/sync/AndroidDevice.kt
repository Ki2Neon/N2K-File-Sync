package io.n2k.sync

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.storage.StorageManager
import android.provider.DocumentsContract
import androidx.core.net.toUri
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/** Shared by the activity and a service started without an activity after boot. */
internal class AndroidDevice(private val app: Context) {
    private val usb = app.getSystemService(UsbManager::class.java)

    val dark: Boolean get() = app.resources.configuration.uiMode and
        Configuration.UI_MODE_NIGHT_MASK == Configuration.UI_MODE_NIGHT_YES

    val lan: Boolean get() = Build.VERSION.SDK_INT < 37 ||
        app.checkSelfPermission(Manifest.permission.ACCESS_LOCAL_NETWORK) == PackageManager.PERMISSION_GRANTED

    fun accessory(): UsbAccessory? = usb?.accessoryList?.firstOrNull {
        it.manufacturer == "N2K" && it.model == "N2K Sync"
    }

    fun hasUsbPermission(): Boolean = accessory()?.let { usb.hasPermission(it) } == true

    @Suppress("DEPRECATION")
    fun platformInfo(): String {
        val base = app.externalMediaDirs.firstOrNull() ?: app.getExternalFilesDir(null) ?: app.filesDir
        return JSONObject()
            .put("state", File(app.noBackupFilesDir, "n2k").absolutePath)
            .put("inbox", File(base, "Sync").absolutePath)
            .put("shared", Environment.getExternalStorageDirectory().absolutePath)
            .put("device", Build.MODEL)
            .put("all_files", Environment.isExternalStorageManager())
            .put("lan", lan)
            .put("usb", accessory() != null)
            .put("dark", dark)
            .put("resident", SyncService.running)
            .put("resident_error", SyncService.status(app))
            .toString()
    }

    fun folderLabel(uri: String): String = DocumentTree.label(app.contentResolver, uri.toUri())

    // Only for comparing local targets. Opening a file must still go through SAF.
    fun treePath(uri: String): String {
        val tree = uri.toUri()
        DocumentTree.checkUri(tree)
        val id = DocumentsContract.getTreeDocumentId(tree)
        val key = id.substringBefore(':')
        val root = app.getSystemService(StorageManager::class.java).storageVolumes
            .firstOrNull { if (key == "primary") it.isPrimary else it.uuid.equals(key, true) }
            ?.directory
        if (root == null && key != "primary" && key.matches(Regex("[a-zA-Z0-9-]+"))) {
            // A removed SD card still has a volume-specific document ID.
            // Keep its comparisons separate from mounted absolute paths so
            // unrelated registrations remain possible. Never open this as a file.
            return "volume:$key/${id.substringAfter(':')}"
        }
        check(root != null && root.isAbsolute) { "保存先のストレージに接続してからやり直す。" }
        return File(root, id.substringAfter(':')).absolutePath
    }

    fun openTree(uri: String) = DocumentTree(app, uri.toUri())

    fun folderMonitor() = DocumentMonitor(app)

    fun folderIntent(path: String, grant: String): Intent {
        val id = if (grant.isNotEmpty()) {
            val tree = grant.toUri()
            DocumentTree.label(app.contentResolver, tree)
            DocumentsContract.getTreeDocumentId(tree)
        } else {
            val folder = File(path).canonicalFile
            check(folder.isDirectory) { "フォルダーが見つからない。" }
            val volume = app.getSystemService(StorageManager::class.java).getStorageVolume(folder)
            val root = volume?.directory?.canonicalFile
            check(volume != null && root != null && folder.toPath().startsWith(root.toPath())) {
                "ファイル管理アプリから開けない保存場所。"
            }
            val key = if (volume.isPrimary) "primary" else checkNotNull(volume.uuid)
            "$key:${folder.relativeTo(root).invariantSeparatorsPath}"
        }
        // Address the folder in the system file manager. Never hand another
        // app the persisted tree grant, a write permission or a file:// URI.
        return Intent(Intent.ACTION_VIEW).setDataAndType(
            DocumentsContract.buildDocumentUri(DocumentTree.STORAGE, id),
            DocumentsContract.Document.MIME_TYPE_DIR
        )
    }

    // Protect each new grant from the moment it is acquired until Rust finishes
    // registering it. A second selection of the same URI owns a separate hold.
    fun folderResult(uri: Uri?, flags: Int, error: String? = null) {
        synchronized(folderResults) {
            val reply = JSONObject()
            if (error != null) reply.put("error", error)
            if (uri != null) {
                try {
                    val both = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                    require(flags and both == both) { "読み書きを許可できるフォルダーを選ぶ。" }
                    DocumentTree.checkUri(uri)
                    app.contentResolver.takePersistableUriPermission(uri, both)
                    heldFolders.add(uri.toString())
                    reply.put("uri", uri.toString())
                } catch (e: IllegalArgumentException) {
                    reply.put("error", e.message ?: "この場所は選択できない。")
                } catch (_: Exception) {
                    reply.put("error", "このフォルダーへのアクセスを保存できない。別の場所を選ぶ。")
                }
            }
            folderResults.addLast(reply.toString())
        }
    }

    fun takeFolderResult(): String = synchronized(folderResults) {
        folderResults.removeFirstOrNull().orEmpty()
    }

    fun finishFolder(uri: String) {
        synchronized(folderResults) { heldFolders.remove(uri) }
    }

    fun retainFolders(json: String) {
        val list = JSONArray(json)
        val saved = (0 until list.length()).map { list.get(it) as String }.toSet()
        val resolver = app.contentResolver
        synchronized(folderResults) {
            for (grant in resolver.persistedUriPermissions) {
                val uri = grant.uri
                if (uri.authority != DocumentTree.STORAGE || !DocumentsContract.isTreeUri(uri) ||
                    uri.toString() in saved || uri.toString() in heldFolders) continue
                val read = if (grant.isReadPermission) Intent.FLAG_GRANT_READ_URI_PERMISSION else 0
                val write = if (grant.isWritePermission) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0
                resolver.releasePersistableUriPermission(uri, read or write)
            }
        }
    }

    fun scanState(step: Int, message: String) = ScannerBridge.state(step, message)

    // Only the visible activity can supply a permission request. The service
    // can open an already authorized accessory, never a system dialog.
    @JvmOverloads
    fun openUsb(request: ((UsbManager, UsbAccessory) -> Int)? = null): Int {
        val device = accessory() ?: return -1
        if (!usb.hasPermission(device)) return request?.invoke(usb, device) ?: -3
        return usb.openAccessory(device)?.use { it.detachFd() } ?: -4
    }

    // Rust calls this only for the Wi-Fi routing option. Never bind the process.
    @Suppress("DEPRECATION")
    fun bindWifi(fd: Int): Boolean = runCatching {
        if (!lan) return false
        val cm = app.getSystemService(ConnectivityManager::class.java)
        val wifi = cm.allNetworks.firstOrNull { network ->
            val caps = cm.getNetworkCapabilities(network)
            caps?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
        } ?: return false
        ParcelFileDescriptor.fromFd(fd).use { wifi.bindSocket(it.fileDescriptor) }
        requestWifi(cm)
        true
    }.getOrDefault(false)

    companion object {
        // The picker can trigger Activity recreation before the result is consumed.
        private val folderResults = ArrayDeque<String>()
        private val heldFolders = mutableListOf<String>()
        private var activeWifi: ConnectivityManager.NetworkCallback? = null

        // Keep a requested local Wi-Fi link available to the paired computer
        // even if another network provides Internet. One request per service.
        @Synchronized
        private fun requestWifi(cm: ConnectivityManager) {
            if (!SyncService.running || activeWifi != null) return
            val request = NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
                .build()
            val callback = object : ConnectivityManager.NetworkCallback() {}
            cm.requestNetwork(request, callback)
            activeWifi = callback
        }

        @Synchronized
        fun releaseWifi(app: Context) {
            val callback = activeWifi ?: return
            activeWifi = null
            runCatching { app.getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(callback) }
        }
    }
}
