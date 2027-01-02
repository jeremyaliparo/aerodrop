// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

package com.aerodrop.app

import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Size
import android.view.HapticFeedbackConstants
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.Camera
import androidx.camera.core.CameraSelector
import androidx.camera.core.FocusMeteringAction
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.core.TorchState
import androidx.camera.core.resolutionselector.AspectRatioStrategy
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.CompositingStrategy
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.min
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import kotlinx.coroutines.delay
import java.util.Locale
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs
import kotlin.math.roundToInt

private enum class ScannerVisualState {
    SCANNING,
    LOCKED,
    WARNING,
    ERROR,
}

class QrScanActivity : ComponentActivity() {
    companion object {
        const val EXTRA_QR_VALUE = "qr_value"
    }

    private lateinit var cameraExecutor: ExecutorService
    private val decoder = QrFrameDecoder()
    private val delivered = AtomicBoolean(false)
    private val mainHandler = Handler(Looper.getMainLooper())

    private var cameraProvider: ProcessCameraProvider? = null
    private var camera: Camera? = null
    private var previewViewRef: PreviewView? = null

    private var visualState by mutableStateOf(ScannerVisualState.SCANNING)
    private var statusMessage by mutableStateOf<String?>(null)
    private var errorMessage by mutableStateOf<String?>(null)
    private var hasFlashUnit by mutableStateOf(false)
    private var torchEnabled by mutableStateOf(false)
    private var currentZoom by mutableFloatStateOf(1f)
    private var minZoom by mutableFloatStateOf(1f)
    private var maxZoom by mutableFloatStateOf(1f)
    private var tapFocusPos by mutableStateOf<Offset?>(null)
    private var tapFocusSeq by mutableIntStateOf(0)
    private var decodingPhoto by mutableStateOf(false)

    @Volatile
    private var userAdjustedZoom = false

    @Volatile
    private var lastAutoZoomMs = 0L

    @Volatile
    private var lastAutoFocusMs = 0L

    @Volatile
    private var lastManualFocusMs = 0L

    @Volatile
    private var lastWarningHapticMs = 0L

    @Volatile
    private var isPreviewStreaming = false

    private val pickMediaLauncher = registerForActivityResult(
        ActivityResultContracts.PickVisualMedia(),
    ) { uri ->
        if (uri == null || delivered.get()) return@registerForActivityResult
        decodingPhoto = true
        statusMessage = "Reading photo..."
        visualState = ScannerVisualState.SCANNING
        cameraExecutor.execute {
            val decoded = decoder.decodeUri(contentResolver, uri)
            mainHandler.post {
                if (isFinishing || isDestroyed) return@post
                decodingPhoto = false
                if (decoded.isNullOrBlank()) {
                    showTemporaryWarning("No QR code found in photo")
                } else {
                    handleDecodedPayload(decoded)
                }
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
        )
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        cameraExecutor = Executors.newSingleThreadExecutor()

        val controller = (application as AerodropApp).controller
        setContent {
            val state by controller.state.collectAsState()
            AerodropTheme(themeMode = state.themeMode) {
                val pal = LocalAeroPalette.current

                // Clear temporary warning / hint messages after a short delay.
                LaunchedEffect(visualState, statusMessage) {
                    if (visualState == ScannerVisualState.WARNING && statusMessage != null) {
                        delay(2400L)
                        if (visualState == ScannerVisualState.WARNING && !delivered.get()) {
                            visualState = ScannerVisualState.SCANNING
                            statusMessage = null
                        }
                    } else if (visualState == ScannerVisualState.SCANNING &&
                        (statusMessage == "Zooming in on QR..." || statusMessage == "Hold steady...")
                    ) {
                        delay(1500L)
                        if (visualState == ScannerVisualState.SCANNING && !delivered.get() && !decodingPhoto) {
                            statusMessage = null
                        }
                    }
                }

                // Clear tap-to-focus ring after brief display.
                LaunchedEffect(tapFocusSeq) {
                    if (tapFocusPos != null) {
                        delay(900L)
                        tapFocusPos = null
                    }
                }

                // Gentle periodic center refocus while scanning without a lock.
                LaunchedEffect(Unit) {
                    while (true) {
                        delay(2600L)
                        if (delivered.get() || errorMessage != null || !isPreviewStreaming) continue
                        val now = SystemClock.elapsedRealtime()
                        if (now - lastManualFocusMs < 4000L) continue
                        if (now - lastAutoFocusMs < 2400L) continue
                        triggerCenterFocus()
                    }
                }

                QrScannerScreen(
                    accentColor = pal.cyan,
                    onlineColor = pal.online,
                    warningColor = pal.warning,
                    visualState = visualState,
                    statusMessage = statusMessage,
                    errorMessage = errorMessage,
                    hasFlashUnit = hasFlashUnit,
                    torchEnabled = torchEnabled,
                    currentZoom = currentZoom,
                    minZoom = minZoom,
                    maxZoom = maxZoom,
                    tapFocusPos = tapFocusPos,
                    decodingPhoto = decodingPhoto,
                    onBindPreviewView = { pv ->
                        previewViewRef = pv
                        bindCamera(pv)
                    },
                    onClose = {
                        setResult(RESULT_CANCELED)
                        finish()
                    },
                    onToggleTorch = { toggleTorch() },
                    onSetZoom = { ratio ->
                        userAdjustedZoom = true
                        setZoomRatio(ratio)
                    },
                    onPinchZoom = { zoomChange ->
                        userAdjustedZoom = true
                        setZoomRatio(currentZoom * zoomChange)
                    },
                    onTapToFocus = { offset ->
                        handleTapToFocus(offset)
                    },
                    onPickPhoto = {
                        if (!decodingPhoto && !delivered.get()) {
                            pickMediaLauncher.launch(
                                PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly),
                            )
                        }
                    },
                    onRetryCamera = {
                        errorMessage = null
                        visualState = ScannerVisualState.SCANNING
                        statusMessage = null
                        previewViewRef?.let { bindCamera(it) }
                    },
                )
            }
        }
    }

