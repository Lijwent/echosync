package dev.echosync.android

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.echosync.ffi.MediaKey
import dev.echosync.ffi.RemotePlayer
import dev.echosync.ffi.forgetDevice
import dev.echosync.ffi.pairedDevices
import kotlin.math.roundToInt

class MainActivity : ComponentActivity() {
    private val settings by lazy { Settings(this) }

    /** A pairing link opened from another app, waiting for the user's OK. */
    private var linkToConfirm by mutableStateOf<String?>(null)

    /** The device to send to, while Android asks for the permissions. */
    private var sendTarget: String? = null
    private val micPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            if (granted) askToCapture()
            else SenderState.update { it.copy(error = "Android files capturing this phone's sound under the microphone permission: sending needs it") }
        }
    private val captureConsent =
        registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
            val (target, data) = sendTarget to result.data
            sendTarget = null
            if (Build.VERSION.SDK_INT >= 29 && result.resultCode == RESULT_OK && target != null && data != null) {
                settings.lastSentTo = target
                SenderService.start(this, target, data)
            }
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
        }
        ReceiverState.update { it.copy(paired = pairedDevices(filesDir.absolutePath)) }
        handleIntent(intent)
        // Opened from the launcher, not turned around or brought back.
        if (savedInstanceState == null && intent?.action == Intent.ACTION_MAIN) autoStart()
        setContent {
            val ctx = LocalContext.current
            val dark = isSystemInDarkTheme()
            val colors = when {
                Build.VERSION.SDK_INT >= 31 && dark -> dynamicDarkColorScheme(ctx)
                Build.VERSION.SDK_INT >= 31 -> dynamicLightColorScheme(ctx)
                dark -> darkColorScheme()
                else -> lightColorScheme()
            }
            MaterialTheme(colorScheme = colors) {
                Surface(Modifier.fillMaxSize()) {
                    val ui by ReceiverState.ui.collectAsStateWithLifecycle()
                    val send by SenderState.ui.collectAsStateWithLifecycle()
                    var scanning by remember { mutableStateOf(false) }
                    val cameraPermission = rememberLauncherForActivityResult(
                        ActivityResultContracts.RequestPermission(),
                    ) { granted ->
                        if (granted) scanning = true
                        else ReceiverState.update { it.copy(message = "Scanning needs the camera permission") }
                    }
                    if (scanning) {
                        BackHandler { scanning = false }
                        QrScanner(
                            onCode = { scanning = false; acceptInvite(it) },
                            onCancel = { scanning = false },
                        )
                    } else {
                        Screen(
                            ui = ui,
                            send = send,
                            name = ReceiverService.deviceName(this),
                            settings = settings,
                            onPort = ::changePort,
                            onStart = { startReceiver(null) },
                            onStop = { sendToService(ReceiverService.ACTION_STOP) },
                            onPair = { sendToService(ReceiverService.ACTION_PAIR) },
                            onScan = {
                                if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
                                    scanning = true
                                } else {
                                    cameraPermission.launch(Manifest.permission.CAMERA)
                                }
                            },
                            // Android 10: the first to let apps record others.
                            onSend = if (Build.VERSION.SDK_INT >= 29) ::sendTo else null,
                            onStopSending = ::stopSending,
                            onKey = { startService(ReceiverService.keyIntent(this, it)) },
                            onVolume = { if (Build.VERSION.SDK_INT >= 29) SenderService.setVolume(this, it) },
                            onForget = { fp ->
                                forgetDevice(filesDir.absolutePath, fp)
                                // The receiver closes a stream from it itself.
                                if (send.fingerprint == fp) stopSending()
                                ReceiverState.update { it.copy(paired = pairedDevices(filesDir.absolutePath)) }
                            },
                        )
                    }
                    linkToConfirm?.let { link ->
                        ConfirmInvite(
                            link = link,
                            onConfirm = { linkToConfirm = null; acceptInvite(link) },
                            onDismiss = { linkToConfirm = null },
                        )
                    }
                }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleIntent(intent)
    }

    private fun handleIntent(intent: Intent?) {
        val data = intent?.data?.toString()
        if (intent?.action == Intent.ACTION_VIEW && data?.startsWith(INVITE_PREFIX) == true) {
            // Any app or web page can open such a link: ask first.
            linkToConfirm = data
        }
        handleTestIntent(intent)
    }

    /** Pairs with the device in the scanned code, starting the receiver if needed. */
    private fun acceptInvite(link: String) {
        val i = Intent(this, ReceiverService::class.java)
            .setAction(ReceiverService.ACTION_INVITE)
            .putExtra(ReceiverService.EXTRA_LINK, link)
        if (ReceiverState.ui.value.running) startService(i) else ContextCompat.startForegroundService(this, i)
    }

    /** Sends this phone's sound to a paired device, once Android's dialogs are answered. */
    private fun sendTo(target: String) {
        sendTarget = target
        SenderState.update { it.copy(error = null) }
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) {
            askToCapture()
        } else {
            micPermission.launch(Manifest.permission.RECORD_AUDIO)
        }
    }

    private fun askToCapture() {
        val manager = getSystemService(MediaProjectionManager::class.java)
        captureConsent.launch(
            // Android 14+ would otherwise offer to share a single app first.
            if (Build.VERSION.SDK_INT >= 34) {
                manager.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
            } else {
                manager.createScreenCaptureIntent()
            },
        )
    }

    private fun stopSending() {
        if (Build.VERSION.SDK_INT >= 29) SenderService.stop(this)
    }

    /**
     * Debug builds only, for automated tests over adb:
     * `am start -n dev.echosync.android/.MainActivity --ez start true [--es record_wav PATH]`
     * and `--ez stop true`; `--es send_to NAME|HOST:PORT` and `--ez stop_sending true`.
     */
    private fun handleTestIntent(intent: Intent?) {
        if (!BuildConfig.DEBUG || intent == null) return
        if (intent.getBooleanExtra("stop", false)) sendToService(ReceiverService.ACTION_STOP)
        if (intent.getBooleanExtra("stop_sending", false)) stopSending()
        intent.getStringExtra("send_to")?.let { if (Build.VERSION.SDK_INT >= 29) sendTo(it) }
        if (intent.getBooleanExtra("start", false)) {
            startReceiver(intent.getStringExtra(ReceiverService.EXTRA_RECORD_WAV))
        }
    }

    /** Starts what ran last, if the user wants that and nothing runs. */
    private fun autoStart() {
        if (!settings.autoStart || ReceiverState.ui.value.running || SenderState.ui.value.target != null) return
        val target = settings.lastSentTo
        if (target != null && Build.VERSION.SDK_INT >= 29) sendTo(target) else startReceiver(null)
    }

    /** Receives on another port, at once if the receiver runs. */
    private fun changePort(port: Int) {
        settings.port = port
        if (ReceiverState.ui.value.running) {
            stopService(Intent(this, ReceiverService::class.java))
            startReceiver(null)
        }
    }

    private fun startReceiver(recordWav: String?) {
        settings.lastSentTo = null
        val i = Intent(this, ReceiverService::class.java)
        recordWav?.let { i.putExtra(ReceiverService.EXTRA_RECORD_WAV, it) }
        ContextCompat.startForegroundService(this, i)
    }

    private fun sendToService(action: String) {
        if (ReceiverState.ui.value.running) {
            startService(Intent(this, ReceiverService::class.java).setAction(action))
        }
    }
}

