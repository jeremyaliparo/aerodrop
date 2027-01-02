package com.aerodrop.app

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.unit.dp
import kotlin.math.cos
import kotlin.math.sin

enum class ThemeMode {
    SYSTEM, DARK, LIGHT;

    fun next(): ThemeMode = when (this) {
        SYSTEM -> DARK
        DARK -> LIGHT
        LIGHT -> SYSTEM
    }

    fun label(): String = when (this) {
        SYSTEM -> "Auto"
        DARK -> "Dark"
        LIGHT -> "Light"
    }
}

@Immutable
data class AeroPalette(
    val isDark: Boolean,
    val canvas: Color,
    val surface: Color,
    val elevated: Color,
    val subtle: Color,
    val borderSubtle: Color,
    val borderStrong: Color,
    val textPrimary: Color,
    val textSecondary: Color,
    val textMuted: Color,
    val accent: Color,
    val cyan: Color,
    val accentSoft: Color,
    val online: Color,
    val onlineSoft: Color,
    val warning: Color,
    val warningSoft: Color,
    val danger: Color,
    val dangerSoft: Color,
    val track: Color,
    val scrim: Color,
)

private val AeroObsidian = AeroPalette(
    isDark = true,
    canvas = Color(0xFF0A0E17),
    surface = Color(0xFF111827),
    elevated = Color(0xFF182134),
    subtle = Color(0xFF0F172A),
    borderSubtle = Color(0x2694A3B8),
    borderStrong = Color(0x4794A3B8),
    textPrimary = Color(0xFFF1F5F9),
    textSecondary = Color(0xFFCBD5E1),
    textMuted = Color(0xFF94A3B8),
    accent = Color(0xFF3B82F6),
    cyan = Color(0xFF22D3EE),
    accentSoft = Color(0x293B82F6),
    online = Color(0xFF22C55E),
    onlineSoft = Color(0x2922C55E),
    warning = Color(0xFFF59E0B),
    warningSoft = Color(0x29F59E0B),
    danger = Color(0xFFEF4444),
    dangerSoft = Color(0x26EF4444),
    track = Color(0x2B94A3B8),
    scrim = Color(0xAD030712),
)

private val AeroAlabaster = AeroPalette(
    isDark = false,
    canvas = Color(0xFFEEF2F7),
    surface = Color(0xFFFFFFFF),
    elevated = Color(0xFFFFFFFF),
    subtle = Color(0xFFF1F5F9),
    borderSubtle = Color(0x1A0F172A),
    borderStrong = Color(0x330F172A),
    textPrimary = Color(0xFF0F172A),
    textSecondary = Color(0xFF334155),
    textMuted = Color(0xFF64748B),
    accent = Color(0xFF2563EB),
    cyan = Color(0xFF0891B2),
    accentSoft = Color(0x1C2563EB),
    online = Color(0xFF16A34A),
    onlineSoft = Color(0x1F16A34A),
    warning = Color(0xFFB45309),
    warningSoft = Color(0x1FD97706),
    danger = Color(0xFFDC2626),
    dangerSoft = Color(0x1ADC2626),
    track = Color(0x170F172A),
    scrim = Color(0x6B0F172A),
)

val LocalAeroPalette = staticCompositionLocalOf { AeroObsidian }

@Composable
fun resolveIsDark(mode: ThemeMode): Boolean = when (mode) {
    ThemeMode.DARK -> true
    ThemeMode.LIGHT -> false
    ThemeMode.SYSTEM -> isSystemInDarkTheme()
}