    private fun bindCamera(previewView: PreviewView) {
        val future = ProcessCameraProvider.getInstance(this)
        future.addListener({
            if (isFinishing || isDestroyed) return@addListener
            val provider = runCatching { future.get() }.getOrElse { e ->
                showCameraError("Camera unavailable: ${e.message ?: "unknown error"}")
                return@addListener
            }
            cameraProvider = provider

            val selector = when {
                runCatching { provider.hasCamera(CameraSelector.DEFAULT_BACK_CAMERA) }.getOrDefault(false) ->
                    CameraSelector.DEFAULT_BACK_CAMERA
                runCatching { provider.hasCamera(CameraSelector.DEFAULT_FRONT_CAMERA) }.getOrDefault(false) ->
                    CameraSelector.DEFAULT_FRONT_CAMERA
                else -> {
                    showCameraError("No camera found on this device")
                    return@addListener
                }
            }

            val preview = Preview.Builder()
                .build()
                .also { it.setSurfaceProvider(previewView.surfaceProvider) }

            val analysisResolution = ResolutionSelector.Builder()
                .setAspectRatioStrategy(AspectRatioStrategy.RATIO_16_9_FALLBACK_AUTO_STRATEGY)
                .setResolutionStrategy(
                    ResolutionStrategy(
                        Size(1920, 1080),
                        ResolutionStrategy.FALLBACK_RULE_CLOSEST_LOWER_THEN_HIGHER,
                    ),
                )
                .build()

            val analysis = ImageAnalysis.Builder()
                .setResolutionSelector(analysisResolution)
                .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                .build()
                .also { useCase ->
                    useCase.setAnalyzer(cameraExecutor) { image ->
                        try {
                            if (!delivered.get() && !decodingPhoto) {
                                val outcome = decoder.decodeImageProxy(image)
                                handleDecodeOutcome(outcome)
                            }
                        } finally {
                            image.close()
                        }
                    }
                }

            try {
                detachCameraObservers()
                provider.unbindAll()
                val boundCamera = provider.bindToLifecycle(this, selector, preview, analysis)
                camera = boundCamera
                errorMessage = null
                if (visualState == ScannerVisualState.ERROR) {
                    visualState = ScannerVisualState.SCANNING
                    statusMessage = null
                }

                hasFlashUnit = boundCamera.cameraInfo.hasFlashUnit()
                torchEnabled = false

                boundCamera.cameraInfo.zoomState.observe(this) { state ->
                    if (state != null) {
                        currentZoom = state.zoomRatio
                        minZoom = state.minZoomRatio
                        maxZoom = state.maxZoomRatio
                    }
                }
                boundCamera.cameraInfo.torchState.observe(this) { state ->
                    torchEnabled = (state == TorchState.ON)
                }
                previewView.previewStreamState.observe(this) { streamState ->
                    val streaming = streamState == PreviewView.StreamState.STREAMING
                    if (streaming && !isPreviewStreaming) {
                        isPreviewStreaming = true
                        triggerCenterFocus()
                    } else if (!streaming) {
                        isPreviewStreaming = false
                    }
                }
            } catch (e: Exception) {
                showCameraError("Camera unavailable: ${e.message ?: "could not start"}")
            }
        }, ContextCompat.getMainExecutor(this))
    }

