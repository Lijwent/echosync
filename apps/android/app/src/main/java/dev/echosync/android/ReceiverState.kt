package dev.echosync.android

import dev.echosync.ffi.PairedDevice
import dev.echosync.ffi.ReceiverStatus
import dev.echosync.ffi.RemotePlayer
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update

/** What the screen shows; written by [ReceiverService], read by [MainActivity]. */
data class UiState(
    val running: Boolean = false,
    /** Address the receiver listens on, once it does. */
    val listening: String? = null,
    /** This device's short ID. */
    val fingerprint: String? = null,
    /** Pairing PIN while pairing is open. */
    val pin: String? = null,
    /** `echosync://` link with address and PIN (for the PC's `echosync send`). */
    val link: String? = null,
    /** Name of the sender currently streaming. */
    val sender: String? = null,
    /** Codec and frame size of the current stream. */
    val stream: Message? = null,
    val status: ReceiverStatus? = null,
    /** What the sender's media player plays. */
    val player: RemotePlayer? = null,
    val discoverable: Boolean = true,
    /** Last error or notable event. */
    val message: Message? = null,
    val paired: List<PairedDevice> = emptyList(),
)

object ReceiverState {
    private val state = MutableStateFlow(UiState())
    val ui: StateFlow<UiState> = state

    fun update(f: (UiState) -> UiState) = state.update(f)
}
