package dev.echosync.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper

import android.provider.Settings as SystemSettings
import android.util.Log

import androidx.core.app.ServiceCompat
import dev.echosync.ffi.MediaKey
import dev.echosync.ffi.Receiver
import dev.echosync.ffi.ReceiverConfig
import dev.echosync.ffi.ReceiverEvent
import dev.echosync.ffi.ReceiverListener
import dev.echosync.ffi.pairedDevices

/**
 * Runs the Rust receiver as a foreground service, so it keeps playing with the
 * screen off (see [KeepAwake]).
 */
class ReceiverService : Service(), ReceiverListener {
    private var receiver: Receiver? = null
    private var remote: RemoteControl? = null
    private var awake: KeepAwake? = null
    private val main = Handler(Looper.getMainLooper())

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_PAIR -> receiver?.openPairing()
            // From the notification and the app's own buttons.
            ACTION_KEY -> intent.getStringExtra(EXTRA_KEY)?.let { receiver?.mediaKey(MediaKey.valueOf(it)) }
            ACTION_INVITE -> {
                if (receiver == null) start(null)
                acceptInvite(intent.getStringExtra(EXTRA_LINK).orEmpty())
            }
            else -> if (receiver == null) start(intent?.getStringExtra(EXTRA_RECORD_WAV))
        }
        return START_NOT_STICKY
    }

    private fun start(recordWav: String?) {
        remote = RemoteControl(
            this,
            onKey = { receiver?.mediaKey(it) },
            onVolume = { receiver?.setVolume(it.toUByte()) },
        )
        ServiceCompat.startForeground(
            this, NOTIFICATION_ID, notification(),
            if (Build.VERSION.SDK_INT >= 29) ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK else 0,
        )
        awake = KeepAwake(this, "receiver")
        ReceiverState.update {
            UiState(running = true, paired = pairedDevices(filesDir.absolutePath))
        }
        receiver = Receiver.start(
            ReceiverConfig(
                configDir = filesDir.absolutePath,
                name = deviceName(this),
                port = Settings(this).port.toUShort(),
                mdns = true,
                pair = false,
                fixedBufferMs = null,
                recordWav = recordWav,
            ),
            this,
        )
        remote?.let { receiver?.setVolume(it.volume().toUByte()) }
    }

    /** A device's pairing code was scanned (or opened as a link and confirmed). */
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
        remote?.release()
        remote = null
        awake?.release()
        awake = null
        ReceiverState.update { it.copy(running = false, sender = null, player = null, status = null, pin = null) }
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
                    paired = pairedDevices(filesDir.absolutePath),
                )
            }
            is ReceiverEvent.ScanAnnounced -> ReceiverState.update {
                it.copy(
                    message = if (event.error == null) "Confirm on ${event.sender} to finish pairing"
                    else "Waiting for ${event.sender} to find this phone",
                )
            }
            is ReceiverEvent.Refused -> ReceiverState.update {
                it.copy(
                    message = if ("not paired" in event.reason) {
                        "A device that is not paired wants to send here (${event.address.substringBeforeLast(':')}). Pair it first."
                    } else "Refused ${event.address}: ${event.reason}",
                )
            }
            is ReceiverEvent.Connected -> {
                ReceiverState.update { it.copy(sender = event.name, player = null, message = null) }
                // The device this phone sends to now sends here: its user
                // reversed the direction.
                if (Build.VERSION.SDK_INT >= 29 && SenderState.ui.value.fingerprint == event.fingerprint) {
                    SenderService.stop(this)
                }
                showSender()
            }
            is ReceiverEvent.Disconnected -> {
                ReceiverState.update {
                    val message = when (event.reason) {
                        "closed by peer" -> "${it.sender} stopped sending"
                        "not paired any more" -> null // forgotten here, on purpose
                        else -> "Lost ${it.sender}: ${event.reason}"
                    }
                    it.copy(sender = null, player = null, status = null, stream = null, message = message)
                }
                showSender()
            }
            is ReceiverEvent.NowPlaying -> {
                ReceiverState.update { it.copy(player = event.now) }
                showSender()
            }
            is ReceiverEvent.VolumeRequested -> main.post { remote?.setVolume(event.percent.toInt()) }
            is ReceiverEvent.StreamInfo -> ReceiverState.update {
                val rate = if (event.bitrateKbps > 0u) ", ${event.bitrateKbps} kbps" else ""
                it.copy(stream = "${event.codec}, ${event.frameMs} ms frames$rate")
            }
            is ReceiverEvent.SenderStopped -> Unit // Disconnected follows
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

    private fun notification(): Notification {
        val ui = ReceiverState.ui.value
        val player = ui.player.takeIf { ui.sender != null }
        val text = ui.sender?.let { "Playing from $it" } ?: "Waiting for a sender"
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
        val b = Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_echosync)
            .setContentIntent(open)
            .setOngoing(true)
            .setVisibility(Notification.VISIBILITY_PUBLIC)
        if (player == null) {
            b.setContentTitle(getString(R.string.app_name)).setContentText(text)
                .setCategory(Notification.CATEGORY_SERVICE)
        } else {
            // Android 13+ takes the buttons from the session instead.
            b.setContentTitle(player.title.ifEmpty { player.app })
                .setContentText(player.artist.ifEmpty { text })
                .setSubText(ui.sender)
                .setCategory(Notification.CATEGORY_TRANSPORT)
            val keys = buildList {
                if (player.canPrevious) add(Triple(MediaKey.PREVIOUS, R.drawable.ic_previous, "Previous"))
                if (player.canPlayPause) {
                    add(
                        if (player.playing) Triple(MediaKey.PAUSE, R.drawable.ic_pause, "Pause")
                        else Triple(MediaKey.PLAY, R.drawable.ic_play, "Play"),
                    )
                }
                if (player.canNext) add(Triple(MediaKey.NEXT, R.drawable.ic_next, "Next"))
            }
            keys.forEach { (key, icon, label) ->
                val press = PendingIntent.getService(this, 10 + key.ordinal, keyIntent(this, key), PendingIntent.FLAG_IMMUTABLE)
                b.addAction(Notification.Action.Builder(Icon.createWithResource(this, icon), label, press).build())
            }
            b.style = Notification.MediaStyle()
                .setMediaSession(remote?.token)
                .setShowActionsInCompactView(*keys.indices.toList().toIntArray())
        }
        return b.addAction(Notification.Action.Builder(null as Icon?, "Stop", stop).build()).build()
    }

    /** Brings the notification and the media session up to date. */
    private fun showSender() {
        main.post {
            if (receiver == null) return@post
            val ui = ReceiverState.ui.value
            remote?.show(ui.player.takeIf { ui.sender != null }, ui.sender)
            getSystemService(NotificationManager::class.java).notify(NOTIFICATION_ID, notification())
        }
    }

    companion object {
        const val TAG = "EchoSync"
        const val ACTION_STOP = "dev.echosync.android.STOP"
        const val ACTION_PAIR = "dev.echosync.android.PAIR"
        const val ACTION_INVITE = "dev.echosync.android.INVITE"
        private const val ACTION_KEY = "dev.echosync.android.KEY"
        private const val EXTRA_KEY = "key"
        const val EXTRA_LINK = "link"
        const val EXTRA_RECORD_WAV = "record_wav"

        private const val CHANNEL_ID = "receiver"
        private const val NOTIFICATION_ID = 1

        /** Presses a media key for the sender's player. */
        fun keyIntent(context: Context, key: MediaKey): Intent =
            Intent(context, ReceiverService::class.java).setAction(ACTION_KEY).putExtra(EXTRA_KEY, key.name)

        /** The name the user gave the phone, else its model. */
        fun deviceName(context: Context): String =
            (SystemSettings.Global.getString(context.contentResolver, SystemSettings.Global.DEVICE_NAME)
                ?.takeIf { it.isNotBlank() } ?: Build.MODEL) +
                // The side-by-side test build runs next to the normal app.
                (if (BuildConfig.APPLICATION_ID.endsWith(".test")) " (test)" else "")
    }
}
