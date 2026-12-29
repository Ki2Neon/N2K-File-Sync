package io.n2k.sync

import android.app.Activity
import android.content.Intent
import android.os.Handler
import android.os.Looper
import java.lang.ref.WeakReference

/**
 * JNI step numbers belong to the native pairing worker. All transitions are
 * serialized on the UI thread, including results from the image analyzer.
 * A second image is never accepted while Rust is opening the connection.
 */
object ScannerBridge {
    const val FIRST = 0
    const val CONNECTING = 1
    const val SECOND = 2
    const val CONFIRMING = 3
    const val PAIRED = 4
    const val ERROR = 5
    const val CANCELLED = 6
    // Both QR codes were verified. The registration is still in progress
    // and the main screen now owns any further decisions or cancellation.
    const val CONTINUE_IN_APP = 7

    private val main = Handler(Looper.getMainLooper())
    private var scanner = WeakReference<ScannerActivity>(null)
    private var session = 0L
    @Volatile private var step = CANCELLED
    @Volatile private var visible = false
    @Volatile internal var usbPermissionPending = false
    private var detail = ""

    internal val canRequestUsb: Boolean get() = visible && step == CONNECTING

    internal fun visibilityChanged(activity: ScannerActivity, resumed: Boolean) {
        if (scanner.get() === activity) visible = resumed
    }

    private external fun nativeScan(value: String)

    fun start(activity: Activity) = activity.runOnUiThread {
        if (step < PAIRED) return@runOnUiThread
        session++
        visible = false
        scanner.clear()
        step = FIRST
        detail = ""
        try {
            check(!activity.isDestroyed && !activity.isFinishing)
            // MainActivity is singleInstance. No QR data belongs in an Intent.
            activity.startActivity(Intent(activity, ScannerActivity::class.java)
                .putExtra("session", session))
        } catch (_: Exception) {
            step = CANCELLED
            nativeScan("")
        }
    }

    fun state(step: Int, message: String) {
        main.post {
            val current = this.step
            if (current >= PAIRED || step !in FIRST..CONTINUE_IN_APP) return@post
            if (step < PAIRED && step != FIRST && step < current) return@post
            if (step == SECOND && current !in CONNECTING..SECOND) return@post
            if ((step == PAIRED || step == CONTINUE_IN_APP) && current != CONFIRMING) return@post
            transition(step, message)
        }
    }

    private fun transition(next: Int, message: String) {
        step = next
        detail = message.take(160)
        scanner.get()?.render(next, detail)
    }

    internal fun attach(activity: ScannerActivity) {
        if (step == CANCELLED || step == CONTINUE_IN_APP ||
            activity.intent.getLongExtra("session", -1) != session) {
            activity.finish()
            return
        }
        scanner = WeakReference(activity)
        activity.render(step, detail)
    }

    internal fun detach(activity: ScannerActivity) {
        if (scanner.get() !== activity) return
        visible = false
        scanner.clear()
        if (!activity.isChangingConfigurations && step < PAIRED) {
            step = CANCELLED
            nativeScan("")
        }
    }

    internal fun stop(activity: ScannerActivity, error: String? = null) {
        if (scanner.get() !== activity || step >= PAIRED) return
        transition(if (error == null) CANCELLED else ERROR, error.orEmpty())
        nativeScan("")
    }

    internal fun decoded(activity: ScannerActivity, observed: Int, value: String) {
        if (scanner.get() !== activity || observed != step || step != FIRST && step != SECOND) return
        if (step == SECOND && value.startsWith("N2K1:")) return
        val prefix = if (step == FIRST) "N2K1:" else "N2K2:"
        if (!value.startsWith(prefix) || value.length !in 6..768 || value.any { it.code !in 32..126 }) {
            activity.showHint(if (step == FIRST) "接続用の QR コードを映す" else "確認用の QR コードを映す")
            return
        }
        transition(if (step == FIRST) CONNECTING else CONFIRMING, "")
        nativeScan(value)
    }
}
