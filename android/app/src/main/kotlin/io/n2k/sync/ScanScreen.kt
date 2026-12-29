package io.n2k.sync

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PointF
import android.graphics.RectF
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.SystemClock
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowInsets
import android.widget.FrameLayout
import android.widget.ImageButton
import android.widget.LinearLayout
import android.widget.TextView
import androidx.camera.view.PreviewView
import androidx.core.graphics.withRotation
import java.util.Locale
import kotlin.math.min
import kotlin.math.roundToInt

private val ink = Color.rgb(11, 18, 32)
private val panel = Color.rgb(30, 42, 62)
private val muted = Color.rgb(169, 184, 208)
private val accent = Color.rgb(49, 93, 231)
private val mint = Color.rgb(66, 226, 192)
private val warning = Color.rgb(255, 161, 149)
private fun Context.dp(size: Int) = (size * resources.displayMetrics.density).roundToInt()

internal class ScanScreen(private val context: Context, cancel: () -> Unit) {
    private fun dp(value: Int) = context.dp(value)
    private fun fill(color: Int, radius: Int = 24) = GradientDrawable().apply {
        cornerRadius = dp(radius).toFloat()
        setColor(color)
    }

    private fun label(size: Float, color: Int = Color.WHITE, bold: Boolean = false) = TextView(context).apply {
        textSize = size
        setTextColor(color)
        typeface = Typeface.create(Typeface.SANS_SERIF, if (bold) 600 else 400, false)
        gravity = Gravity.CENTER
        includeFontPadding = false
    }

    private fun roundIcon(icon: Int, description: Int) = ImageButton(context).apply {
        setImageResource(icon)
        contentDescription = context.getString(description)
        background = fill(panel)
        isClickable = true
        isFocusable = true
    }

