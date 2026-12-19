package dev.echosync.android

import android.annotation.SuppressLint
import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import android.os.PowerManager

/**
 * What a service that streams holds while it runs:
 * - Wi-Fi locks, against power-save delivering packets in bursts,
 * - a multicast lock, so mDNS gets through (the driver drops it otherwise),
 * - a partial wake lock, so the CPU keeps going with the screen off.
 */
class KeepAwake(context: Context, tag: String) {
    private val wifiLocks: List<WifiManager.WifiLock>
    private val multicastLock: WifiManager.MulticastLock
    private val wakeLock: PowerManager.WakeLock

    init {
        val wifi = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        // Low-latency mode applies while the app is in the foreground with the
        // screen on; high-performance mode keeps Wi-Fi power save off otherwise.
        @Suppress("DEPRECATION")
        val modes = buildList {
            if (Build.VERSION.SDK_INT >= 29) add(WifiManager.WIFI_MODE_FULL_LOW_LATENCY)
            add(WifiManager.WIFI_MODE_FULL_HIGH_PERF)
        }
        wifiLocks = modes.map { mode ->
            wifi.createWifiLock(mode, "echosync:$tag-wifi$mode").apply { setReferenceCounted(false); acquire() }
        }
        multicastLock = wifi.createMulticastLock("echosync:$tag-mdns").apply { setReferenceCounted(false); acquire() }
        val power = context.getSystemService(Context.POWER_SERVICE) as PowerManager
        wakeLock = power.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "echosync:$tag").apply {
            setReferenceCounted(false)
            // No time limit: a stream lasts as long as the user wants, and
            // [release] ends it.
            @SuppressLint("WakelockTimeout")
            acquire()
        }
    }

    fun release() {
        wifiLocks.forEach { if (it.isHeld) it.release() }
        if (multicastLock.isHeld) multicastLock.release()
        if (wakeLock.isHeld) wakeLock.release()
    }
}
