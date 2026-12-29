package io.n2k.sync

import android.graphics.PointF
import androidx.camera.core.ImageProxy
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.LuminanceSource
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.ResultPointCallback
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import kotlin.math.min

// Intentionally not a data class: a diagnostic string should never contain the QR payload.
internal class ScanOutcome(val text: String?, val points: List<PointF>)

/** One instance per analyzer. Decode only Y, respecting crop, row stride, and buffer position. */
internal class ScanDecoder {
    private val reader = QRCodeReader()
    private var luma = ByteArray(0)

    fun read(frame: ImageProxy, mirror: Boolean): ScanOutcome {
        val plane = frame.planes[0]
        val crop = frame.cropRect
        val side = min(crop.width(), crop.height())
        val startX = crop.left + (crop.width() - side) / 2
        val startY = crop.top + (crop.height() - side) / 2
        if (luma.size != side * side) luma = ByteArray(side * side)
        val source = plane.buffer.duplicate()
        val start = source.position() + startY * plane.rowStride + startX * plane.pixelStride
        for (row in 0 until side) {
            val pos = start + row * plane.rowStride
            if (plane.pixelStride == 1) {
                source.position(pos)
                source.get(luma, row * side, side)
            } else {
                for (col in 0 until side) luma[row * side + col] = source.get(pos + col * plane.pixelStride)
            }
        }
        val image = PlanarYUVLuminanceSource(luma, side, side, 0, 0, side, side, false)
        return decode(image, frame.imageInfo.rotationDegrees, mirror)
    }

    fun decode(image: LuminanceSource, rotation: Int = 0, mirror: Boolean = false): ScanOutcome {
        val points = ArrayList<PointF>(4)
        val hints = mapOf(
            DecodeHintType.TRY_HARDER to true,
            DecodeHintType.NEED_RESULT_POINT_CALLBACK to ResultPointCallback { point ->
                if (point != null && points.size < 8) {
                    val x = point.x / image.width
                    val y = point.y / image.height
                    val mapped = when (rotation) {
                        90 -> PointF(1f - y, x)
                        180 -> PointF(1f - x, 1f - y)
                        270 -> PointF(y, 1f - x)
                        else -> PointF(x, y)
                    }
                    if (mirror) mapped.x = 1f - mapped.x
                    points.add(mapped)
                }
            }
        )
        val value = try {
            reader.decode(BinaryBitmap(HybridBinarizer(image)), hints).text
        } catch (_: ReaderException) {
            null
        } finally {
            reader.reset()
        }
        return ScanOutcome(value, points)
    }
}
