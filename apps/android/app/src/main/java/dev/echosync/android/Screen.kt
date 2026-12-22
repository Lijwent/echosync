package dev.echosync.android

import android.net.Uri
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import dev.echosync.ffi.MediaKey
import dev.echosync.ffi.PairedDevice
import dev.echosync.ffi.ReceiverStatus
import dev.echosync.ffi.RemotePlayer
import kotlin.math.roundToInt

/** The main screen: the same parts in the same words as the desktop app's. */
@Composable
fun Screen(
    ui: UiState,
    send: SendState,
    name: String,
    settings: Settings,
    onPort: (Int) -> Unit,
    onTheme: (String) -> Unit,
    onLanguage: (String) -> Unit,
    onStart: () -> Unit,
    onStop: () -> Unit,
    onPair: () -> Unit,
    onScan: () -> Unit,
    onSend: ((String) -> Unit)?,
    onStopSending: () -> Unit,
    onKey: (MediaKey) -> Unit,
    onVolume: (Int) -> Unit,
    onForget: (String) -> Unit,
) {
    // Sending is started from the list of devices, and shows at the top.
    val scroll = rememberScrollState()
    LaunchedEffect(send.target, send.error) {
        if (send.target != null || send.error != null) scroll.animateScrollTo(0)
    }
    Column(
        Modifier
            .fillMaxWidth()
            .safeDrawingPadding()
            .verticalScroll(scroll)
            .padding(16.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        // On a tablet, lines would get too long to read.
        Column(Modifier.widthIn(max = 600.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Column(Modifier.padding(horizontal = 4.dp)) {
                Text(
                    stringResource(R.string.app_name),
                    style = MaterialTheme.typography.headlineSmall, fontWeight = FontWeight.SemiBold,
                    modifier = Modifier.semantics { heading() },
                )
                Muted(listOfNotNull(name, ui.fingerprint, "v${BuildConfig.VERSION_NAME}").joinToString(" · "))
            }

            if (send.target != null || send.error != null) SendingCard(send, onStopSending, onVolume)
            ReceivingCard(ui, onStart, onStop, onKey)
            DevicesCard(ui, send, onScan, onPair, onSend, onForget)
            SettingsCard(settings, canSend = onSend != null, onPort, onTheme, onLanguage)
            HelpCard()
        }
    }
}

/** A button next to, or instead of, the main one. */
@Composable
private fun SecondaryButton(onClick: () -> Unit, modifier: Modifier = Modifier, content: @Composable RowScope.() -> Unit) =
    OutlinedButton(
        onClick, modifier,
        colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.onSurface),
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outline),
        content = content,
    )

/** One part of the screen, with its title. */
@Composable
private fun Section(title: String, content: @Composable ColumnScope.() -> Unit) {
    Card(
        Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainer),
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
    ) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Text(
                title, style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold,
                modifier = Modifier.semantics { heading() },
            )
            content()
        }
    }
}

@Composable
private fun Muted(text: String, modifier: Modifier = Modifier) = Text(
    text, modifier, color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium,
)

/** What is going on: read out when it changes. */
@Composable
private fun State(text: String) = Text(text, Modifier.semantics { liveRegion = LiveRegionMode.Polite })

/** Read out at once if it is an error. */
@Composable
private fun Notice(message: Message) = Text(
    message.text(),
    color = if (message.error) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface,
    modifier = Modifier.semantics {
        liveRegion = if (message.error) LiveRegionMode.Assertive else LiveRegionMode.Polite
    },
)

@Composable
private fun ReceivingCard(ui: UiState, onStart: () -> Unit, onStop: () -> Unit, onKey: (MediaKey) -> Unit) {
    Section(stringResource(R.string.receive_title)) {
        State(
            when {
                !ui.running -> stringResource(R.string.receive_off)
                ui.sender != null -> stringResource(R.string.receive_playing_from, ui.sender)
                else -> stringResource(R.string.receive_waiting)
            },
        )
        ui.message?.let { Notice(it) }
        if (ui.running && ui.sender == null) {
            ui.listening?.let { Muted(stringResource(R.string.receive_listening, it)) }
            if (!ui.discoverable) Muted(stringResource(R.string.receive_not_discoverable))
        }
        if (ui.sender != null) ui.player?.let { Player(it, onKey) }
        if (ui.running) {
            SecondaryButton(onClick = onStop, Modifier.fillMaxWidth()) { Text(stringResource(R.string.receive_stop)) }
        } else {
            Button(onClick = onStart, Modifier.fillMaxWidth()) { Text(stringResource(R.string.receive_start)) }
        }
        if (ui.sender != null) ui.status?.let { Stats(it, ui.stream) }
    }
}

