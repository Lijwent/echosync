package dev.echosync.android

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.Surface
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.echosync.ffi.forgetDevice
import dev.echosync.ffi.pairedDevices

class MainActivity : ComponentActivity() {
    private val settings by lazy { Settings(this) }

    /** A pairing link opened from another app, waiting for the user's OK. */
    private var linkToConfirm by mutableStateOf<String?>(null)

    /** The device to send to, while Android asks for the permissions. */
    private var sendTarget: String? = null
    private val micPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            if (granted) askToCapture()
            else SenderState.update { it.copy(error = Message(R.string.send_needs_mic).asError()) }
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

    /** "light", "dark", or "" for the system's. */
    private var theme by mutableStateOf("")

    override fun attachBaseContext(base: Context) {
        super.attachBaseContext(base)
        Language.override(base)?.let(::applyOverrideConfiguration)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        theme = settings.theme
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
            val dark = when (theme) {
                "light" -> false
                "dark" -> true
                else -> isSystemInDarkTheme()
            }
            // The status bar's icons have to show on our background.
            LaunchedEffect(dark) {
                val bars = SystemBarStyle.auto(Color.TRANSPARENT, Color.TRANSPARENT) { dark }
                enableEdgeToEdge(bars, bars)
            }
            EchoSyncTheme(dark) {
                Surface(Modifier.fillMaxSize()) {
                    val ui by ReceiverState.ui.collectAsStateWithLifecycle()
                    val send by SenderState.ui.collectAsStateWithLifecycle()
                    var scanning by remember { mutableStateOf(false) }
                    val cameraPermission = rememberLauncherForActivityResult(
                        ActivityResultContracts.RequestPermission(),
                    ) { granted ->
                        if (granted) scanning = true
                        else ReceiverState.update { it.copy(message = Message(R.string.pair_needs_camera).asError()) }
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
                            onTheme = { settings.theme = it; theme = it },
                            onLanguage = ::changeLanguage,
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

    private fun changeLanguage(code: String) {
        if (!Language.choose(this, code)) return
        // The notifications too.
        sendToService(ReceiverService.ACTION_REFRESH)
        if (Build.VERSION.SDK_INT >= 29 && SenderState.ui.value.target != null) {
            startService(Intent(this, SenderService::class.java).setAction(SenderService.ACTION_REFRESH))
        }
        recreate()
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
