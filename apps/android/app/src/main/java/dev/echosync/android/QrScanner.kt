package dev.echosync.android

import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/** A sender's pairing code, as `echosync send` shows it. */
const val INVITE_PREFIX = "echosync://pair?"

/**
 * Full-screen camera that looks for a sender's pairing QR code (shown by
 * `echosync send`) and calls [onCode] once with its text. Other QR codes are
 * ignored, with a hint.
 */
@Composable
fun QrScanner(onCode: (String) -> Unit, onCancel: () -> Unit) {
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    var hint by remember { mutableStateOf<Message?>(null) }
    val done = remember { AtomicBoolean(false) }
    val analysisThread = remember { Executors.newSingleThreadExecutor() }

    DisposableEffect(Unit) {
        onDispose {
            ProcessCameraProvider.getInstance(context).addListener(
                { ProcessCameraProvider.getInstance(context).get().unbindAll() },
                ContextCompat.getMainExecutor(context),
            )
            analysisThread.shutdown()
        }
    }

    Box(Modifier.fillMaxSize().background(Color.Black)) {
        AndroidView(
            modifier = Modifier.fillMaxSize(),
            factory = { ctx ->
                val view = PreviewView(ctx)
                val future = ProcessCameraProvider.getInstance(ctx)
                future.addListener({
                    val provider = future.get()
                    val preview = Preview.Builder().build().also { it.setSurfaceProvider(view.surfaceProvider) }
                    val analysis = ImageAnalysis.Builder()
                        .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                        .build()
                    analysis.setAnalyzer(analysisThread, QrAnalyzer { text ->
                        if (text.startsWith(INVITE_PREFIX)) {
                            if (done.compareAndSet(false, true)) view.post { onCode(text) }
                        } else {
                            view.post { hint = Message(R.string.pair_not_a_code) }
                        }
                    })
                    provider.unbindAll()
                    try {
                        provider.bindToLifecycle(owner, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
                    } catch (e: Exception) {
                        hint = Message(R.string.pair_no_camera, e.message.orEmpty())
                    }
                }, ContextCompat.getMainExecutor(ctx))
                view
            },
        )
        // Aiming frame.
        Box(
            Modifier
                .align(Alignment.Center)
                .size(260.dp)
                .border(3.dp, Color.White.copy(alpha = 0.8f), RoundedCornerShape(16.dp)),
        )
        Column(
            Modifier
                .align(Alignment.BottomCenter)
                .safeDrawingPadding()
                .fillMaxWidth()
                .background(Color.Black.copy(alpha = 0.6f))
                .padding(20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(
                stringResource(R.string.pair_scan),
                color = Color.White, textAlign = TextAlign.Center,
                // Nothing else is said when the camera opens.
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            )
            hint?.let {
                Text(
                    it.text(), color = Color(0xFFFBBF24), textAlign = TextAlign.Center,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Assertive },
                )
            }
            Button(onClick = onCancel) { Text(stringResource(R.string.pair_cancel)) }
        }
    }
}

/** Decodes QR codes from the camera's luminance plane. */
private class QrAnalyzer(private val onText: (String) -> Unit) : ImageAnalysis.Analyzer {
    private val reader = QRCodeReader()
    // Terminals often draw the code light-on-dark: try the inverted image too.
    private val hints = mapOf(
        DecodeHintType.TRY_HARDER to true,
        DecodeHintType.ALSO_INVERTED to true,
    )
    private var bytes = ByteArray(0)

    override fun analyze(image: ImageProxy) {
        image.use {
            val plane = it.planes[0]
            val stride = plane.rowStride
            val size = stride * it.height
            if (bytes.size != size) bytes = ByteArray(size)
            val buf = plane.buffer
            // The last row may stop at the image width rather than the stride.
            buf.get(bytes, 0, minOf(buf.remaining(), size))
            val source = PlanarYUVLuminanceSource(bytes, stride, it.height, 0, 0, it.width, it.height, false)
            try {
                onText(reader.decode(BinaryBitmap(HybridBinarizer(source)), hints).text)
            } catch (_: ReaderException) {
                // No code in this frame.
            } finally {
                reader.reset()
            }
        }
    }
}
