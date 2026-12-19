package dev.echosync.android

import android.annotation.SuppressLint
import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.content.res.Configuration
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.Process
import android.util.Log
import androidx.annotation.RequiresApi
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import androidx.core.content.IntentCompat
import dev.echosync.ffi.Sender
import dev.echosync.ffi.SendProblem
import dev.echosync.ffi.SenderConfig
import dev.echosync.ffi.SenderEvent
import dev.echosync.ffi.SenderListener
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.concurrent.thread

/**
 * Sends what the phone plays to a paired device. Android lets an app record
 * what others play (Android 10+) through a media projection, which the user
 * allows each time and can end from the status bar. Apps may opt out of it,
 * and calls are never included; EchoSync's own playback is left out, or a
 * device that sends here would get its own sound back.
 */
@RequiresApi(29)
class SenderService : Service() {
    /** One stream: the Rust sender and the recording that feeds it. */
    private inner class Run(val projection: MediaProjection, target: String) : SenderListener {
        private val record = openRecord(projection)
        private val sender: Sender
        @Volatile private var stopped = false
        private val reader: Thread

        init {
            record.startRecording()
            sender = Sender.start(
                SenderConfig(
                    configDir = filesDir.absolutePath,
                    name = ReceiverService.deviceName(this@SenderService),
                    target = target,
                ),
                this,
            )
            reader = thread(name = "echosync-capture") {
                Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
                val buffer = ByteBuffer.allocateDirect(FRAME_BYTES * (RATE / 100)).order(ByteOrder.LITTLE_ENDIAN)
                while (!stopped) {
                    buffer.clear()
                    val n = record.read(buffer, buffer.capacity())
                    if (n < 0) {
                        if (!stopped) Log.e(TAG, "capture failed: $n")
                        break
                    }
                    val pcm = ByteArray(n)
                    buffer.rewind()
                    buffer.get(pcm)
                    sender.push(pcm)
                }
            }
        }

        fun setVolume(percent: Int) = sender.setVolume(percent.toUByte())

        fun stop() {
            stopped = true
            sender.stop()
            record.stop() // ends a blocked read
            reader.join()
            record.release()
            projection.stop()
            sender.close()
        }

        /** Called on the sender's thread. */
        override fun onEvent(event: SenderEvent) {
            main.post { if (run === this) show(event) }
        }
    }