    private fun row() = LinearLayout(context).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER
    }

    val root = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        gravity = Gravity.CENTER_HORIZONTAL
        setBackgroundColor(ink)
        setOnApplyWindowInsetsListener { view, insets ->
            val safe = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
            view.setPadding(safe.left + dp(20), safe.top + dp(12), safe.right + dp(20), safe.bottom + dp(12))
            insets
        }
    }
    val preview = PreviewView(context).apply {
        implementationMode = PreviewView.ImplementationMode.COMPATIBLE
        scaleType = PreviewView.ScaleType.FILL_CENTER
    }
    private val close = roundIcon(R.drawable.scanner_close, R.string.scanner_close)
    private val first = label(13f, bold = true)
    private val second = label(13f, bold = true)
    private val line = View(context)
    private val title = label(22f, bold = true).apply {
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }
    private val help = label(14f, muted).apply { setLineSpacing(dp(2).toFloat(), 1f) }
    private val finder = ScanFinder(context)
    private val note = label(13f).apply {
        setPadding(dp(14), dp(8), dp(14), dp(8))
        background = fill(0xe5121e32.toInt())
        visibility = View.INVISIBLE
    }
    private val light = roundIcon(R.drawable.scanner_torch, R.string.scanner_torch_on)
    private val stops = listOf(1f, 2f, 3f).associateWith { amount ->
        label(14f, bold = true).apply {
            val value = amount.toInt().toString()
            text = context.getString(R.string.scanner_magnification, value)
            contentDescription = context.getString(R.string.scanner_zoom, value)
            isFocusable = true
            setOnClickListener { onZoom(amount) }
            background = fill(panel)
            isEnabled = false
        }
    }
    var onTorch: () -> Unit = {}
    var onZoom: (Float) -> Unit = {}

    init {
        val header = row()
        header.addView(label(19f, bold = true).apply {
            setText(R.string.scanner_title)
            gravity = Gravity.START or Gravity.CENTER_VERTICAL
        }, LinearLayout.LayoutParams(0, MATCH_PARENT, 1f))
        close.setOnClickListener { cancel() }
        header.addView(close, dp(48), dp(48))
        root.addView(header, MATCH_PARENT, dp(48))

        val progress = row()
        progress.addView(first, dp(92), dp(33))
        progress.addView(line, LinearLayout.LayoutParams(0, dp(2), 1f))
        progress.addView(second, dp(92), dp(33))
        root.addView(progress, LinearLayout.LayoutParams(MATCH_PARENT, dp(56)))
        root.addView(title, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = dp(8) })
        root.addView(help, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply {
            topMargin = dp(8)
            bottomMargin = dp(20)
        })

        val feed = FrameLayout(context).apply {
            background = fill(panel, 26)
            clipToOutline = true
        }
        feed.addView(preview, MATCH_PARENT, MATCH_PARENT)
        feed.addView(finder, MATCH_PARENT, MATCH_PARENT)
        feed.addView(note, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT,
            Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL).apply { bottomMargin = dp(16) })
        root.addView(feed, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))

        val controls = row()
        stops.values.forEach {
            controls.addView(it, LinearLayout.LayoutParams(dp(48), dp(48)).apply { marginEnd = dp(8) })
        }
        light.isEnabled = false
        light.alpha = .4f
        light.setOnClickListener { onTorch() }
        controls.addView(light, LinearLayout.LayoutParams(dp(48), dp(48)).apply { marginStart = dp(16) })
        root.addView(controls, MATCH_PARENT, dp(84))
    }

    private fun badge(label: TextView, number: Int, description: Int, current: Boolean, done: Boolean) {
        val mark = if (done) "✓" else number.toString()
        label.text = context.getString(R.string.scanner_stage, mark, context.getString(description))
        label.background = fill(if (done) mint else if (current) accent else panel)
        label.setTextColor(if (done) ink else if (current) Color.WHITE else muted)
    }

    fun render(phase: Int, message: String, changed: Boolean) {
        val (heading, body) = when (phase) {
            ScannerBridge.FIRST -> R.string.scanner_first to R.string.scanner_first_help
            ScannerBridge.CONNECTING -> R.string.scanner_connecting to R.string.scanner_connecting_help
            ScannerBridge.SECOND -> R.string.scanner_second to R.string.scanner_second_help
            ScannerBridge.CONFIRMING -> R.string.scanner_checking to R.string.scanner_checking_help
            ScannerBridge.PAIRED -> R.string.scanner_paired to R.string.scanner_paired_help
            else -> R.string.scanner_error to R.string.scanner_error_help
        }
        val paired = phase == ScannerBridge.PAIRED
        val failed = phase == ScannerBridge.ERROR
        badge(first, 1, R.string.scanner_connect, phase == ScannerBridge.FIRST,
            phase in ScannerBridge.CONNECTING..ScannerBridge.PAIRED)
        badge(second, 2, R.string.scanner_verify,
            phase == ScannerBridge.SECOND || phase == ScannerBridge.CONFIRMING, paired)
        line.setBackgroundColor(if (phase in ScannerBridge.SECOND..ScannerBridge.PAIRED) mint else panel)
        title.setText(heading)
        title.setTextColor(if (failed) warning else if (paired) mint else Color.WHITE)
        help.text = message.ifBlank { context.getString(body) }
        note.visibility = View.INVISIBLE
        if (paired || failed) {
            // Keep the final QR image out of the result screen.
            preview.visibility = View.INVISIBLE
            close.contentDescription = context.getString(R.string.scanner_done)
            light.isEnabled = false
            light.alpha = .35f
            stops.values.forEach {
                it.isEnabled = false
                it.alpha = .35f
            }
        }
        if (changed && (phase == ScannerBridge.CONNECTING || phase == ScannerBridge.CONFIRMING)) {
            root.performHapticFeedback(HapticFeedbackConstants.CONFIRM)
        }
        finder.phase = phase
        tracking(emptyList())
    }

    fun zoom(ratio: Float, max: Float) {
        val selected = stops.keys.filter { it <= max }.minByOrNull { kotlin.math.abs(ratio - it) }
        stops.forEach { (stop, button) ->
            button.isEnabled = stop <= max
            button.alpha = if (button.isEnabled) 1f else .35f
            button.isSelected = stop == selected
            button.background = fill(if (button.isSelected) accent else panel)
            val value = if (stop == selected && kotlin.math.abs(ratio - stop) > .05f) {
                String.format(Locale.ROOT, "%.1f", ratio)
            } else stop.toInt().toString()
            button.text = context.getString(R.string.scanner_magnification, value)
        }
    }

    fun torch(available: Boolean, enabled: Boolean) {
        light.alpha = if (available) 1f else .35f
        light.isEnabled = available
        light.background = fill(if (enabled) accent else panel)
        light.contentDescription = context.getString(if (enabled) R.string.scanner_torch_off else R.string.scanner_torch_on)
    }

    fun tracking(points: List<PointF>) {
        finder.detected = points
        finder.invalidate()
    }

    private val clearHint = Runnable { note.visibility = View.INVISIBLE }

    fun hint(message: String) {
        note.text = message
        note.visibility = View.VISIBLE
        note.removeCallbacks(clearHint)
        note.postDelayed(clearHint, 1250)
    }
}

