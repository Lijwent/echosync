package dev.echosync.android

import androidx.compose.material3.ColorScheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

/**
 * The same colours as the desktop app (`apps/desktop/ui/style.css`). The
 * desktop app's tests compare the two files and check the contrast.
 */
private class Palette(
    val bg: Color,
    val card: Color,
    val text: Color,
    val muted: Color,
    val line: Color,
    /** Outlines of controls. */
    val edge: Color,
    val accent: Color,
    val accentText: Color,
    val accentSoft: Color,
    val warn: Color,
    val warnSoft: Color,
    val danger: Color,
    val field: Color,
)

private val Light = Palette(
    bg = Color(0xFFF4F5F7),
    card = Color(0xFFFFFFFF),
    text = Color(0xFF1C1F24),
    muted = Color(0xFF5B626C),
    line = Color(0xFFD9DDE3),
    edge = Color(0xFF868D97),
    accent = Color(0xFF15803D),
    accentText = Color(0xFFFFFFFF),
    accentSoft = Color(0xFFEBF9EF),
    warn = Color(0xFF92400E),
    warnSoft = Color(0xFFFEF3C7),
    danger = Color(0xFFB91C1C),
    field = Color(0xFFF8F9FB),
)

private val Dark = Palette(
    bg = Color(0xFF15171A),
    card = Color(0xFF1F2226),
    text = Color(0xFFE8EAED),
    muted = Color(0xFFA3AAB4),
    line = Color(0xFF30343A),
    edge = Color(0xFF747B85),
    accent = Color(0xFF22C55E),
    accentText = Color(0xFF07210F),
    accentSoft = Color(0xFF163A23),
    warn = Color(0xFFFBBF24),
    warnSoft = Color(0xFF3B2E10),
    danger = Color(0xFFF87171),
    field = Color(0xFF181A1D),
)

private fun Palette.on(base: ColorScheme) = base.copy(
    primary = accent,
    onPrimary = accentText,
    primaryContainer = accentSoft,
    onPrimaryContainer = text,
    secondary = accent,
    onSecondary = accentText,
    secondaryContainer = accentSoft,
    onSecondaryContainer = text,
    tertiary = warn,
    onTertiary = card,
    tertiaryContainer = warnSoft,
    onTertiaryContainer = warn,
    error = danger,
    onError = card,
    background = bg,
    onBackground = text,
    surface = bg,
    onSurface = text,
    surfaceVariant = field,
    onSurfaceVariant = muted,
    surfaceTint = card,
    surfaceContainerLowest = card,
    surfaceContainerLow = card,
    surfaceContainer = card,
    surfaceContainerHigh = card,
    // The unfilled part of switches and sliders.
    surfaceContainerHighest = field,
    outline = edge,
    outlineVariant = line,
)

@Composable
fun EchoSyncTheme(dark: Boolean, content: @Composable () -> Unit) = MaterialTheme(
    colorScheme = if (dark) Dark.on(darkColorScheme()) else Light.on(lightColorScheme()),
    content = content,
)