@Composable
private fun Screen(
    ui: UiState,
    send: SendState,
    name: String,
    settings: Settings,
    onPort: (Int) -> Unit,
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
    Column(
        Modifier
            .safeDrawingPadding()
            .verticalScroll(rememberScrollState())
            .padding(20.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        Text("EchoSync", style = MaterialTheme.typography.headlineMedium, fontWeight = FontWeight.SemiBold)
        Text(
            buildString {
                append(name)
                ui.fingerprint?.let { append(" · $it") }
            },
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )

        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                val headline = when {
                    !ui.running -> "Stopped"
                    ui.sender != null -> "Playing from ${ui.sender}"
                    else -> "Waiting for a sender"
                }
                Text(headline, style = MaterialTheme.typography.titleLarge)
                if (ui.running) {
                    ui.listening?.let { addr ->
                        Text("Listening on $addr" + if (ui.discoverable) "" else " (not discoverable)")
                    }
                    ui.stream?.let { Text(it, color = MaterialTheme.colorScheme.onSurfaceVariant) }
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (ui.running) {
                        Button(onClick = onStop) { Text("Stop") }
                    } else {
                        Button(onClick = onStart) { Text("Start receiving") }
                    }
                }
            }
        }

        ui.player?.let { if (ui.sender != null) PlayerCard(it, onKey) }
        if (send.target != null) SendingCard(send, onStopSending, onVolume)
        send.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }

        // Pairing with a phone is always the phone scanning. The PIN is for
        // when the camera cannot be used.
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(onClick = onScan) { Text("Pair a device") }
            if (ui.running && ui.pin == null) {
                TextButton(onClick = onPair) { Text("Use a PIN instead") }
            }
        }

        if (ui.running && ui.pin != null) PairingCard(ui.pin, ui.link)
        ui.status?.let { if (ui.sender != null) StatsCard(it) }
        ui.message?.let { Text(it, color = MaterialTheme.colorScheme.error) }

        if (ui.paired.isNotEmpty()) {
            Text("Paired devices", style = MaterialTheme.typography.titleMedium)
            ui.paired.forEach { p ->
                Row(Modifier.fillMaxWidth(), verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text(p.name)
                        Text(p.fingerprint, style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                    if (onSend != null) {
                        TextButton(
                            onClick = { onSend(p.name) },
                            enabled = send.target != p.name,
                        ) { Text("Send") }
                    }
                    TextButton(onClick = { onForget(p.fingerprint) }) { Text("Forget") }
                }
            }
        }

        SettingsCard(settings, canSend = onSend != null, onPort)
    }
}