@Composable
fun AerodropTheme(
    themeMode: ThemeMode = ThemeMode.SYSTEM,
    content: @Composable () -> Unit,
) {
    val isDark = resolveIsDark(themeMode)
    val pal = if (isDark) AeroObsidian else AeroAlabaster
    val scheme = if (isDark) {
        darkColorScheme(
            primary = pal.accent,
            onPrimary = Color.White,
            background = pal.canvas,
            onBackground = pal.textPrimary,
            surface = pal.surface,
            onSurface = pal.textPrimary,
            surfaceVariant = pal.subtle,
            onSurfaceVariant = pal.textMuted,
            error = pal.danger,
            outline = pal.borderSubtle,
        )
    } else {
        lightColorScheme(
            primary = pal.accent,
            onPrimary = Color.White,
            background = pal.canvas,
            onBackground = pal.textPrimary,
            surface = pal.surface,
            onSurface = pal.textPrimary,
            surfaceVariant = pal.subtle,
            onSurfaceVariant = pal.textMuted,
            error = pal.danger,
            outline = pal.borderSubtle,
        )
    }

    CompositionLocalProvider(LocalAeroPalette provides pal) {
        MaterialTheme(
            colorScheme = scheme,
            shapes = Shapes(
                small = RoundedCornerShape(10.dp),
                medium = RoundedCornerShape(16.dp),
                large = RoundedCornerShape(24.dp),
            ),
            content = content,
        )
    }
}

/** Crisp full-color Slipstream Drop brand mark drawn natively with Compose Canvas. */
@Composable
fun SlipstreamMark(modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val r = w * 0.24f

        drawRoundRect(
            brush = Brush.verticalGradient(
                colors = listOf(Color(0xFF111C35), Color(0xFF0B1224)),
            ),
            cornerRadius = CornerRadius(r, r),
        )
        drawRoundRect(
            color = Color.White.copy(alpha = 0.14f),
            cornerRadius = CornerRadius(r, r),
            style = Stroke(width = w * 0.03f),
        )

        val upper = Path().apply {
            moveTo(w * 0.18f, h * 0.63f)
            cubicTo(w * 0.27f, h * 0.28f, w * 0.50f, h * 0.16f, w * 0.76f, h * 0.16f)
            cubicTo(w * 0.69f, h * 0.34f, w * 0.57f, h * 0.42f, w * 0.37f, h * 0.47f)
            cubicTo(w * 0.28f, h * 0.495f, w * 0.22f, h * 0.555f, w * 0.18f, h * 0.63f)
            close()
        }
        val lower = Path().apply {
            moveTo(w * 0.26f, h * 0.805f)
            cubicTo(w * 0.37f, h * 0.56f, w * 0.57f, h * 0.43f, w * 0.82f, h * 0.375f)
            cubicTo(w * 0.73f, h * 0.595f, w * 0.56f, h * 0.775f, w * 0.35f, h * 0.82f)
            cubicTo(w * 0.315f, h * 0.826f, w * 0.285f, h * 0.82f, w * 0.26f, h * 0.805f)
            close()
        }
        drawPath(
            path = lower,
            brush = Brush.linearGradient(
                colors = listOf(Color(0xFF1D4ED8), Color(0xFF60A5FA)),
                start = Offset(w * 0.26f, h * 0.81f),
                end = Offset(w * 0.82f, h * 0.38f),
            ),
        )
        drawPath(
            path = upper,
            brush = Brush.linearGradient(
                colors = listOf(Color(0xFF2563EB), Color(0xFF22D3EE)),
                start = Offset(w * 0.18f, h * 0.63f),
                end = Offset(w * 0.76f, h * 0.16f),
            ),
        )
    }
}

