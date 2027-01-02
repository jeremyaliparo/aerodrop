// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

package com.aerodrop.app

import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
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
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.MultiFormatReader
import com.google.zxing.NotFoundException
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

internal fun decodeQrFromLuma(
    luma: ByteArray,
    width: Int,
    height: Int,
    rowStride: Int = width,
): String? {
    if (width <= 0 || height <= 0 || rowStride < width) return null
    val required = (height - 1) * rowStride + width
    if (luma.size < required) return null

    val packed = if (rowStride == width) {
        luma
    } else {
        ByteArray(width * height).also { dst ->
            for (y in 0 until height) {
                System.arraycopy(luma, y * rowStride, dst, y * width, width)
            }
        }
    }

    val hints = mapOf(
        DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE),
        DecodeHintType.TRY_HARDER to true,
    )
    val reader = MultiFormatReader().apply { setHints(hints) }
    val source = PlanarYUVLuminanceSource(
        packed,
        width,
        height,
        0,
        0,
        width,
        height,
        false,
    )

    val normal = try {
        reader.decodeWithState(BinaryBitmap(HybridBinarizer(source)))?.text
    } catch (_: NotFoundException) {
        null
    } finally {
        reader.reset()
    }
    if (!normal.isNullOrBlank()) return normal

    val inverted = try {
        reader.decodeWithState(BinaryBitmap(HybridBinarizer(source.invert())))?.text
    } catch (_: NotFoundException) {
        null
    } finally {
        reader.reset()
    }
    return inverted?.takeIf { it.isNotBlank() }
}

private fun decodeQrFromImageProxy(image: ImageProxy): String? {
    val plane = image.planes.firstOrNull() ?: return null
    val buf = plane.buffer
    val bytes = ByteArray(buf.remaining())
    buf.get(bytes)
    return decodeQrFromLuma(bytes, image.width, image.height, plane.rowStride)
}

class QrScanActivity : ComponentActivity() {
    companion object {
        const val EXTRA_QR_VALUE = "qr_value"
    }

    private lateinit var cameraExecutor: ExecutorService
    private val delivered = AtomicBoolean(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        cameraExecutor = Executors.newSingleThreadExecutor()

        val controller = (application as AerodropApp).controller
        setContent {
            val state by controller.state.collectAsState()
            AerodropTheme(themeMode = state.themeMode) {
                val pal = LocalAeroPalette.current
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .background(Color.Black),
                ) {
                    AndroidView(
                        modifier = Modifier.fillMaxSize(),
                        factory = { ctx ->
                            val previewView = PreviewView(ctx).apply {
                                implementationMode = PreviewView.ImplementationMode.COMPATIBLE
                            }
                            val cameraProviderFuture = ProcessCameraProvider.getInstance(ctx)
                            cameraProviderFuture.addListener({
                                val cameraProvider = runCatching { cameraProviderFuture.get() }
                                    .getOrNull() ?: return@addListener
                                val preview = Preview.Builder().build().also {
                                    it.setSurfaceProvider(previewView.surfaceProvider)
                                }
                                val analysis = ImageAnalysis.Builder()
                                    .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                                    .build()
                                    .also { useCase ->
                                        useCase.setAnalyzer(cameraExecutor) { image ->
                                            try {
                                                if (!delivered.get()) {
                                                    val value = decodeQrFromImageProxy(image)
                                                    if (value != null && delivered.compareAndSet(false, true)) {
                                                        runOnUiThread {
                                                            setResult(
                                                                RESULT_OK,
                                                                Intent().putExtra(EXTRA_QR_VALUE, value),
                                                            )
                                                            finish()
                                                        }
                                                    }
                                                }
                                            } finally {
                                                image.close()
                                            }
                                        }
                                    }
                                try {
                                    cameraProvider.unbindAll()
                                    cameraProvider.bindToLifecycle(
                                        this@QrScanActivity,
                                        CameraSelector.DEFAULT_BACK_CAMERA,
                                        preview,
                                        analysis,
                                    )
                                } catch (e: Exception) {
                                    runOnUiThread {
                                        toast("Camera unavailable: ${e.message}")
                                        setResult(RESULT_CANCELED)
                                        finish()
                                    }
                                }
                            }, ContextCompat.getMainExecutor(ctx))
                            previewView
                        },
                    )

                    Column(
                        modifier = Modifier
                            .fillMaxSize()
                            .background(Color(0x66000000))
                            .statusBarsPadding()
                            .navigationBarsPadding()
                            .padding(24.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            Spacer(Modifier.height(16.dp))
                            Text(
                                "Scan pairing QR code",
                                color = Color.White,
                                fontSize = 20.sp,
                                fontWeight = FontWeight.SemiBold,
                                textAlign = TextAlign.Center,
                            )
                            Text(
                                "Point camera at the QR code on desktop",
                                color = Color(0xFFDDE3EA),
                                fontSize = 13.sp,
                                textAlign = TextAlign.Center,
                            )
                        }

                        Box(
                            modifier = Modifier
                                .size(240.dp)
                                .border(
                                    width = 2.dp,
                                    color = pal.accent,
                                    shape = RoundedCornerShape(24.dp),
                                ),
                        )

                        Button(
                            onClick = {
                                setResult(RESULT_CANCELED)
                                finish()
                            },
                            shape = CircleShape,
                            colors = ButtonDefaults.buttonColors(
                                containerColor = Color(0xCC1E293B),
                                contentColor = Color.White,
                            ),
                            modifier = Modifier
                                .fillMaxWidth(0.5f)
                                .padding(bottom = 12.dp),
                        ) {
                            Text("Close", fontWeight = FontWeight.Medium)
                        }
                    }
                }
            }
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        if (::cameraExecutor.isInitialized) {
            cameraExecutor.shutdown()
        }
    }
}