/** The media player on the sending device. */
@Composable
private fun Player(p: RemotePlayer, onKey: (MediaKey) -> Unit) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(
                p.title.ifEmpty { p.app }, maxLines = 1, overflow = TextOverflow.Ellipsis,
                fontWeight = FontWeight.SemiBold,
            )
            if (p.title.isNotEmpty()) {
                Text(
                    p.artist.ifEmpty { p.app }, maxLines = 1, overflow = TextOverflow.Ellipsis,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        MediaButton(R.drawable.ic_previous, R.string.player_previous, p.canPrevious) { onKey(MediaKey.PREVIOUS) }
        if (p.playing) MediaButton(R.drawable.ic_pause, R.string.player_pause, p.canPlayPause) { onKey(MediaKey.PAUSE) }
        else MediaButton(R.drawable.ic_play, R.string.player_play, p.canPlayPause) { onKey(MediaKey.PLAY) }
        MediaButton(R.drawable.ic_next, R.string.player_next, p.canNext) { onKey(MediaKey.NEXT) }
    }
}

@Composable
private fun MediaButton(icon: Int, label: Int, enabled: Boolean, onClick: () -> Unit) {
    IconButton(onClick = onClick, enabled = enabled) {
        Icon(painterResource(icon), contentDescription = stringResource(label))
    }
}

@Composable
private fun SendingCard(send: SendState, onStop: () -> Unit, onVolume: (Int) -> Unit) {
    Section(stringResource(R.string.send_title)) {
        if (send.target != null) {
            State(stringResource(send.headline, send.target))
            send.status?.let { Muted(it.text()) }
            send.volume?.let { VolumeSlider(it, stringResource(R.string.send_volume), onVolume) }
        }
        send.error?.let { Notice(it) }
        if (send.target != null) {
            SecondaryButton(onClick = onStop, Modifier.fillMaxWidth()) { Text(stringResource(R.string.send_stop)) }
        }
    }
}

/** Follows [volume], except while the finger is on it. */
@Composable
private fun VolumeSlider(volume: Int, label: String, onVolume: (Int) -> Unit) {
    var dragged by remember { mutableStateOf<Float?>(null) }
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
        Muted(label)
        Slider(
            value = dragged ?: volume.toFloat(),
            onValueChange = { dragged = it; onVolume(it.roundToInt()) },
            onValueChangeFinished = { dragged = null },
            valueRange = 0f..100f,
            modifier = Modifier.weight(1f).semantics { contentDescription = label },
        )
    }
}

@Composable
private fun DevicesCard(
    ui: UiState,
    send: SendState,
    onScan: () -> Unit,
    onPair: () -> Unit,
    onSend: ((String) -> Unit)?,
    onForget: (String) -> Unit,
) {
    Section(stringResource(R.string.devices_title)) {
        if (ui.paired.isEmpty()) Muted(stringResource(R.string.devices_none))
        ui.paired.forEach { Device(it, send, onSend, onForget) }
        // Pairing with a phone is always the phone scanning. The PIN is for
        // when the camera cannot be used.
        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (ui.paired.isEmpty()) Button(onClick = onScan) { Text(stringResource(R.string.pair_title)) }
            else SecondaryButton(onClick = onScan) { Text(stringResource(R.string.pair_title)) }
            if (ui.running && ui.pin == null) {
                TextButton(onClick = onPair) { Text(stringResource(R.string.pair_use_pin)) }
            }
        }
        if (ui.running && ui.pin != null) PairingPin(ui.pin, ui.link)
    }
}