/** Crisp lightweight vector glyphs (zero extra icon-pack APK bloat). */
@Composable
fun ThemeGlyph(mode: ThemeMode, color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val s = Stroke(width = w * 0.09f, cap = StrokeCap.Round, join = StrokeJoin.Round)
        when (mode) {
            ThemeMode.DARK -> {
                val p = Path().apply {
                    addArc(
                        androidx.compose.ui.geometry.Rect(w * 0.18f, h * 0.18f, w * 0.82f, h * 0.82f),
                        startAngleDegrees = 35f,
                        sweepAngleDegrees = 250f,
                    )
                }
                drawPath(p, color, style = s)
                drawCircle(color, radius = w * 0.12f, center = Offset(w * 0.62f, h * 0.34f), style = Stroke(width = w * 0.06f))
            }
            ThemeMode.LIGHT -> {
                val c = Offset(w / 2f, h / 2f)
                drawCircle(color, radius = w * 0.19f, center = c, style = s)
                for (i in 0 until 8) {
                    val a = i * Math.PI / 4.0
                    val r1 = w * 0.30f
                    val r2 = w * 0.42f
                    drawLine(
                        color = color,
                        start = Offset((c.x + r1 * cos(a)).toFloat(), (c.y + r1 * sin(a)).toFloat()),
                        end = Offset((c.x + r2 * cos(a)).toFloat(), (c.y + r2 * sin(a)).toFloat()),
                        strokeWidth = w * 0.085f,
                        cap = StrokeCap.Round,
                    )
                }
            }
            ThemeMode.SYSTEM -> {
                drawRoundRect(
                    color = color,
                    topLeft = Offset(w * 0.12f, h * 0.18f),
                    size = Size(w * 0.76f, h * 0.50f),
                    cornerRadius = CornerRadius(w * 0.1f, w * 0.1f),
                    style = s,
                )
                drawLine(color, Offset(w * 0.35f, h * 0.82f), Offset(w * 0.65f, h * 0.82f), strokeWidth = w * 0.085f, cap = StrokeCap.Round)
                drawLine(color, Offset(w * 0.50f, h * 0.68f), Offset(w * 0.50f, h * 0.82f), strokeWidth = w * 0.085f, cap = StrokeCap.Round)
            }
        }
    }
}

@Composable
fun QrGlyph(color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val s = Stroke(width = w * 0.09f, cap = StrokeCap.Round, join = StrokeJoin.Round)
        val box = Size(w * 0.30f, w * 0.30f)
        val cr = CornerRadius(w * 0.05f, w * 0.05f)
        drawRoundRect(color, Offset(w * 0.12f, w * 0.12f), box, cr, style = s)
        drawRoundRect(color, Offset(w * 0.58f, w * 0.12f), box, cr, style = s)
        drawRoundRect(color, Offset(w * 0.12f, w * 0.58f), box, cr, style = s)
        drawRect(color, Offset(w * 0.58f, w * 0.58f), Size(w * 0.13f, w * 0.13f))
        drawRect(color, Offset(w * 0.75f, w * 0.75f), Size(w * 0.13f, w * 0.13f))
        drawRect(color, Offset(w * 0.58f, w * 0.79f), Size(w * 0.09f, w * 0.09f))
    }
}

@Composable
fun GlobeGlyph(color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val s = Stroke(width = w * 0.085f, cap = StrokeCap.Round, join = StrokeJoin.Round)
        drawCircle(
            color = color,
            radius = w * 0.39f,
            center = Offset(w * 0.5f, h * 0.5f),
            style = s,
        )
        drawLine(
            color = color,
            start = Offset(w * 0.12f, h * 0.5f),
            end = Offset(w * 0.88f, h * 0.5f),
            strokeWidth = w * 0.085f,
            cap = StrokeCap.Round,
        )
        drawOval(
            color = color,
            topLeft = Offset(w * 0.31f, h * 0.11f),
            size = Size(w * 0.38f, h * 0.78f),
            style = s,
        )
    }
}

@Composable
fun LaptopGlyph(color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val s = Stroke(width = w * 0.085f, cap = StrokeCap.Round, join = StrokeJoin.Round)
        drawRoundRect(
            color = color,
            topLeft = Offset(w * 0.16f, h * 0.22f),
            size = Size(w * 0.68f, h * 0.46f),
            cornerRadius = CornerRadius(w * 0.08f, w * 0.08f),
            style = s,
        )
        drawLine(
            color = color,
            start = Offset(w * 0.08f, h * 0.78f),
            end = Offset(w * 0.92f, h * 0.78f),
            strokeWidth = w * 0.09f,
            cap = StrokeCap.Round,
        )
    }
}

