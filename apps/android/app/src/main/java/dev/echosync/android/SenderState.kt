package dev.echosync.android

import androidx.annotation.StringRes
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update

/** What the screen shows about sending; written by [SenderService]. */
data class SendState(
    /** The device being sent to (or connected to), while the service runs. */
    val target: String? = null,
    val connected: Boolean = false,
    /** It was connected, and is trying again. */
    val reconnecting: Boolean = false,
    /** The receiver's short ID, once connected. */
    val fingerprint: String? = null,
    val status: Message? = null,
    /** The receiver's volume in percent, once known. */
    val volume: Int? = null,
    /** Why sending ended, if it failed. */
    val error: Message? = null,
) {
    /** Takes the target's name. */
    @get:StringRes
    val headline: Int
        get() = when {
            connected -> R.string.send_sending_to
            reconnecting -> R.string.send_reconnecting
            else -> R.string.send_connecting
        }
}

object SenderState {
    private val state = MutableStateFlow(SendState())
    val ui: StateFlow<SendState> = state

    fun update(f: (SendState) -> SendState) = state.update(f)
}
