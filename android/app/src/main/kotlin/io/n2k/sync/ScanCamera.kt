package io.n2k.sync

import android.os.SystemClock
import android.util.Size
import android.view.GestureDetector
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import androidx.camera.core.Camera
import androidx.camera.core.CameraSelector
import androidx.camera.core.FocusMeteringAction
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.core.TorchState
import androidx.camera.core.UseCaseGroup
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.core.content.ContextCompat
import java.util.concurrent.Executors

internal class ScanCamera(
    private val owner: ScannerActivity,
    private val screen: ScanScreen
) {
    private val main = ContextCompat.getMainExecutor(owner)
    private val analysisThread = Executors.newSingleThreadExecutor()
    private val decoder = ScanDecoder()
    private val preview = Preview.Builder().build()
    private val analysis = ImageAnalysis.Builder()
        .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
        .setResolutionSelector(ResolutionSelector.Builder().setResolutionStrategy(
            ResolutionStrategy(Size(1280, 960), ResolutionStrategy.FALLBACK_RULE_CLOSEST_LOWER_THEN_HIGHER)
        ).build())
        .build()
    private var provider: ProcessCameraProvider? = null
    private var camera: Camera? = null
    private var lastFrame = 0L
    @Volatile private var closed = false

    fun open() {
        // A shared ViewPort keeps the finder and the analyzed image centered together.
        screen.preview.post {
            if (closed) return@post
            val ready = ProcessCameraProvider.getInstance(owner)
            ready.addListener({
                if (!closed) {
                    try {
                        bind(ready.get())
                    } catch (_: Exception) {
                        owner.fail("カメラを起動できない。他のカメラアプリを閉じて再試行。")
                    }
                }
            }, main)
        }
    }

    private fun bind(cameras: ProcessCameraProvider) {
        provider = cameras
        val back = cameras.hasCamera(CameraSelector.DEFAULT_BACK_CAMERA)
        val selector = if (back) CameraSelector.DEFAULT_BACK_CAMERA else CameraSelector.DEFAULT_FRONT_CAMERA
        if (!cameras.hasCamera(selector)) {
            owner.fail("この端末で使用できるカメラが見つからない。")
            return
        }
        preview.setSurfaceProvider(screen.preview.surfaceProvider)
        analysis.setAnalyzer(analysisThread) { analyze(it, !back) }
        val group = UseCaseGroup.Builder()
            .setViewPort(checkNotNull(screen.preview.viewPort))
            .addUseCase(preview).addUseCase(analysis).build()
        val bound = cameras.bindToLifecycle(owner, selector, group)
        camera = bound
        val info = bound.cameraInfo
        info.cameraState.observe(owner) { state ->
            if (!closed && state.error != null) owner.fail("カメラの使用を続けられない。接続をやり直す。")
        }
        if (closed) return
        info.zoomState.observe(owner) { state ->
            if (!closed) screen.zoom(state.zoomRatio, state.maxZoomRatio)
        }
        info.torchState.observe(owner) { state ->
            if (!closed) screen.torch(info.hasFlashUnit(), state == TorchState.ON)
        }
        screen.onTorch = {
            if (!closed && info.hasFlashUnit()) bound.cameraControl.enableTorch(info.torchState.value != TorchState.ON)
        }
        screen.onZoom = { ratio -> setZoom(bound, ratio) }
        gestures(bound)
    }

    private fun setZoom(bound: Camera, ratio: Float) {
        val range = bound.cameraInfo.zoomState.value ?: return
        if (!closed) bound.cameraControl.setZoomRatio(ratio.coerceIn(range.minZoomRatio, range.maxZoomRatio))
    }

    private fun gestures(bound: Camera) {
        val pinch = ScaleGestureDetector(owner, object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScale(detector: ScaleGestureDetector): Boolean {
                val current = bound.cameraInfo.zoomState.value?.zoomRatio ?: return false
                setZoom(bound, current * detector.scaleFactor)
                return true
            }
        })
        val tap = GestureDetector(owner, object : GestureDetector.SimpleOnGestureListener() {
            override fun onDown(e: MotionEvent) = true
            override fun onSingleTapUp(e: MotionEvent): Boolean {
                if (closed || pinch.isInProgress) return false
                val point = screen.preview.meteringPointFactory.createPoint(e.x, e.y)
                bound.cameraControl.startFocusAndMetering(FocusMeteringAction.Builder(point).build())
                return true
            }
        })
        screen.preview.setOnTouchListener { view, event ->
            pinch.onTouchEvent(event)
            if (tap.onTouchEvent(event) && event.actionMasked == MotionEvent.ACTION_UP) view.performClick()
            true
        }
    }

    private fun analyze(frame: ImageProxy, mirror: Boolean) {
        try {
            val phase = owner.phase
            if (closed || phase != ScannerBridge.FIRST && phase != ScannerBridge.SECOND) return
            val now = SystemClock.elapsedRealtime()
            if (now - lastFrame < 90) return
            lastFrame = now
            val result = decoder.read(frame, mirror)
            main.execute { if (!closed) owner.frame(phase, result) }
        } catch (_: IllegalStateException) {
            // CameraX may withdraw a buffer while the activity is stopping.
        } finally {
            frame.close()
        }
    }

    fun close() {
        if (closed) return
        closed = true
        analysis.clearAnalyzer()
        camera?.let { if (it.cameraInfo.hasFlashUnit()) it.cameraControl.enableTorch(false) }
        provider?.unbind(preview, analysis)
        camera = null
        provider = null
        analysisThread.shutdown()
        screen.preview.setOnTouchListener(null)
        screen.onTorch = {}
        screen.onZoom = {}
    }
}
