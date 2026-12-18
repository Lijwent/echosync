package dev.echosync.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import dev.echosync.ffi.Receiver
import dev.echosync.ffi.ReceiverConfig
import dev.echosync.ffi.ReceiverEvent
import dev.echosync.ffi.ReceiverListener
import dev.echosync.ffi.pairedSenders

/**
 * Runs the Rust receiver as a foreground service, so it keeps playing with the
 * screen off. While running it holds:
 * - a Wi-Fi lock, against power-save delivering packets in bursts,
 * - a multicast lock, so mDNS queries from senders reach us,
 * - a partial wake lock, so the CPU keeps feeding the audio device.
 */
class ReceiverService : Service(), ReceiverListener {
    private var receiver: Receiver? = null
    private var wifiLocks: List<WifiManager.WifiLock> = emptyList()
    private var multicastLock: WifiManager.MulticastLock? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private val main = Handler(Looper.getMainLooper())

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_PAIR -> receiver?.openPairing()
            ACTION_INVITE -> {
                if (receiver == null) start(null)
                acceptInvite(intent.getStringExtra(EXTRA_LINK).orEmpty())
            }
            else -> if (receiver == null) start(intent?.getStringExtra(EXTRA_RECORD_WAV))
        }
        return START_NOT_STICKY
    }

    private fun start(recordWav: String?) {
        ServiceCompat.startForeground(
            this, NOTIFICATION_ID, notification("Waiting for a sender"),
            if (Build.VERSION.SDK_INT >= 29) ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK else 0,
        )
        acquireLocks()
        ReceiverState.update {
            UiState(running = true, paired = pairedSenders(filesDir.absolutePath))
        }
        receiver = Receiver.start(
            ReceiverConfig(
                configDir = filesDir.absolutePath,
                name = deviceName(this),
                port = PORT,
                mdns = true,
                pair = false,
                fixedBufferMs = null,
                recordWav = recordWav,
            ),
            this,
        )
    }

    /** A sender's pairing code was scanned (or opened as a link and confirmed). */
    private fun acceptInvite(link: String) {
        val name = receiver?.acceptInvite(link)
        ReceiverState.update {
            it.copy(
                message = if (name == null) "That is not an EchoSync pairing code"
                else "Pairing with $name...",
            )
        }
    }

    override fun onDestroy() {
        receiver?.let {
            it.stop()
            it.close()
        }
        receiver = null
        releaseLocks()
        ReceiverState.update { it.copy(running = false, sender = null, status = null, pin = null) }
        super.onDestroy()
    }

    /** Called on the receiver's thread. */
    override fun onEvent(event: ReceiverEvent) {
        when (event) {
            is ReceiverEvent.Listening -> ReceiverState.update {
                it.copy(listening = event.address, fingerprint = event.fingerprint)
            }
            is ReceiverEvent.MdnsUnavailable -> ReceiverState.update {
                it.copy(discoverable = false, message = "Not discoverable: ${event.reason}")
            }
            is ReceiverEvent.PairingOpen -> ReceiverState.update {
                it.copy(
                    pin = event.pin, link = event.link,
                    message = if (event.retry) "Too many wrong PINs: new PIN" else it.message,
                )
            }
            is ReceiverEvent.Paired -> ReceiverState.update {
                it.copy(
                    pin = null, link = null, message = "Paired with ${event.name}",
                    paired = pairedSenders(filesDir.absolutePath),
                )
            }
            is ReceiverEvent.ScanAnnounced -> ReceiverState.update {
                it.copy(
                    message = if (event.error == null) "Confirm on ${event.sender} to finish pairing"
                    else "Waiting for ${event.sender} to find this phone",
                )
            }
            is ReceiverEvent.Refused -> ReceiverState.update {
                it.copy(message = "Refused ${event.address}: ${event.reason}")
            }
            is ReceiverEvent.Connected -> {
                ReceiverState.update { it.copy(sender = event.name, message = null) }
                notify("Playing from ${event.name}")
            }
            is ReceiverEvent.Disconnected -> {
                ReceiverState.update {
                    it.copy(sender = null, status = null, stream = null, message = "Sender disconnected: ${event.reason}")
                }
                notify("Waiting for a sender")
            }
            is ReceiverEvent.StreamInfo -> ReceiverState.update {
                val rate = if (event.bitrateKbps > 0u) ", ${event.bitrateKbps} kbps" else ""
                it.copy(stream = "${event.codec}, ${event.frameMs} ms frames$rate")
            }
            is ReceiverEvent.SenderStopped -> ReceiverState.update { it.copy(message = "Sender stopped the stream") }
            is ReceiverEvent.Status -> {
                val s = event.status
                Log.i(TAG, "status: target=${s.targetMs}ms level=${s.levelMs}ms jitter=${"%.1f".format(s.jitterMs)}ms " +
                    "drift=${"%+.0f".format(s.driftPpm)}ppm underruns=${s.underruns} concealed=${s.concealed} " +
                    "device-underrun=${s.deviceUnderrunMs}ms rtt=${"%.1f".format(s.rttMs)}ms")
                ReceiverState.update { it.copy(status = s) }
            }
            is ReceiverEvent.Warning -> Log.w(TAG, event.message)
            is ReceiverEvent.Stopped -> {
                event.error?.let { Log.e(TAG, "receiver stopped: $it") }
                ReceiverState.update { it.copy(running = false, message = event.error?.let { e -> "Stopped: $e" }) }
                main.post { stopSelf() }
            }
        }
    }

    private fun acquireLocks() {
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        // Low-latency mode applies while the app is in the foreground with the
        // screen on; high-performance mode keeps Wi-Fi power save off otherwise.
        @Suppress("DEPRECATION")
        val modes = buildList {
            if (Build.VERSION.SDK_INT >= 29) add(WifiManager.WIFI_MODE_FULL_LOW_LATENCY)
            add(WifiManager.WIFI_MODE_FULL_HIGH_PERF)
        }
        wifiLocks = modes.map { mode ->
            wifi.createWifiLock(mode, "echosync:wifi$mode").apply { setReferenceCounted(false); acquire() }
        }
        multicastLock = wifi.createMulticastLock("echosync:mdns").apply { setReferenceCounted(false); acquire() }
        val power = getSystemService(Context.POWER_SERVICE) as PowerManager
        wakeLock = power.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "echosync:receiver").apply {
            setReferenceCounted(false)
            acquire()
        }
    }

    private fun releaseLocks() {
        wifiLocks.forEach { if (it.isHeld) it.release() }
        wifiLocks = emptyList()
        multicastLock?.let { if (it.isHeld) it.release() }
        multicastLock = null
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
    }

    private fun notification(text: String): Notification {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, getString(R.string.channel_name), NotificationManager.IMPORTANCE_LOW),
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val stop = PendingIntent.getService(
            this, 1, Intent(this, ReceiverService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_IMMUTABLE,
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_echosync)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(text)
            .setContentIntent(open)
            .addAction(0, "Stop", stop)
            .setOngoing(true)
            .setCategory(NotificationCompat.CATEGORY_SERVICE)
            .build()
    }

    private fun notify(text: String) {
        main.post {
            getSystemService(NotificationManager::class.java).notify(NOTIFICATION_ID, notification(text))
        }
    }

    companion object {
        const val TAG = "EchoSync"
        const val ACTION_STOP = "dev.echosync.android.STOP"
        const val ACTION_PAIR = "dev.echosync.android.PAIR"
        const val ACTION_INVITE = "dev.echosync.android.INVITE"
        const val EXTRA_LINK = "link"
        const val EXTRA_RECORD_WAV = "record_wav"
        const val PORT: UShort = 47000u
        private const val CHANNEL_ID = "receiver"
        private const val NOTIFICATION_ID = 1

        /** The name the user gave the phone, else its model. */
        fun deviceName(context: Context): String =
            Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)
                ?.takeIf { it.isNotBlank() } ?: Build.MODEL
    }
}
