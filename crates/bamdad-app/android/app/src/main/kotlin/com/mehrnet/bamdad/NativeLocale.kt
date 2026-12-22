package com.mehrnet.bamdad

import android.content.Context
import android.content.res.Configuration
import android.os.LocaleList
import androidx.annotation.StringRes

/**
 * Android resource lookups for native dialogs, toasts and notifications.
 *
 * The app's Language setting is resolved by Rust (System follows Android's
 * locale list, explicit choices override it). MainActivity pushes that
 * resolved BCP 47 tag here so Kotlin-owned UI uses the same language as the
 * Slint shell without changing Android's process-wide app locale.
 */
object NativeLocale {
    @Volatile
    private var language: String = "system"

    fun update(tag: String) {
        language = tag.trim().ifEmpty { "system" }
    }

    fun context(base: Context): Context {
        val tag = language
        if (tag == "system") return base
        return runCatching {
            val configuration = Configuration(base.resources.configuration)
            configuration.setLocales(LocaleList.forLanguageTags(tag))
            base.createConfigurationContext(configuration)
        }.getOrDefault(base)
    }

    fun string(base: Context, @StringRes id: Int, vararg args: Any?): String =
        context(base).getString(id, *args)

    fun quantityString(
        base: Context,
        @androidx.annotation.PluralsRes id: Int,
        quantity: Int,
        vararg args: Any?,
    ): String = context(base).resources.getQuantityString(id, quantity, *args)
}