    private fun detachCameraObservers() {
        camera?.cameraInfo?.zoomState?.removeObservers(this)
        camera?.cameraInfo?.torchState?.removeObservers(this)
        previewViewRef?.previewStreamState?.removeObservers(this)
    }

    private fun showCameraError(msg: String) {
        errorMessage = msg
        visualState = ScannerVisualState.ERROR
        statusMessage = null
    }

    private fun handleDecodeOutcome(outcome: QrDecodeOutcome) {
        when (outcome) {
            is QrDecodeOutcome.Decoded -> {
                mainHandler.post {
                    if (!isFinishing && !isDestroyed && !delivered.get()) {
                        handleDecodedPayload(outcome.text)
                    }
                }
            }
            is QrDecodeOutcome.DetectedUnreadable -> {
                val now = SystemClock.elapsedRealtime()
                if (!userAdjustedZoom && now - lastAutoZoomMs >= 700L) {
                    val nextZoom = computeAutoZoomStep(
                        detectedSpanPx = outcome.estimatedSpanPx,
                        searchShortSidePx = outcome.searchShortSidePx,
                        currentZoom = currentZoom,
                        maxZoom = maxZoom,
                    )
                    if (nextZoom != null) {
                        lastAutoZoomMs = now
                        mainHandler.post {
                            if (!delivered.get() && !isFinishing && !isDestroyed) {
                                setZoomRatio(nextZoom)
                                if (visualState == ScannerVisualState.SCANNING) {
                                    statusMessage = "Zooming in on QR..."
                                }
                            }
                        }
                        return
                    }
                }
                if (now - lastAutoFocusMs >= 1600L && now - lastManualFocusMs >= 2200L) {
                    mainHandler.post {
                        if (!delivered.get() && !isFinishing && !isDestroyed) {
                            triggerCenterFocus()
                            if (visualState == ScannerVisualState.SCANNING) {
                                statusMessage = "Hold steady..."
                            }
                        }
                    }
                }
            }
            QrDecodeOutcome.None -> Unit
        }
    }

    private fun handleDecodedPayload(raw: String) {
        when (val check = classifyScannedQr(raw)) {
            is QrPayloadCheck.ValidPairing -> {
                if (!delivered.compareAndSet(false, true)) return
                disableTorchQuietly()
                visualState = ScannerVisualState.LOCKED
                statusMessage = "Pairing code found!"
                performConfirmHaptic()
                mainHandler.postDelayed({
                    if (!isFinishing && !isDestroyed) {
                        setResult(RESULT_OK, Intent().putExtra(EXTRA_QR_VALUE, check.uri))
                        finish()
                    }
                }, 180L)
            }
            is QrPayloadCheck.WebLink -> {
                showTemporaryWarning("That's a web link, not a pairing QR")
            }
            is QrPayloadCheck.OtherQr -> {
                showTemporaryWarning("Not an aerodrop pairing QR")
            }
        }
    }

    private fun showTemporaryWarning(message: String) {
        if (delivered.get()) return
        visualState = ScannerVisualState.WARNING
        statusMessage = message
        val now = SystemClock.elapsedRealtime()
        if (now - lastWarningHapticMs >= 1800L) {
            lastWarningHapticMs = now
            performTickHaptic()
        }
    }

    private fun toggleTorch() {
        val cam = camera ?: return
        if (!cam.cameraInfo.hasFlashUnit()) return
        runCatching { cam.cameraControl.enableTorch(!torchEnabled) }
    }

    private fun disableTorchQuietly() {
        val cam = camera ?: return
        if (torchEnabled && cam.cameraInfo.hasFlashUnit()) {
            runCatching { cam.cameraControl.enableTorch(false) }
        }
    }