private class ScanFinder(context: Context) : View(context) {
    var detected: List<PointF> = emptyList()
    var phase = ScannerBridge.FIRST
    private val brush = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        strokeCap = Paint.Cap.ROUND
        strokeJoin = Paint.Join.ROUND
    }
    private val cutout = Path()
    private val rect = RectF()
    private val density = resources.displayMetrics.density

    override fun onDraw(canvas: Canvas) {
        val area = min(width, height).toFloat()
        val side = area * .82f
        val radius = min(20 * density, side / 8)
        val left = (width - side) / 2
        val top = (height - side) / 2
        rect.set(left, top, left + side, top + side)
        val tint = when (phase) {
            ScannerBridge.ERROR -> warning
            ScannerBridge.FIRST -> Color.WHITE
            else -> mint
        }
        cutout.rewind()
        cutout.fillType = Path.FillType.EVEN_ODD
        cutout.addRect(0f, 0f, width.toFloat(), height.toFloat(), Path.Direction.CW)
        cutout.addRoundRect(rect, radius, radius, Path.Direction.CW)
        brush.color = 0x7f060d1b
        brush.style = Paint.Style.FILL
        canvas.drawPath(cutout, brush)

        brush.color = tint
        brush.style = Paint.Style.STROKE
        brush.strokeWidth = density * 3.5f
        repeat(4) {
            canvas.withRotation(it * 90f, width / 2f, height / 2f) {
                cutout.rewind()
                cutout.moveTo(left, top + 2.05f * radius)
                cutout.lineTo(left, top + radius)
                cutout.quadTo(left, top, left + radius, top)
                cutout.lineTo(left + 2.05f * radius, top)
                drawPath(cutout, brush)
            }
        }
        if (phase >= ScannerBridge.PAIRED) {
            brush.strokeWidth = density * 6
            val x = width * .5f
            val y = height * .5f
            val d = min(28 * density, side / 4)
            if (phase == ScannerBridge.PAIRED) {
                canvas.drawLine(x - d, y, x - d * .25f, y + d * .7f, brush)
                canvas.drawLine(x - d * .25f, y + d * .7f, x + d, y - d * .65f, brush)
            } else {
                canvas.drawLine(x - d, y - d, x + d, y + d, brush)
                canvas.drawLine(x + d, y - d, x - d, y + d, brush)
            }
        } else if (phase == ScannerBridge.FIRST || phase == ScannerBridge.SECOND) {
            brush.strokeWidth = density * 1.5f
            brush.color = 0x9b65ebd6.toInt()
            val progress = (SystemClock.uptimeMillis() % 3200) / 1600f
            val y = rect.top + radius + (side - 2 * radius) * (1 - kotlin.math.abs(1f - progress))
            canvas.drawLine(rect.left + radius, y, rect.right - radius, y, brush)
            brush.style = Paint.Style.FILL
            detected.forEach {
                val px = (width - area) / 2 + it.x * area
                val py = (height - area) / 2 + it.y * area
                brush.color = 0x6742e2c0
                canvas.drawCircle(px, py, 9 * density, brush)
                brush.color = mint
                canvas.drawCircle(px, py, 4 * density, brush)
            }
            postInvalidateDelayed(33)
        }
    }
}