    private var run: Run? = null
    private var awake: KeepAwake? = null
    private val main = Handler(Looper.getMainLooper())

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val target = intent?.getStringExtra(EXTRA_TARGET)
        if (intent?.action == ACTION_VOLUME) {
            run?.setVolume(intent.getIntExtra(EXTRA_PERCENT, 100))
            if (run == null) stopSelf()
            return START_NOT_STICKY
        }
        if (intent?.action == ACTION_REFRESH) {
            if (run == null) stopSelf() else refresh()
            return START_NOT_STICKY
        }
        val consent = intent?.let { IntentCompat.getParcelableExtra(it, EXTRA_CONSENT, Intent::class.java) }
        if (intent?.action == ACTION_STOP || target == null || consent == null) {
            stopSelf()
            return START_NOT_STICKY
        }
        run?.stop()
        run = null
        SenderState.update { SendState(target = target) }
        // Android 14+: the projection may only start from a running
        // foreground service of this type.
        ServiceCompat.startForeground(
            this, NOTIFICATION_ID, notification(),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION,
        )
        if (awake == null) awake = KeepAwake(this, "sender")
        try {
            val manager = getSystemService(MediaProjectionManager::class.java)
            val projection = checkNotNull(manager.getMediaProjection(Activity.RESULT_OK, consent)) { "no permission to capture" }
            projection.registerCallback(object : MediaProjection.Callback() {
                // Ended from the status bar, or (Android 15+) by locking the phone.
                override fun onStop() {
                    if (run?.projection === projection) stopSelf()
                }
            }, main)
            run = Run(projection, target)
        } catch (e: Exception) {
            Log.e(TAG, "cannot capture", e)
            SenderState.update { SendState(error = Message(R.string.send_cannot_capture, e.message.orEmpty()).asError()) }
            stopSelf()
        }
        return START_NOT_STICKY
    }

    private fun show(event: SenderEvent) {
        when (event) {
            is SenderEvent.Connecting -> Unit
            is SenderEvent.Connected -> {
                SenderState.update {
                    it.copy(target = event.name, connected = true, reconnecting = false, fingerprint = event.fingerprint, status = null)
                }
                refresh()
            }
            is SenderEvent.Volume -> SenderState.update { it.copy(volume = event.percent.toInt()) }
            is SenderEvent.ConnectionLost -> {
                SenderState.update { it.copy(connected = false, reconnecting = true, volume = null, status = null) }
                refresh()
            }
            is SenderEvent.Status -> {
                val s = event.status
                Log.i(TAG, "sending: kbps=${"%.0f".format(s.kbps)} rtt=${"%.1f".format(s.rttMs)}ms " +
                    "underruns=${s.underruns} captured=${"%.3f".format(s.captured)}")
                val line = s.underruns?.let { Message(R.string.send_status_dropouts, s.kbps, s.rttMs, it.toInt()) }
                    ?: Message(R.string.send_status, s.kbps, s.rttMs)
                SenderState.update { it.copy(status = line) }
            }
            is SenderEvent.Stopped -> {
                event.problem?.let { Log.e(TAG, "sender stopped: $it") }
                SenderState.update {
                    val name = it.target.orEmpty()
                    val error = when (val p = event.problem) {
                        null -> null
                        is SendProblem.NotPaired -> Message(R.string.send_not_paired, name)
                        is SendProblem.NotReceiving -> Message(R.string.send_not_receiving, name)
                        is SendProblem.Other -> Message(R.string.send_failed, p.reason)
                    }
                    SendState(error = error?.asError())
                }
                stopSelf()
            }
        }
    }

    override fun onDestroy() {
        val r = run
        run = null
        r?.stop()
        awake?.release()
        awake = null
        SenderState.update { SendState(error = it.error) }
        super.onDestroy()
    }

    // The activity asks for RECORD_AUDIO before it starts this service.
    @SuppressLint("MissingPermission")
    private fun openRecord(projection: MediaProjection): AudioRecord {
        val capture = AudioPlaybackCaptureConfiguration.Builder(projection)
            .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
            .addMatchingUsage(AudioAttributes.USAGE_GAME)
            .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
            .excludeUid(Process.myUid())
            .build()
        val format = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_FLOAT)
            .setSampleRate(RATE)
            .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
            .build()
        val min = AudioRecord.getMinBufferSize(RATE, AudioFormat.CHANNEL_IN_STEREO, AudioFormat.ENCODING_PCM_FLOAT)
        return AudioRecord.Builder()
            .setAudioPlaybackCaptureConfig(capture)
            .setAudioFormat(format)
            // Room for 100 ms: the reader may be late, the recording not.
            .setBufferSizeInBytes(maxOf(min, FRAME_BYTES * RATE / 10))
            .build()
    }

    private fun notification(): Notification {
        val state = SenderState.ui.value
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL_ID, text(R.string.channel_sending), NotificationManager.IMPORTANCE_LOW),
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val stop = PendingIntent.getService(
            this, 1, Intent(this, SenderService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_IMMUTABLE,
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_echosync)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(text(state.headline, state.target.orEmpty()))
            .setContentIntent(open)
            .addAction(0, text(R.string.send_stop), stop)
            .setOngoing(true)
            .setCategory(NotificationCompat.CATEGORY_SERVICE)
            .build()
    }

    /** Brings the notification up to date. */
    private fun refresh() =
        getSystemService(NotificationManager::class.java).notify(NOTIFICATION_ID, notification())

    /** The system's language, or the app's on Android 13+. */
    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        if (run != null) refresh()
    }

    companion object {
        private const val TAG = "EchoSync"
        private const val ACTION_STOP = "dev.echosync.android.STOP_SENDING"
        private const val ACTION_VOLUME = "dev.echosync.android.VOLUME"
        /** The app's language changed. */
        const val ACTION_REFRESH = "dev.echosync.android.REFRESH_SENDING"
        private const val EXTRA_PERCENT = "percent"
        private const val EXTRA_TARGET = "target"
        private const val EXTRA_CONSENT = "consent"
        private const val CHANNEL_ID = "sender"
        private const val NOTIFICATION_ID = 2
        private const val RATE = 48_000
        /** Stereo, 32-bit float. */
        private const val FRAME_BYTES = 8

        /** [consent]: what the system's capture dialog returned. */
        fun start(context: Context, target: String, consent: Intent) =
            ContextCompat.startForegroundService(
                context,
                Intent(context, SenderService::class.java)
                    .putExtra(EXTRA_TARGET, target)
                    .putExtra(EXTRA_CONSENT, consent),
            )

        /** Sets the receiver's volume; only while sending. */
        fun setVolume(context: Context, percent: Int) {
            context.startService(
                Intent(context, SenderService::class.java).setAction(ACTION_VOLUME).putExtra(EXTRA_PERCENT, percent),
            )
        }

        fun stop(context: Context) {
            context.stopService(Intent(context, SenderService::class.java))
        }
    }
}