    private fun setZoomRatio(ratio: Float) {
        val cam = camera ?: return
        val clamped = ratio.coerceIn(minZoom, maxZoom)
        runCatching { cam.cameraControl.setZoomRatio(clamped) }
    }

    private fun triggerCenterFocus() {
        val cam = camera ?: return
        val pv = previewViewRef ?: return
        if (pv.width <= 0 || pv.height <= 0) return
        val factory = pv.meteringPointFactory
        val point = factory.createPoint(pv.width / 2f, pv.height / 2f)
        val action = FocusMeteringAction.Builder(
            point,
            FocusMeteringAction.FLAG_AF or FocusMeteringAction.FLAG_AE,
        )
            .setAutoCancelDuration(3, TimeUnit.SECONDS)
            .build()
        lastAutoFocusMs = SystemClock.elapsedRealtime()
        runCatching { cam.cameraControl.startFocusAndMetering(action) }
    }

    private fun handleTapToFocus(offset: Offset) {
        val cam = camera ?: return
        val pv = previewViewRef ?: return
        if (pv.width <= 0 || pv.height <= 0) return
        val point = pv.meteringPointFactory.createPoint(offset.x, offset.y)
        val action = FocusMeteringAction.Builder(
            point,
            FocusMeteringAction.FLAG_AF or FocusMeteringAction.FLAG_AE,
        )
            .setAutoCancelDuration(3, TimeUnit.SECONDS)
            .build()
        lastManualFocusMs = SystemClock.elapsedRealtime()
        tapFocusPos = offset
        tapFocusSeq++
        performTickHaptic()
        runCatching { cam.cameraControl.startFocusAndMetering(action) }
    }

    private fun performConfirmHaptic() {
        val view = window.decorView
        val constant = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            HapticFeedbackConstants.CONFIRM
        } else {
            HapticFeedbackConstants.LONG_PRESS
        }
        view.performHapticFeedback(constant)
    }

    private fun performTickHaptic() {
        window.decorView.performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
    }

    override fun onDestroy() {
        mainHandler.removeCallbacksAndMessages(null)
        disableTorchQuietly()
        detachCameraObservers()
        runCatching { cameraProvider?.unbindAll() }
        if (::cameraExecutor.isInitialized) {
            cameraExecutor.shutdown()
        }
        super.onDestroy()
    }
}