@Composable
private fun Device(p: PairedDevice, send: SendState, onSend: ((String) -> Unit)?, onForget: (String) -> Unit) {
    // Forgetting takes two taps.
    var sure by remember(p.fingerprint) { mutableStateOf(false) }
    val sendHint = stringResource(R.string.devices_send_hint, p.name)
    val forgetHint = stringResource(if (sure) R.string.devices_forget_sure_hint else R.string.devices_forget_hint, p.name)
    val names = @Composable { modifier: Modifier ->
        Column(modifier) {
            Text(p.name, fontWeight = FontWeight.SemiBold)
            Text(
                p.fingerprint, style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
    // With large text, the buttons go below the name.
    val large = LocalDensity.current.fontScale > 1.5f
    if (large) names(Modifier)
    Row(verticalAlignment = Alignment.CenterVertically) {
        if (!large) names(Modifier.weight(1f))
        if (onSend != null) {
            TextButton(
                onClick = { onSend(p.name) }, enabled = send.target != p.name,
                modifier = Modifier.semantics { contentDescription = sendHint },
            ) { Text(stringResource(R.string.devices_send)) }
        }
        TextButton(
            onClick = { if (sure) onForget(p.fingerprint) else sure = true },
            modifier = Modifier.semantics { contentDescription = forgetHint },
        ) {
            if (sure) Text(stringResource(R.string.devices_forget_sure), color = MaterialTheme.colorScheme.error)
            else Text(stringResource(R.string.devices_forget))
        }
    }
}

@Composable
private fun PairingPin(pin: String, link: String?) {
    Text(
        stringResource(R.string.pair_pin_title), fontWeight = FontWeight.SemiBold,
        modifier = Modifier.semantics { heading() },
    )
    Text(stringResource(R.string.pair_pin_how))
    Text(
        "${pin.take(3)} ${pin.drop(3)}",
        fontSize = 40.sp, fontFamily = FontFamily.Monospace, fontWeight = FontWeight.Bold,
        // Digit by digit, not as a number.
        modifier = Modifier.semantics { contentDescription = pin.toList().joinToString(" ") },
    )
    link?.let {
        Text(
            stringResource(R.string.pair_pin_cli, "echosync send ${hostOf(it)} --pin $pin"),
            fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall,
        )
    }
}

@Composable
private fun SettingsCard(
    settings: Settings,
    canSend: Boolean,
    onPort: (Int) -> Unit,
    onTheme: (String) -> Unit,
    onLanguage: (String) -> Unit,
) {
    var auto by remember { mutableStateOf(settings.autoStart) }
    var theme by remember { mutableStateOf(settings.theme) }
    val context = LocalContext.current
    val system = "" to stringResource(R.string.settings_system)
    Section(stringResource(R.string.settings_title)) {
        Choice(
            stringResource(R.string.settings_language),
            listOf(system) + Language.CODES.map { it to Language.nameOf(it) },
            Language.chosen(context), onLanguage,
        )
        Choice(
            stringResource(R.string.settings_theme),
            listOf(
                system,
                "light" to stringResource(R.string.settings_theme_light),
                "dark" to stringResource(R.string.settings_theme_dark),
            ),
            theme,
        ) { theme = it; onTheme(it) }
        Row(
            Modifier.fillMaxWidth().toggleable(auto, role = Role.Switch) {
                auto = it
                settings.autoStart = it
            },
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Column(Modifier.weight(1f)) {
                Text(stringResource(R.string.settings_auto_start))
                Text(
                    stringResource(
                        if (canSend) R.string.settings_auto_start_send else R.string.settings_auto_start_receive,
                    ),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            Switch(checked = auto, onCheckedChange = null)
        }
        PortSetting(settings, onPort)
    }
}

/** A setting with a few values: a line that opens a menu. */
@Composable
private fun Choice(label: String, values: List<Pair<String, String>>, chosen: String, onChoose: (String) -> Unit) {
    var open by remember { mutableStateOf(false) }
    val current = (values.find { it.first == chosen } ?: values.first()).second
    Box {
        // Read out as one: "Language, English".
        Row(
            Modifier
                .fillMaxWidth()
                .heightIn(min = 48.dp)
                .clickable(role = Role.DropdownList) { open = true },
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(label, Modifier.weight(1f))
            Text(current, color = MaterialTheme.colorScheme.primary, fontWeight = FontWeight.SemiBold)
        }
        DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
            values.forEach { (value, text) ->
                DropdownMenuItem(
                    text = {
                        Text(text, fontWeight = if (text == current) FontWeight.SemiBold else FontWeight.Normal)
                    },
                    onClick = {
                        open = false
                        if (value != chosen) onChoose(value)
                    },
                )
            }
        }
    }
}

@Composable
private fun PortSetting(settings: Settings, onPort: (Int) -> Unit) {
    var port by remember { mutableStateOf(settings.port) }
    var typed by remember { mutableStateOf(port.toString()) }
    val keyboard = LocalSoftwareKeyboardController.current
    val focus = LocalFocusManager.current
    val value = typed.toIntOrNull()?.takeIf { it in Settings.PORTS }
    val apply = {
        if (value != null && value != port) {
            port = value
            onPort(value)
        }
        keyboard?.hide()
        focus.clearFocus()
    }
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
        OutlinedTextField(
            value = typed,
            onValueChange = { t -> typed = t.filter(Char::isDigit).take(5) },
            label = { Text(stringResource(R.string.settings_port)) },
            isError = value == null,
            supportingText = if (value == null) {
                { Text(stringResource(R.string.settings_port_range, Settings.PORTS.first, Settings.PORTS.last)) }
            } else null,
            singleLine = true,
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number, imeAction = ImeAction.Done),
            keyboardActions = KeyboardActions(onDone = { apply() }),
            modifier = Modifier.weight(1f),
        )
        TextButton(onClick = apply, enabled = value != null && value != port) {
            Text(stringResource(R.string.settings_port_change))
        }
    }
}

@Composable
private fun HelpCard() {
    var open by rememberSaveable { mutableStateOf(false) }
    Section(stringResource(R.string.help_title)) {
        AnimatedVisibility(open) {
            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                HelpEntry(R.string.help_no_answer, R.string.help_no_answer_1, R.string.help_no_answer_2, R.string.help_no_answer_3)
                HelpEntry(R.string.help_pair_again, R.string.help_pair_again_1)
                HelpEntry(R.string.help_late, R.string.help_late_1)
                HelpEntry(R.string.help_silent, R.string.help_silent_1)
                HelpEntry(R.string.help_port, R.string.help_port_1)
            }
        }
        SecondaryButton(onClick = { open = !open }) {
            Text(stringResource(if (open) R.string.help_hide else R.string.help_show))
        }
    }
}

@Composable
private fun HelpEntry(title: Int, vararg texts: Int) {
    Text(
        stringResource(title), fontWeight = FontWeight.SemiBold,
        modifier = Modifier.padding(top = 6.dp).semantics { heading() },
    )
    texts.forEach { Muted(stringResource(it)) }
}

@Composable
private fun Stats(s: ReceiverStatus, stream: Message?) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        stream?.let { Stat(R.string.stat_title, it.text()) }
        val mode = stringResource(if (s.mode == "live") R.string.mode_live else R.string.mode_media)
        Stat(R.string.stat_buffer, stringResource(R.string.stat_buffer_value, s.levelMs.toLong(), s.targetMs.toLong(), mode))
        Stat(R.string.stat_jitter, stringResource(R.string.stat_jitter_value, s.jitterMs, s.spikeMs))
        Stat(R.string.stat_drift, stringResource(R.string.stat_drift_value, s.driftPpm))
        Stat(R.string.stat_round_trip, stringResource(R.string.stat_round_trip_value, s.rttMs))
        Stat(R.string.stat_bitrate, stringResource(R.string.stat_bitrate_value, s.kbps))
        Stat(R.string.stat_dropouts, "${s.underruns}")
        Stat(
            R.string.stat_concealed,
            stringResource(R.string.stat_concealed_value, s.concealed.toLong(), s.stretched.toLong(), s.trimmed.toLong()),
        )
        Stat(R.string.stat_device, stringResource(R.string.stat_device_value, s.deviceUnderrunMs.toLong()))
    }
}