@Composable
private fun SettingsCard(settings: Settings, canSend: Boolean, onPort: (Int) -> Unit) {
    var auto by remember { mutableStateOf(settings.autoStart) }
    var port by remember { mutableStateOf(settings.port) }
    var typed by remember { mutableStateOf(port.toString()) }
    val keyboard = LocalSoftwareKeyboardController.current
    val focus = LocalFocusManager.current
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("Settings", style = MaterialTheme.typography.titleMedium)
            Row(
                Modifier.fillMaxWidth().toggleable(auto, role = Role.Switch) {
                    auto = it
                    settings.autoStart = it
                },
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Column(Modifier.weight(1f)) {
                    Text("Start when the app opens")
                    Text(
                        if (canSend) "Receives, or sends to the same device, whichever you did last. Android asks before each sending."
                        else "Starts receiving.",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Switch(checked = auto, onCheckedChange = null)
            }
            val value = typed.toIntOrNull()?.takeIf { it in Settings.PORTS }
            val apply = {
                if (value != null && value != port) {
                    port = value
                    onPort(value)
                }
                keyboard?.hide()
                focus.clearFocus()
            }
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                OutlinedTextField(
                    value = typed,
                    onValueChange = { t -> typed = t.filter(Char::isDigit).take(5) },
                    label = { Text("Port to receive on (UDP)") },
                    isError = value == null,
                    supportingText = if (value == null) {
                        { Text("From ${Settings.PORTS.first} to ${Settings.PORTS.last}") }
                    } else null,
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number, imeAction = ImeAction.Done),
                    keyboardActions = KeyboardActions(onDone = { apply() }),
                    modifier = Modifier.weight(1f),
                )
                TextButton(onClick = apply, enabled = value != null && value != port) { Text("Change") }
            }
        }
    }
}