@Composable
private fun QrScannerScreen(
    accentColor: Color,
    onlineColor: Color,
    warningColor: Color,
    visualState: ScannerVisualState,
    statusMessage: String?,
    errorMessage: String?,
    hasFlashUnit: Boolean,
    torchEnabled: Boolean,
    currentZoom: Float,
    minZoom: Float,
    maxZoom: Float,
    tapFocusPos: Offset?,
    decodingPhoto: Boolean,
    onBindPreviewView: (PreviewView) -> Unit,
    onClose: () -> Unit,
    onToggleTorch: () -> Unit,
    onSetZoom: (Float) -> Unit,
    onPinchZoom: (Float) -> Unit,
    onTapToFocus: (Offset) -> Unit,
    onPickPhoto: () -> Unit,
    onRetryCamera: () -> Unit,
) {
    val targetFrameColor = when (visualState) {
        ScannerVisualState.LOCKED -> onlineColor
        ScannerVisualState.WARNING -> warningColor
        ScannerVisualState.ERROR -> warningColor
        ScannerVisualState.SCANNING -> accentColor
    }
    val frameColor by animateColorAsState(
        targetValue = targetFrameColor,
        animationSpec = tween(durationMillis = 180),
        label = "frameColor",
    )

    val scanTransition = rememberInfiniteTransition(label = "scanLine")
    val scanProgress by scanTransition.animateFloat(
        initialValue = 0.08f,
        targetValue = 0.92f,
        animationSpec = infiniteRepeatable(
            animation = tween(durationMillis = 1900, easing = FastOutSlowInEasing),
            repeatMode = RepeatMode.Reverse,
        ),
        label = "scanProgress",
    )

    val focusPulse by scanTransition.animateFloat(
        initialValue = 0.92f,
        targetValue = 1.0f,
        animationSpec = infiniteRepeatable(
            animation = tween(durationMillis = 420, easing = LinearEasing),
            repeatMode = RepeatMode.Reverse,
        ),
        label = "focusPulse",
    )

    BoxWithConstraints(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black),
    ) {
        val density = LocalDensity.current
        val cutoutSizeDp = (min(maxWidth, maxHeight) * 0.68f).coerceIn(220.dp, 300.dp)
        val cutoutSizePx = with(density) { cutoutSizeDp.toPx() }
        val cutoutRadiusPx = with(density) { 24.dp.toPx() }
        val screenWidthPx = with(density) { maxWidth.toPx() }
        val screenHeightPx = with(density) { maxHeight.toPx() }
        val cutoutCenterY = screenHeightPx * 0.48f

        // Fullscreen hardware-accelerated SurfaceView preview.
        if (errorMessage == null) {
            AndroidView(
                modifier = Modifier.fillMaxSize(),
                factory = { ctx ->
                    PreviewView(ctx).apply {
                        implementationMode = PreviewView.ImplementationMode.PERFORMANCE
                        scaleType = PreviewView.ScaleType.FILL_CENTER
                        onBindPreviewView(this)
                    }
                },
            )
        }

        // Gesture layer for unified pinch-to-zoom and tap-to-focus.
        if (errorMessage == null) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .pointerInput(Unit) {
                        val touchSlop = viewConfiguration.touchSlop
                        awaitEachGesture {
                            val down = awaitFirstDown(requireUnconsumed = false)
                            val downPos = down.position
                            var hasMultiTouch = false
                            var maxMove = 0f

                            while (true) {
                                val event = awaitPointerEvent()
                                val pressedCount = event.changes.count { it.pressed }
                                if (pressedCount == 0) break
                                if (pressedCount >= 2) {
                                    hasMultiTouch = true
                                    val zoomChange = event.calculateZoom()
                                    if (abs(zoomChange - 1f) > 0.005f) {
                                        onPinchZoom(zoomChange)
                                        event.changes.forEach { it.consume() }
                                    }
                                } else if (!hasMultiTouch) {
                                    val change = event.changes.firstOrNull()
                                    if (change != null) {
                                        val dist = (change.position - downPos).getDistance()
                                        if (dist > maxMove) maxMove = dist
                                    }
                                }
                            }

                            if (!hasMultiTouch && maxMove < touchSlop) {
                                onTapToFocus(downPos)
                            }
                        }
                    },
            )
        }

        // Dark scrim with a true transparent rounded-rect cutout.
        Canvas(
            modifier = Modifier
                .fillMaxSize()
                .graphicsLayer(compositingStrategy = CompositingStrategy.Offscreen),
        ) {
            drawRect(color = Color(0x99050914))
            if (errorMessage == null) {
                val left = (size.width - cutoutSizePx) / 2f
                val top = cutoutCenterY - cutoutSizePx / 2f
                drawRoundRect(
                    color = Color.Transparent,
                    topLeft = Offset(left, top),
                    size = androidx.compose.ui.geometry.Size(cutoutSizePx, cutoutSizePx),
                    cornerRadius = CornerRadius(cutoutRadiusPx, cutoutRadiusPx),
                    blendMode = BlendMode.Clear,
                )
            }
        }

        // Crisp animated corner brackets and scan line over cutout.
        if (errorMessage == null) {
            Canvas(modifier = Modifier.fillMaxSize()) {
                val left = (size.width - cutoutSizePx) / 2f
                val top = cutoutCenterY - cutoutSizePx / 2f
                val right = left + cutoutSizePx
                val bottom = top + cutoutSizePx
                val strokeWidth = 4.dp.toPx()
                val cornerLen = 30.dp.toPx()
                val r = 22.dp.toPx()

                fun drawCorner(path: Path) {
                    drawPath(
                        path = path,
                        color = frameColor,
                        style = Stroke(
                            width = strokeWidth,
                            cap = StrokeCap.Round,
                            join = StrokeJoin.Round,
                        ),
                    )
                }

                // Top-left
                drawCorner(
                    Path().apply {
                        moveTo(left, top + cornerLen)
                        lineTo(left, top + r)
                        quadraticTo(left, top, left + r, top)
                        lineTo(left + cornerLen, top)
                    },
                )
                // Top-right
                drawCorner(
                    Path().apply {
                        moveTo(right - cornerLen, top)
                        lineTo(right - r, top)
                        quadraticTo(right, top, right, top + r)
                        lineTo(right, top + cornerLen)
                    },
                )
                // Bottom-left
                drawCorner(
                    Path().apply {
                        moveTo(left, bottom - cornerLen)
                        lineTo(left, bottom - r)
                        quadraticTo(left, bottom, left + r, bottom)
                        lineTo(left + cornerLen, bottom)
                    },
                )
                // Bottom-right
                drawCorner(
                    Path().apply {
                        moveTo(right - cornerLen, bottom)
                        lineTo(right - r, bottom)
                        quadraticTo(right, bottom, right, bottom - r)
                        lineTo(right, bottom - cornerLen)
                    },
                )

                // Subtle oscillating scan line while actively scanning.
                if (visualState == ScannerVisualState.SCANNING && !decodingPhoto) {
                    val linePad = 18.dp.toPx()
                    val y = top + cutoutSizePx * scanProgress
                    drawLine(
                        brush = Brush.horizontalGradient(
                            colors = listOf(
                                Color.Transparent,
                                frameColor.copy(alpha = 0.85f),
                                Color.Transparent,
                            ),
                            startX = left + linePad,
                            endX = right - linePad,
                        ),
                        start = Offset(left + linePad, y),
                        end = Offset(right - linePad, y),
                        strokeWidth = 2.5.dp.toPx(),
                        cap = StrokeCap.Round,
                    )
                }
            }
        }

        // Brief tap-to-focus indicator ring.
        if (tapFocusPos != null && errorMessage == null) {
            val ringSize = 64.dp
            val ringPx = with(density) { ringSize.toPx() }
            Canvas(
                modifier = Modifier
                    .offset {
                        IntOffset(
                            (tapFocusPos.x - ringPx / 2f).roundToInt(),
                            (tapFocusPos.y - ringPx / 2f).roundToInt(),
                        )
                    }
                    .size(ringSize),
            ) {
                drawCircle(
                    color = Color.White.copy(alpha = 0.88f),
                    radius = (size.minDimension / 2f) * focusPulse,
                    style = Stroke(width = 2.dp.toPx()),
                )
            }
        }

        // Lock-on checkmark badge centered inside cutout.
        AnimatedVisibility(
            visible = visualState == ScannerVisualState.LOCKED && errorMessage == null,
            enter = fadeIn(tween(120)),
            exit = fadeOut(tween(120)),
            modifier = Modifier
                .align(Alignment.TopCenter)
                .offset {
                    IntOffset(
                        0,
                        (cutoutCenterY - with(density) { 28.dp.toPx() }).roundToInt(),
                    )
                },
        ) {
            Box(
                modifier = Modifier
                    .size(56.dp)
                    .clip(CircleShape)
                    .background(onlineColor.copy(alpha = 0.92f)),
                contentAlignment = Alignment.Center,
            ) {
                CheckGlyph(color = Color.White, modifier = Modifier.size(28.dp))
            }
        }

        // Top HUD bar.
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .statusBarsPadding()
                .padding(horizontal = 16.dp, vertical = 14.dp)
                .align(Alignment.TopCenter),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            GlassCircleButton(
                onClick = onClose,
                active = false,
                activeColor = accentColor,
            ) {
                CloseGlyph(color = Color.White, modifier = Modifier.size(20.dp))
            }

            Column(
                horizontalAlignment = Alignment.CenterHorizontally,
                modifier = Modifier
                    .weight(1f)
                    .padding(horizontal = 12.dp),
            ) {
                Text(
                    text = "Scan pairing QR",
                    color = Color.White,
                    fontSize = 18.sp,
                    fontWeight = FontWeight.SemiBold,
                    textAlign = TextAlign.Center,
                )
                Text(
                    text = "Point at the QR code on your PC",
                    color = Color(0xFFD5DCE6),
                    fontSize = 12.sp,
                    textAlign = TextAlign.Center,
                )
            }

            if (hasFlashUnit && errorMessage == null) {
                GlassCircleButton(
                    onClick = onToggleTorch,
                    active = torchEnabled,
                    activeColor = accentColor,
                ) {
                    FlashGlyph(
                        enabled = torchEnabled,
                        color = if (torchEnabled) Color(0xFF0A0E17) else Color.White,
                        modifier = Modifier.size(20.dp),
                    )
                }
            } else {
                Spacer(modifier = Modifier.size(44.dp))
            }
        }

        // Status pill positioned cleanly below the viewfinder cutout.
        if (errorMessage == null && statusMessage != null) {
            val pillBg = when (visualState) {
                ScannerVisualState.LOCKED -> Color(0xE614532D)
                ScannerVisualState.WARNING -> Color(0xE678350F)
                else -> Color(0xCC0F172A)
            }
            val pillBorder = when (visualState) {
                ScannerVisualState.LOCKED -> onlineColor.copy(alpha = 0.65f)
                ScannerVisualState.WARNING -> warningColor.copy(alpha = 0.65f)
                else -> Color.White.copy(alpha = 0.16f)
            }
            val pillTopDp = with(density) {
                (cutoutCenterY + cutoutSizePx / 2f + 18.dp.toPx()).toDp()
            }
            Box(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .padding(top = pillTopDp, start = 24.dp, end = 24.dp),
            ) {
                Surface(
                    shape = CircleShape,
                    color = pillBg,
                    border = BorderStroke(1.dp, pillBorder),
                ) {
                    Text(
                        text = statusMessage,
                        color = Color.White,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.Medium,
                        textAlign = TextAlign.Center,
                        modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp),
                    )
                }
            }
        }

        // Camera unavailable fallback card.
        if (errorMessage != null) {
            Surface(
                shape = RoundedCornerShape(22.dp),
                color = Color(0xE6111827),
                border = BorderStroke(1.dp, Color.White.copy(alpha = 0.14f)),
                modifier = Modifier
                    .align(Alignment.Center)
                    .padding(horizontal = 28.dp),
            ) {
                Column(
                    modifier = Modifier.padding(24.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Text(
                        text = "Camera unavailable",
                        color = Color.White,
                        fontSize = 18.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                    Text(
                        text = errorMessage,
                        color = Color(0xFFCBD5E1),
                        fontSize = 13.sp,
                        textAlign = TextAlign.Center,
                    )
                    Spacer(modifier = Modifier.height(4.dp))
                    Row(
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Button(
                            onClick = onRetryCamera,
                            shape = CircleShape,
                            colors = ButtonDefaults.buttonColors(
                                containerColor = accentColor,
                                contentColor = Color(0xFF0A0E17),
                            ),
                        ) {
                            Text("Retry", fontWeight = FontWeight.SemiBold)
                        }
                        Button(
                            onClick = onPickPhoto,
                            shape = CircleShape,
                            colors = ButtonDefaults.buttonColors(
                                containerColor = Color(0xFF1E293B),
                                contentColor = Color.White,
                            ),
                        ) {
                            PhotoGlyph(color = Color.White, modifier = Modifier.size(16.dp))
                            Spacer(modifier = Modifier.width(6.dp))
                            Text("From photo", fontWeight = FontWeight.Medium)
                        }
                    }
                }
            }
        }

        // Bottom dock: segmented zoom pill + From photo button.
        Column(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .navigationBarsPadding()
                .padding(bottom = 24.dp, start = 20.dp, end = 20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (errorMessage == null && maxZoom >= 1.8f) {
                val nearOneX = abs(currentZoom - 1f) < 0.15f
                val nearTwoX = abs(currentZoom - 2f) < 0.15f
                val oneXLabel = if (!nearOneX && !nearTwoX && currentZoom < 1.5f) {
                    String.format(Locale.US, "%.1fx", currentZoom)
                } else {
                    "1x"
                }
                val twoXLabel = if (!nearOneX && !nearTwoX && currentZoom >= 1.5f) {
                    String.format(Locale.US, "%.1fx", currentZoom)
                } else {
                    "2x"
                }
                Surface(
                    shape = CircleShape,
                    color = Color(0xB80F172A),
                    border = BorderStroke(1.dp, Color.White.copy(alpha = 0.16f)),
                ) {
                    Row(
                        modifier = Modifier.padding(4.dp),
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        ZoomSegment(
                            label = oneXLabel,
                            selected = nearOneX || (!nearTwoX && currentZoom < 1.5f),
                            activeColor = accentColor,
                            onClick = { onSetZoom(1f.coerceIn(minZoom, maxZoom)) },
                        )
                        ZoomSegment(
                            label = twoXLabel,
                            selected = nearTwoX || (!nearOneX && currentZoom >= 1.5f),
                            activeColor = accentColor,
                            onClick = { onSetZoom(2f.coerceIn(minZoom, maxZoom)) },
                        )
                    }
                }
            }

            if (errorMessage == null) {
                Surface(
                    shape = CircleShape,
                    color = Color(0xCC111827),
                    border = BorderStroke(1.dp, Color.White.copy(alpha = 0.18f)),
                    modifier = Modifier
                        .clip(CircleShape)
                        .clickable(enabled = !decodingPhoto, onClick = onPickPhoto),
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 20.dp, vertical = 12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        PhotoGlyph(color = Color.White, modifier = Modifier.size(18.dp))
                        Text(
                            text = if (decodingPhoto) "Reading..." else "From photo",
                            color = Color.White,
                            fontSize = 14.sp,
                            fontWeight = FontWeight.Medium,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun GlassCircleButton(
    onClick: () -> Unit,
    active: Boolean,
    activeColor: Color,
    content: @Composable () -> Unit,
) {
    Surface(
        shape = CircleShape,
        color = if (active) activeColor else Color(0xB80F172A),
        border = BorderStroke(1.dp, if (active) activeColor else Color.White.copy(alpha = 0.18f)),
        modifier = Modifier
            .size(44.dp)
            .clip(CircleShape)
            .clickable(onClick = onClick),
    ) {
        Box(contentAlignment = Alignment.Center) {
            content()
        }
    }
}

@Composable
private fun ZoomSegment(
    label: String,
    selected: Boolean,
    activeColor: Color,
    onClick: () -> Unit,
) {
    Box(
        modifier = Modifier
            .clip(CircleShape)
            .background(if (selected) activeColor else Color.Transparent)
            .clickable(onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 7.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            color = if (selected) Color(0xFF0A0E17) else Color(0xFFE2E8F0),
            fontSize = 13.sp,
            fontWeight = FontWeight.SemiBold,
        )
    }
}

@Composable
private fun CloseGlyph(color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val pad = w * 0.22f
        val stroke = w * 0.11f
        drawLine(color, Offset(pad, pad), Offset(w - pad, h - pad), strokeWidth = stroke, cap = StrokeCap.Round)
        drawLine(color, Offset(w - pad, pad), Offset(pad, h - pad), strokeWidth = stroke, cap = StrokeCap.Round)
    }
}

@Composable
private fun FlashGlyph(enabled: Boolean, color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val bolt = Path().apply {
            moveTo(w * 0.56f, h * 0.08f)
            lineTo(w * 0.20f, h * 0.54f)
            lineTo(w * 0.48f, h * 0.54f)
            lineTo(w * 0.42f, h * 0.92f)
            lineTo(w * 0.80f, h * 0.44f)
            lineTo(w * 0.52f, h * 0.44f)
            close()
        }
        drawPath(
            path = bolt,
            color = color,
            style = if (enabled) {
                androidx.compose.ui.graphics.drawscope.Fill
            } else {
                Stroke(width = w * 0.085f, join = StrokeJoin.Round, cap = StrokeCap.Round)
            },
        )
    }
}

@Composable
private fun PhotoGlyph(color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val stroke = w * 0.09f
        drawRoundRect(
            color = color,
            topLeft = Offset(w * 0.10f, h * 0.16f),
            size = androidx.compose.ui.geometry.Size(w * 0.80f, h * 0.68f),
            cornerRadius = CornerRadius(w * 0.12f, w * 0.12f),
            style = Stroke(width = stroke),
        )
        drawCircle(
            color = color,
            radius = w * 0.085f,
            center = Offset(w * 0.34f, h * 0.38f),
        )
        val mountain = Path().apply {
            moveTo(w * 0.18f, h * 0.74f)
            lineTo(w * 0.42f, h * 0.52f)
            lineTo(w * 0.56f, h * 0.64f)
            lineTo(w * 0.70f, h * 0.48f)
            lineTo(w * 0.84f, h * 0.74f)
        }
        drawPath(
            path = mountain,
            color = color,
            style = Stroke(width = stroke, cap = StrokeCap.Round, join = StrokeJoin.Round),
        )
    }
}

@Composable
private fun CheckGlyph(color: Color, modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val p = Path().apply {
            moveTo(w * 0.18f, h * 0.52f)
            lineTo(w * 0.41f, h * 0.74f)
            lineTo(w * 0.82f, h * 0.28f)
        }
        drawPath(
            path = p,
            color = color,
            style = Stroke(width = w * 0.13f, cap = StrokeCap.Round, join = StrokeJoin.Round),
        )
    }
}
