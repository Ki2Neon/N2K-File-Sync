package io.n2k.sync

import android.app.Activity
import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Bundle
import android.os.FileObserver
import com.google.zxing.RGBLuminanceSource
import java.io.File
import java.util.concurrent.Executors

/**
 * Debug-only integration fixture. While ScannerActivity is resumed, adb run-as
 * can write one PNG into the private cache. No commands or raw QR text cross
 * an Android intent. The normal decoder and pairing state machine handle it.
 */
class ScannerFrameSource : ContentProvider(), Application.ActivityLifecycleCallbacks {
    private val worker = Executors.newSingleThreadExecutor()
    private var watch: FileObserver? = null

    override fun onCreate(): Boolean {
        val app = context?.applicationContext as? Application ?: return false
        app.registerActivityLifecycleCallbacks(this)
        return true
    }

    override fun onActivityResumed(activity: Activity) {
        if (activity !is ScannerActivity) return
        val image = File(activity.cacheDir, "n2k-qr-frame.png")
        image.delete()
        watch = object : FileObserver(activity.cacheDir, CLOSE_WRITE or MOVED_TO) {
            override fun onEvent(event: Int, path: String?) {
                if (path != image.name) return
                val observed = activity.phase
                worker.execute {
                    val frame = read(image) ?: return@execute
                    activity.runOnUiThread {
                        if (watch === this) activity.frame(observed, frame)
                    }
                }
            }
        }.also { it.startWatching() }
    }

    private fun read(file: File): ScanOutcome? {
        val data = try {
            if (file.length() !in 1..4_194_304L) return null
            file.readBytes()
        } catch (_: java.io.IOException) {
            return null
        } finally {
            file.delete()
        }
        val options = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(data, 0, data.size, options)
        val width = options.outWidth
        val height = options.outHeight
        if (width !in 1..2048 || height !in 1..2048 || options.outMimeType != "image/png") return null
        val bitmap = BitmapFactory.decodeByteArray(data, 0, data.size) ?: return null
        val pixels = IntArray(width * height)
        bitmap.getPixels(pixels, 0, width, 0, 0, width, height)
        bitmap.recycle()
        return ScanDecoder().decode(RGBLuminanceSource(width, height, pixels))
    }

    override fun onActivityPaused(activity: Activity) {
        if (activity !is ScannerActivity) return
        watch?.stopWatching()
        watch = null
    }

    override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) = Unit
    override fun onActivityStarted(activity: Activity) = Unit
    override fun onActivityStopped(activity: Activity) = Unit
    override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) = Unit
    override fun onActivityDestroyed(activity: Activity) = Unit

    override fun query(uri: Uri, columns: Array<out String>?, where: String?, args: Array<out String>?, order: String?): Cursor? = null
    override fun getType(uri: Uri): String? = null
    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun update(uri: Uri, values: ContentValues?, where: String?, args: Array<out String>?) = 0
    override fun delete(uri: Uri, where: String?, args: Array<out String>?) = 0
}