/** The media player on the sending device. */
@Composable
private fun PlayerCard(p: RemotePlayer, onKey: (MediaKey) -> Unit) {
    Card(Modifier.fillMaxWidth()) {
        Row(
            Modifier.padding(start = 16.dp, top = 8.dp, bottom = 8.dp, end = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(p.title.ifEmpty { p.app }, maxLines = 1, overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.titleMedium)
                if (p.title.isNotEmpty()) {
                    Text(p.artist.ifEmpty { p.app }, maxLines = 1, overflow = TextOverflow.Ellipsis,
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            MediaButton(R.drawable.ic_previous, "Previous", p.canPrevious) { onKey(MediaKey.PREVIOUS) }
            if (p.playing) MediaButton(R.drawable.ic_pause, "Pause", p.canPlayPause) { onKey(MediaKey.PAUSE) }
            else MediaButton(R.drawable.ic_play, "Play", p.canPlayPause) { onKey(MediaKey.PLAY) }
            MediaButton(R.drawable.ic_next, "Next", p.canNext) { onKey(MediaKey.NEXT) }
        }
    }
}

@Composable
private fun MediaButton(icon: Int, label: String, enabled: Boolean, onClick: () -> Unit) {
    IconButton(onClick = onClick, enabled = enabled) { Icon(painterResource(icon), contentDescription = label) }
}

/** Follows [volume], except while the finger is on it. */
@Composable
private fun VolumeSlider(volume: Int, label: String, onVolume: (Int) -> Unit) {
    var dragged by remember { mutableStateOf<Float?>(null) }
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
        Text(label, color = MaterialTheme.colorScheme.onSurfaceVariant)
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
private fun SendingCard(send: SendState, onStop: () -> Unit, onVolume: (Int) -> Unit) {
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(
                if (send.connected) "Sending to ${send.target}" else "Connecting to ${send.target}",
                style = MaterialTheme.typography.titleLarge,
            )
            send.status?.let { Text(it, color = MaterialTheme.colorScheme.onSurfaceVariant) }
            send.volume?.let { VolumeSlider(it, "Volume there", onVolume) }
            Button(onClick = onStop) { Text("Stop sending") }
        }
    }
}

@Composable
private fun PairingCard(pin: String, link: String?) {
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text("Pair with a PIN", style = MaterialTheme.typography.titleMedium)
            Text("On the PC, choose \"Pair a device\", then \"With another computer\", and type this PIN:")
            Text(
                "${pin.take(3)} ${pin.drop(3)}",
                fontSize = 44.sp, fontFamily = FontFamily.Monospace, fontWeight = FontWeight.Bold,
            )
            link?.let {
                Text("or: echosync send ${hostOf(it)} --pin $pin",
                    fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}

@Composable
private fun StatsCard(s: dev.echosync.ffi.ReceiverStatus) {
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text("Stream", style = MaterialTheme.typography.titleMedium)
            Stat("Buffer", "${s.levelMs} / ${s.targetMs} ms (${s.mode})")
            Stat("Jitter", "%.1f ms, peak %.0f ms".format(s.jitterMs, s.spikeMs))
            Stat("Clock drift", "%+.0f ppm".format(s.driftPpm))
            Stat("Round trip", "%.1f ms".format(s.rttMs))
            Stat("Bitrate", "%.0f kbps".format(s.kbps))
            Stat("Underruns", "${s.underruns}")
            Stat("Concealed", "${s.concealed} lost, ${s.stretched} stretched, ${s.trimmed} trimmed")
            Stat("Device underruns", "${s.deviceUnderrunMs} ms")
        }
    }
}

@Composable
private fun Stat(label: String, value: String) {
    Row(Modifier.fillMaxWidth()) {
        Text(label, Modifier.weight(0.42f), color = MaterialTheme.colorScheme.onSurfaceVariant)
        Text(value, Modifier.weight(0.58f), style = MaterialTheme.typography.bodyMedium)
    }
}

@Composable
private fun ConfirmInvite(link: String, onConfirm: () -> Unit, onDismiss: () -> Unit) {
    val uri = Uri.parse(link)
    val name = uri.getQueryParameter("name")?.takeIf { it.isNotBlank() } ?: "this device"
    // Same short form as `echosync devices`: the first 16 hex digits in fours.
    val id = uri.getQueryParameter("fp").orEmpty().take(16).chunked(4).joinToString("-")
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Pair with $name?") },
        text = { Text("Device ID $id. Only continue if you just scanned the code on your own PC.") },
        confirmButton = { TextButton(onClick = onConfirm) { Text("Pair") } },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } },
    )
}

/** `HOST:PORT` from an `echosync://HOST:PORT?...` link. */
private fun hostOf(link: String): String = link.removePrefix("echosync://").substringBefore('?')