@Composable
fun SparklineCanvas(
    samples: List<Float>,
    lineColor: Color,
    fillColor: Color,
    modifier: Modifier = Modifier,
) {
    Canvas(modifier = modifier) {
        if (samples.size < 2) return@Canvas
        val w = size.width
        val h = size.height
        val maxV = samples.maxOrNull()?.coerceAtLeast(40f) ?: 40f
        val padTop = 6f
        val padBot = 6f
        val usableH = (h - padTop - padBot).coerceAtLeast(4f)
        val stepX = w / (samples.size - 1)

        val line = Path()
        val fill = Path()
        samples.forEachIndexed { i, v ->
            val x = i * stepX
            val frac = (v / maxV).coerceIn(0f, 1f)
            val y = padTop + (1f - frac) * usableH
            if (i == 0) {
                line.moveTo(x, y)
                fill.moveTo(x, h)
                fill.lineTo(x, y)
            } else {
                line.lineTo(x, y)
                fill.lineTo(x, y)
            }
        }
        fill.lineTo(w, h)
        fill.close()

        drawPath(
            path = fill,
            brush = Brush.verticalGradient(listOf(fillColor, Color.Transparent)),
        )
        drawPath(
            path = line,
            color = lineColor,
            style = Stroke(width = 4f, cap = StrokeCap.Round, join = StrokeJoin.Round),
        )
    }
}

@Composable
fun EditGlyph(color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val s = Stroke(width = w * 0.11f, cap = StrokeCap.Round, join = StrokeJoin.Round)
        val p = Path().apply {
            moveTo(w * 0.20f, h * 0.80f)
            lineTo(w * 0.26f, h * 0.58f)
            lineTo(w * 0.70f, h * 0.14f)
            lineTo(w * 0.86f, h * 0.30f)
            lineTo(w * 0.42f, h * 0.74f)
            close()
        }
        drawPath(p, color, style = s)
        drawLine(color, Offset(w * 0.56f, h * 0.86f), Offset(w * 0.90f, h * 0.86f), strokeWidth = w * 0.11f, cap = StrokeCap.Round)
    }
}

@Composable
fun RefreshGlyph(color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val s = Stroke(width = w * 0.11f, cap = StrokeCap.Round, join = StrokeJoin.Round)
        drawArc(
            color = color,
            startAngle = -55f,
            sweepAngle = 295f,
            useCenter = false,
            topLeft = Offset(w * 0.16f, h * 0.16f),
            size = Size(w * 0.68f, h * 0.68f),
            style = s,
        )
        val arrow = Path().apply {
            moveTo(w * 0.72f, h * 0.10f)
            lineTo(w * 0.76f, h * 0.30f)
            lineTo(w * 0.56f, h * 0.28f)
        }
        drawPath(arrow, color, style = s)
    }
}

@Composable
fun SettingsGlyph(color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val c = Offset(w / 2f, h / 2f)
        val strokeW = w * 0.085f
        val innerR = w * 0.145f
        val bodyR = w * 0.305f
        val toothInner = w * 0.305f
        val toothOuter = w * 0.435f
        for (i in 0 until 8) {
            val a = i * Math.PI / 4.0
            drawLine(
                color = color,
                start = Offset((c.x + toothInner * cos(a)).toFloat(), (c.y + toothInner * sin(a)).toFloat()),
                end = Offset((c.x + toothOuter * cos(a)).toFloat(), (c.y + toothOuter * sin(a)).toFloat()),
                strokeWidth = w * 0.115f,
                cap = StrokeCap.Round,
            )
        }
        drawCircle(
            color = color,
            radius = bodyR,
            center = c,
            style = Stroke(width = strokeW),
        )
        drawCircle(
            color = color,
            radius = innerR,
            center = c,
            style = Stroke(width = strokeW),
        )
    }
}
