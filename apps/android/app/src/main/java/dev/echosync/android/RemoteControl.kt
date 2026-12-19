package dev.echosync.android

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.media.AudioManager
import android.media.MediaMetadata
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.os.Handler
import android.os.Looper
import android.util.Log
import androidx.core.content.ContextCompat
import dev.echosync.ffi.MediaKey
import dev.echosync.ffi.RemotePlayer
import kotlin.math.roundToInt

/**
 * Makes the sending device's player look like one on this phone: the lock
 * screen, the notification and headphone buttons show and control it. Also
 * keeps the sender told of this phone's media volume. Main thread only.
 */
class RemoteControl(
    private val context: Context,
    private val onKey: (MediaKey) -> Unit,
    private val onVolume: (Int) -> Unit,
) {
    private val audio = context.getSystemService(AudioManager::class.java)
    private val session = MediaSession(context, "EchoSync")
    private var now: RemotePlayer? = null

    val token: MediaSession.Token get() = session.sessionToken

    private val changes = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            when (intent.action) {
                // Headphones unplugged or gone: like any player, do not go on
                // out loud.
                AudioManager.ACTION_AUDIO_BECOMING_NOISY -> if (now?.playing == true) onKey(MediaKey.PAUSE)
                else -> onVolume(volume())
            }
        }
    }

    init {
        session.setCallback(
            object : MediaSession.Callback() {
                override fun onPlay() = onKey(MediaKey.PLAY)
                override fun onPause() = onKey(MediaKey.PAUSE)
                override fun onStop() = onKey(MediaKey.PAUSE)
                override fun onSkipToNext() = onKey(MediaKey.NEXT)
                override fun onSkipToPrevious() = onKey(MediaKey.PREVIOUS)
            },
            Handler(Looper.getMainLooper()),
        )
        ContextCompat.registerReceiver(
            context, changes,
            IntentFilter().apply {
                addAction(AudioManager.ACTION_AUDIO_BECOMING_NOISY)
                // Not documented, but sent by every Android version; without
                // them the sender would only miss changes made here.
                addAction("android.media.VOLUME_CHANGED_ACTION")
                addAction("android.media.STREAM_DEVICES_CHANGED_ACTION")
            },
            // The system's own broadcasts still arrive.
            ContextCompat.RECEIVER_NOT_EXPORTED,
        )
    }

    /** The sender's player; null when it has none (or nobody sends). */
    fun show(player: RemotePlayer?, sender: String?) {
        now = player
        if (player == null) {
            session.isActive = false
            return
        }
        session.setMetadata(
            MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, player.title.ifEmpty { player.app })
                .putString(MediaMetadata.METADATA_KEY_ARTIST, player.artist.ifEmpty { sender })
                .build(),
        )
        var actions = 0L
        if (player.canPlayPause) {
            actions = actions or PlaybackState.ACTION_PLAY or PlaybackState.ACTION_PAUSE or
                PlaybackState.ACTION_PLAY_PAUSE
        }
        if (player.canNext) actions = actions or PlaybackState.ACTION_SKIP_TO_NEXT
        if (player.canPrevious) actions = actions or PlaybackState.ACTION_SKIP_TO_PREVIOUS
        session.setPlaybackState(
            PlaybackState.Builder()
                .setActions(actions)
                .setState(
                    if (player.playing) PlaybackState.STATE_PLAYING else PlaybackState.STATE_PAUSED,
                    PlaybackState.PLAYBACK_POSITION_UNKNOWN,
                    if (player.playing) 1f else 0f,
                )
                .build(),
        )
        session.isActive = true
    }

    /** The phone's media volume, in percent. */
    fun volume(): Int =
        (audio.getStreamVolume(AudioManager.STREAM_MUSIC) * 100f /
            audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC)).roundToInt()

    /** Sets it to the nearest step, and says what it became. */
    fun setVolume(percent: Int) {
        val max = audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC)
        try {
            audio.setStreamVolume(AudioManager.STREAM_MUSIC, (percent * max / 100f).roundToInt(), 0)
        } catch (e: SecurityException) {
            Log.w(ReceiverService.TAG, "volume not changed: ${e.message}") // "Do not disturb"
        }
        onVolume(volume())
    }

    fun release() {
        context.unregisterReceiver(changes)
        session.release()
    }
}