@Composable
private fun Stat(label: Int, value: String) {
    // Read out as one: "Buffer, 350 / 400 ms".
    Row(Modifier.fillMaxWidth().semantics(mergeDescendants = true) {}) {
        Muted(stringResource(label), Modifier.weight(0.42f))
        Text(value, Modifier.weight(0.58f), style = MaterialTheme.typography.bodyMedium)
    }
}

@Composable
fun ConfirmInvite(link: String, onConfirm: () -> Unit, onDismiss: () -> Unit) {
    val uri = Uri.parse(link)
    val name = uri.getQueryParameter("name")?.takeIf { it.isNotBlank() } ?: stringResource(R.string.pair_confirm_unknown)
    // Same short form as `echosync devices`: the first 16 hex digits in fours.
    val id = uri.getQueryParameter("fp").orEmpty().take(16).chunked(4).joinToString("-")
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.pair_confirm_title, name)) },
        text = { Text(stringResource(R.string.pair_confirm, id)) },
        confirmButton = { TextButton(onClick = onConfirm) { Text(stringResource(R.string.pair_accept)) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.pair_cancel)) } },
    )
}

/** `HOST:PORT` from an `echosync://HOST:PORT?...` link. */
private fun hostOf(link: String): String = link.removePrefix("echosync://").substringBefore('?')
