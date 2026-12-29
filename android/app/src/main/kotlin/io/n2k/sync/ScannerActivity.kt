package io.n2k.sync

import android.Manifest
import android.content.pm.PackageManager
import android.os.Bundle
import android.view.WindowManager
import androidx.activity.OnBackPressedCallback
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.WindowCompat
import androidx.lifecycle.Lifecycle

/** One foreground-only camera session for the two QR challenges. */
class ScannerActivity : AppCompatActivity() {
    private lateinit var screen: ScanScreen
    private var camera: ScanCamera? = null
    private var explainingPermission = false
    private var started = false
    @Volatile internal var phase = ScannerBridge.FIRST
        private set

    private val askCamera = registerForActivityResult(ActivityResultContracts.RequestPermission()) { allowed ->
        explainingPermission = false
        if (allowed) openCamera()
        else fail("アプリの設定で N2K にカメラの使用を許可する。")
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        screen = ScanScreen(this, ::cancel)
        setContentView(screen.root)
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() = cancel()
        })
        ScannerBridge.attach(this)
        if (isFinishing || phase >= ScannerBridge.PAIRED) return
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
            openCamera()
        } else {
            explainingPermission = true
            askCamera.launch(Manifest.permission.CAMERA)
        }
    }

    private fun openCamera() {
        if (camera != null || isFinishing || isDestroyed || phase >= ScannerBridge.PAIRED) return
        camera = ScanCamera(this, screen).also { it.open() }
    }

    override fun onStart() {
        super.onStart()
        started = true
    }

    override fun onResume() {
        super.onResume()
        ScannerBridge.visibilityChanged(this, true)
    }

    override fun onPause() {
        ScannerBridge.visibilityChanged(this, false)
        super.onPause()
    }

    override fun onStop() {
        started = false
        // Android can put the scanner behind the accessory permission dialog
        // between the first and second QR scans. Keep that session alive.
        val askingUsb = phase == ScannerBridge.CONNECTING && ScannerBridge.usbPermissionPending
        if (!isChangingConfigurations && !explainingPermission && !askingUsb && phase < ScannerBridge.PAIRED) cancel()
        super.onStop()
    }

    override fun onDestroy() {
        camera?.close()
        camera = null
        ScannerBridge.detach(this)
        super.onDestroy()
    }

    private fun cancel() {
        ScannerBridge.stop(this)
        finish()
    }

    internal fun fail(message: String) {
        if (!isFinishing && !isDestroyed) ScannerBridge.stop(this, message)
    }

    internal fun showHint(message: String) = screen.hint(message)

    internal fun frame(observed: Int, outcome: ScanOutcome) {
        if (!started || isFinishing || phase != observed ||
            !lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)) return
        screen.tracking(outcome.points)
        outcome.text?.let { ScannerBridge.decoded(this, observed, it) }
    }

    internal fun render(next: Int, detail: String) {
        if (isFinishing || isDestroyed) return
        val changed = phase != next
        phase = next
        if (next == ScannerBridge.CANCELLED || next == ScannerBridge.CONTINUE_IN_APP) {
            camera?.close()
            camera = null
            finish()
            return
        }
        screen.render(next, detail, changed)
        if (next >= ScannerBridge.PAIRED) {
            camera?.close()
            camera = null
            screen.root.postDelayed({
                if (!isFinishing && !isDestroyed) finish()
            }, if (next == ScannerBridge.PAIRED) 900L else 3000L)
        }
    }
}
