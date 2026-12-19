package dev.echosync.android

import android.content.Context
import androidx.core.content.edit

/** What the user chose, kept between runs. */
class Settings(context: Context) {
    private val prefs = context.getSharedPreferences("settings", Context.MODE_PRIVATE)

    /** Start what ran last ([lastSentTo]) when the app opens. */
    var autoStart: Boolean
        get() = prefs.getBoolean("auto_start", false)
        set(on) = prefs.edit { putBoolean("auto_start", on) }

    /** The device last sent to, or null if the phone last received. */
    var lastSentTo: String?
        get() = prefs.getString("last_sent_to", null)
        set(name) = prefs.edit { putString("last_sent_to", name) }

    /** UDP port to receive on. Others learn it from the network. */
    var port: Int
        get() = prefs.getInt("port", BuildConfig.RECEIVER_PORT)
        set(port) = prefs.edit { putInt("port", port) }

    companion object {
        /** Below are the system's own ports. */
        val PORTS = 1024..65535
    }
}
