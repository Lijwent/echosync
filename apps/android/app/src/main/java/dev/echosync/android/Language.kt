package dev.echosync.android

import android.app.LocaleManager
import android.content.Context
import android.content.res.Configuration
import android.os.Build
import android.os.LocaleList
import androidx.annotation.StringRes
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import java.util.Locale

/**
 * The app's language. Android 13+ keeps the choice itself (it is also in the
 * system's settings, per app); before, it is kept here and put over the
 * system's language.
 *
 * To add a language: translate `res/values/strings.xml` to `res/values-XX`,
 * and add XX to [CODES] and to `res/xml/locales.xml`.
 */
object Language {
    val CODES = listOf("en", "fr")

    /** Its own name for itself: "Français". */
    fun nameOf(code: String): String =
        Locale.forLanguageTag(code).let { l -> l.getDisplayLanguage(l).replaceFirstChar { it.titlecase(l) } }

    /** The chosen language, or "" to follow the system. */
    fun chosen(context: Context): String =
        if (Build.VERSION.SDK_INT >= 33) {
            val locales = context.getSystemService(LocaleManager::class.java).applicationLocales
            if (locales.isEmpty) "" else locales[0].language
        } else {
            Settings(context).language
        }

    /** True if the caller must redraw what it shows: Android 13+ does it itself. */
    fun choose(context: Context, code: String): Boolean {
        if (Build.VERSION.SDK_INT >= 33) {
            context.getSystemService(LocaleManager::class.java).applicationLocales = LocaleList.forLanguageTags(code)
            return false
        }
        Settings(context).language = code
        return true
    }

    /** What to put over the system's configuration; null for nothing. */
    fun override(context: Context): Configuration? {
        if (Build.VERSION.SDK_INT >= 33) return null
        val code = Settings(context).language.ifEmpty { return null }
        return Configuration().apply {
            fontScale = 0f // not set: the system's stays
            setLocale(Locale.forLanguageTag(code))
        }
    }
}

/** A text in the app's language, from a service too. */
fun Context.text(@StringRes id: Int, vararg args: Any): String =
    (Language.override(this)?.let(::createConfigurationContext) ?: this).getString(id, *args)

/** Something to tell the user, put into words when it is shown. */
data class Message(@StringRes val id: Int, val args: List<Any> = emptyList(), val error: Boolean = false) {
    constructor(@StringRes id: Int, vararg args: Any) : this(id, args.toList())

    fun asError() = copy(error = true)

    @Composable
    fun text(): String = stringResource(id, *args.toTypedArray())
}
