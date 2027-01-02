// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

package com.aerodrop.app

import android.content.ContentResolver
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Rect
import android.net.Uri
import androidx.camera.core.ImageProxy
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.LuminanceSource
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.GlobalHistogramBinarizer
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import zxingcpp.BarcodeReader
import kotlin.math.hypot

sealed class QrPayloadCheck {
    data class ValidPairing(val uri: String) : QrPayloadCheck()
    data class WebLink(val raw: String) : QrPayloadCheck()
    data class OtherQr(val raw: String) : QrPayloadCheck()
}

sealed class QrDecodeOutcome {
    data class Decoded(val text: String) : QrDecodeOutcome()
    data class DetectedUnreadable(
        val estimatedSpanPx: Float,
        val searchShortSidePx: Int,
    ) : QrDecodeOutcome()
    data object None : QrDecodeOutcome()
}

internal data class PixelRect(
    val left: Int,
    val top: Int,
    val width: Int,
    val height: Int,
) {
    val right: Int get() = left + width
    val bottom: Int get() = top + height
}

internal fun isAerodropPairingUri(raw: String): Boolean {
    val trimmed = raw.trim()
    if (!trimmed.startsWith("aerodrop://", ignoreCase = true)) return false
    val rest = trimmed.substring("aerodrop://".length)
    val qIdx = rest.indexOf('?')
    if (qIdx <= 0 || qIdx >= rest.lastIndex) return false
    val authority = rest.substring(0, qIdx)
    if (authority.isBlank() || authority.any { it.isWhitespace() }) return false
    val query = rest.substring(qIdx + 1)

    var hasFp = false
    var hasId = false
    var hasToken = false
    for (pair in query.split('&')) {
        if (pair.isEmpty()) continue
        val eqIdx = pair.indexOf('=')
        if (eqIdx <= 0) continue
        val key = pair.substring(0, eqIdx)
        val value = pair.substring(eqIdx + 1)
        if (value.isBlank()) continue
        when (key) {
            "fp" -> hasFp = true
            "id" -> hasId = true
            "t", "tok" -> hasToken = true
        }
    }
    return hasFp && hasId && hasToken
}

internal fun classifyScannedQr(raw: String): QrPayloadCheck {
    val trimmed = raw.trim()
    return when {
        isAerodropPairingUri(trimmed) -> {
            val rest = trimmed.substring("aerodrop://".length)
            QrPayloadCheck.ValidPairing("aerodrop://$rest")
        }
        trimmed.startsWith("http://", ignoreCase = true) ||
            trimmed.startsWith("https://", ignoreCase = true) -> QrPayloadCheck.WebLink(trimmed)
        else -> QrPayloadCheck.OtherQr(trimmed)
    }
}

internal fun computeCenterSquareRoi(
    imageWidth: Int,
    imageHeight: Int,
    fractionOfShortSide: Float = 0.78f,
): PixelRect {
    if (imageWidth <= 0 || imageHeight <= 0) return PixelRect(0, 0, 0, 0)
    val shortSide = minOf(imageWidth, imageHeight)
    val clamped = fractionOfShortSide.coerceIn(0.1f, 1.0f)
    val side = (shortSide * clamped).toInt().coerceIn(1, shortSide)
    val left = (imageWidth - side) / 2
    val top = (imageHeight - side) / 2
    return PixelRect(left, top, side, side)
}

internal fun computeAutoZoomStep(
    detectedSpanPx: Float,
    searchShortSidePx: Int,
    currentZoom: Float,
    maxZoom: Float,
    maxAutoZoom: Float = 2.6f,
): Float? {
    if (detectedSpanPx <= 0f || searchShortSidePx <= 0) return null
    val cap = minOf(maxZoom, maxAutoZoom)
    if (cap <= 1.0f || currentZoom >= cap - 0.05f) return null
    val fillRatio = detectedSpanPx / searchShortSidePx.toFloat()
    if (fillRatio >= 0.32f) return null
    val minStep = minOf(currentZoom + 0.25f, cap)
    val target = (currentZoom * 1.4f).coerceIn(minStep, cap)
    return if (target > currentZoom + 0.05f) target else null
}

internal fun computeBitmapSampleSize(
    srcWidth: Int,
    srcHeight: Int,
    maxDimension: Int = 2048,
): Int {
    if (srcWidth <= 0 || srcHeight <= 0 || maxDimension <= 0) return 1
    var sampleSize = 1
    var w = srcWidth
    var h = srcHeight
    while (maxOf(w, h) > maxDimension) {
        sampleSize *= 2
        w /= 2
        h /= 2
    }
    return sampleSize
}

internal fun downsample2xLuma(
    packed: ByteArray,
    width: Int,
    height: Int,
): Pair<ByteArray, Pair<Int, Int>> {
    val outW = width / 2
    val outH = height / 2
    if (width <= 1 || height <= 1 || outW <= 0 || outH <= 0 || packed.size < width * height) {
        return ByteArray(0) to (0 to 0)
    }
    val out = ByteArray(outW * outH)
    for (y in 0 until outH) {
        val row0 = (y * 2) * width
        val row1 = row0 + width
        val outRow = y * outW
        for (x in 0 until outW) {
            val sx = x * 2
            val p00 = packed[row0 + sx].toInt() and 0xFF
            val p01 = packed[row0 + sx + 1].toInt() and 0xFF
            val p10 = packed[row1 + sx].toInt() and 0xFF
            val p11 = packed[row1 + sx + 1].toInt() and 0xFF
            out[outRow + x] = ((p00 + p01 + p10 + p11) shr 2).toByte()
        }
    }
    return out to (outW to outH)
}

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

    val hints = mapOf(DecodeHintType.TRY_HARDER to true)
    val reader = QRCodeReader()

    fun tryDecode(source: LuminanceSource, useGlobal: Boolean): String? {
        val binarizer = if (useGlobal) GlobalHistogramBinarizer(source) else HybridBinarizer(source)
        return try {
            reader.decode(BinaryBitmap(binarizer), hints)?.text?.takeIf { it.isNotBlank() }
        } catch (_: Exception) {
            null
        } finally {
            reader.reset()
        }
    }

    fun tryBothBinarizers(source: LuminanceSource): String? =
        tryDecode(source, useGlobal = false) ?: tryDecode(source, useGlobal = true)

    val shortSide = minOf(width, height)
    if (shortSide >= 360) {
        val roi = computeCenterSquareRoi(width, height, 0.78f)
        val roiSource = PlanarYUVLuminanceSource(
            packed,
            width,
            height,
            roi.left,
            roi.top,
            roi.width,
            roi.height,
            false,
        )
        tryBothBinarizers(roiSource)?.let { return it }
    }

    val fullSource = PlanarYUVLuminanceSource(
        packed,
        width,
        height,
        0,
        0,
        width,
        height,
        false,
    )
    tryBothBinarizers(fullSource)?.let { return it }

    if (shortSide >= 400) {
        val (downLuma, dims) = downsample2xLuma(packed, width, height)
        val (dw, dh) = dims
        if (dw > 0 && dh > 0) {
            val downSource = PlanarYUVLuminanceSource(downLuma, dw, dh, 0, 0, dw, dh, false)
            tryBothBinarizers(downSource)?.let { return it }
        }
    }

    return tryDecode(fullSource.invert(), useGlobal = false)
}

internal class QrFrameDecoder {
    private val nativeReader: BarcodeReader? = runCatching { BarcodeReader() }.getOrNull()
    private val qrFormats = setOf(BarcodeReader.Format.QR_CODE)

    private val fastCenterOptions = BarcodeReader.Options(
        formats = qrFormats,
        tryHarder = true,
        tryRotate = true,
        tryInvert = false,
        tryDownscale = true,
        downscaleFactor = 2,
        downscaleThreshold = 400,
        tryDenoise = false,
        binarizer = BarcodeReader.Binarizer.LOCAL_AVERAGE,
        maxNumberOfSymbols = 1,
        returnErrors = true,
    )

    private val fullFrameOptions = fastCenterOptions.copy()

    private val globalHistogramOptions = fastCenterOptions.copy(
        binarizer = BarcodeReader.Binarizer.GLOBAL_HISTOGRAM,
    )

    private val denoiseOptions = fastCenterOptions.copy(
        tryDenoise = true,
    )

    private val invertOptions = fastCenterOptions.copy(
        tryInvert = true,
    )

    private val bitmapLocalOptions = BarcodeReader.Options(
        formats = qrFormats,
        tryHarder = true,
        tryRotate = true,
        tryInvert = true,
        tryDownscale = true,
        downscaleFactor = 2,
        downscaleThreshold = 400,
        tryDenoise = true,
        binarizer = BarcodeReader.Binarizer.LOCAL_AVERAGE,
        maxNumberOfSymbols = 1,
        returnErrors = false,
    )

    private val bitmapGlobalOptions = bitmapLocalOptions.copy(
        binarizer = BarcodeReader.Binarizer.GLOBAL_HISTOGRAM,
    )

    private var frameCounter = 0
    private var scratchLuma = ByteArray(0)

    fun decodeImageProxy(image: ImageProxy): QrDecodeOutcome {
        val plane = image.planes.firstOrNull() ?: return QrDecodeOutcome.None
        val reader = nativeReader
        if (reader != null && plane.pixelStride == 1 && plane.buffer.isDirect) {
            return decodeImageProxyNative(reader, image)
        }
        return decodeImageProxyFallback(image, plane)
    }

    private fun decodeImageProxyNative(reader: BarcodeReader, image: ImageProxy): QrDecodeOutcome {
        val width = image.width
        val height = image.height
        if (width <= 0 || height <= 0) return QrDecodeOutcome.None

        val roi = computeCenterSquareRoi(width, height, 0.78f)
        val roiRect = Rect(roi.left, roi.top, roi.right, roi.bottom)
        val fullRect = Rect(0, 0, width, height)
        var unreadableHint: QrDecodeOutcome.DetectedUnreadable? = null

        fun runPass(
            cropRect: Rect,
            options: BarcodeReader.Options,
            searchShortSide: Int,
        ): String? {
            image.setCropRect(cropRect)
            reader.options = options
            val results = runCatching { reader.read(image) }.getOrNull() ?: return null
            for (result in results) {
                val text = result.text
                if (result.error == null && !text.isNullOrBlank()) {
                    return text
                }
                if (unreadableHint == null && result.error != null) {
                    val span = estimateSpanPx(result.position)
                    if (span > 0f) {
                        unreadableHint = QrDecodeOutcome.DetectedUnreadable(span, searchShortSide)
                    }
                }
            }
            return null
        }

        // Pass 1: fast center square ROI on every frame.
        runPass(roiRect, fastCenterOptions, minOf(roi.width, roi.height))?.let {
            return QrDecodeOutcome.Decoded(it)
        }

        // Pass 2: rotate one recovery strategy per frame to keep per-frame latency low.
        val passIndex = (frameCounter++) and 3
        val recoveryText = when (passIndex) {
            0 -> runPass(fullRect, fullFrameOptions, minOf(width, height))
            1 -> runPass(roiRect, globalHistogramOptions, minOf(roi.width, roi.height))
            2 -> runPass(roiRect, denoiseOptions, minOf(roi.width, roi.height))
            else -> runPass(fullRect, invertOptions, minOf(width, height))
        }
        if (recoveryText != null) {
            return QrDecodeOutcome.Decoded(recoveryText)
        }

        return unreadableHint ?: QrDecodeOutcome.None
    }

    private fun decodeImageProxyFallback(
        image: ImageProxy,
        plane: ImageProxy.PlaneProxy,
    ): QrDecodeOutcome {
        val width = image.width
        val height = image.height
        if (width <= 0 || height <= 0) return QrDecodeOutcome.None
        val buf = plane.buffer.duplicate().apply { rewind() }
        val rowStride = plane.rowStride
        val pixelStride = plane.pixelStride

        val decoded = if (pixelStride == 1) {
            val size = buf.remaining()
            if (scratchLuma.size < size) {
                scratchLuma = ByteArray(size)
            }
            buf.get(scratchLuma, 0, size)
            decodeQrFromLuma(scratchLuma, width, height, rowStride)
        } else {
            val packedSize = width * height
            if (scratchLuma.size < packedSize) {
                scratchLuma = ByteArray(packedSize)
            }
            val limit = buf.limit()
            var dst = 0
            for (y in 0 until height) {
                val rowStart = y * rowStride
                for (x in 0 until width) {
                    val idx = rowStart + x * pixelStride
                    scratchLuma[dst++] = if (idx < limit) buf.get(idx) else 0
                }
            }
            decodeQrFromLuma(scratchLuma, width, height, width)
        }
        return if (!decoded.isNullOrBlank()) QrDecodeOutcome.Decoded(decoded) else QrDecodeOutcome.None
    }

    fun decodeBitmap(bitmap: Bitmap): String? {
        if (bitmap.width <= 0 || bitmap.height <= 0) return null
        val needsCopy = bitmap.config != Bitmap.Config.ARGB_8888
        val argb = if (needsCopy) {
            bitmap.copy(Bitmap.Config.ARGB_8888, false) ?: return null
        } else {
            bitmap
        }
        try {
            val reader = nativeReader
            if (reader != null) {
                val rect = Rect(0, 0, argb.width, argb.height)
                for (opts in listOf(bitmapLocalOptions, bitmapGlobalOptions)) {
                    reader.options = opts
                    val match = runCatching { reader.read(argb, rect, 0) }
                        .getOrNull()
                        ?.firstOrNull { it.error == null && !it.text.isNullOrBlank() }
                        ?.text
                    if (!match.isNullOrBlank()) return match
                }
            }
            val w = argb.width
            val h = argb.height
            val pixels = IntArray(w * h)
            argb.getPixels(pixels, 0, w, 0, 0, w, h)
            val luma = ByteArray(w * h)
            for (i in pixels.indices) {
                val c = pixels[i]
                val r = (c shr 16) and 0xFF
                val g = (c shr 8) and 0xFF
                val b = c and 0xFF
                luma[i] = ((r * 77 + g * 150 + b * 29) shr 8).toByte()
            }
            return decodeQrFromLuma(luma, w, h, w)
        } finally {
            if (needsCopy && !argb.isRecycled) {
                argb.recycle()
            }
        }
    }

    fun decodeUri(contentResolver: ContentResolver, uri: Uri): String? {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        runCatching {
            contentResolver.openInputStream(uri)?.use { stream ->
                BitmapFactory.decodeStream(stream, null, bounds)
            }
        }.onFailure { return null }

        if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null

        val decodeOpts = BitmapFactory.Options().apply {
            inSampleSize = computeBitmapSampleSize(bounds.outWidth, bounds.outHeight, 2048)
            inPreferredConfig = Bitmap.Config.ARGB_8888
        }
        val bitmap = runCatching {
            contentResolver.openInputStream(uri)?.use { stream ->
                BitmapFactory.decodeStream(stream, null, decodeOpts)
            }
        }.getOrNull() ?: return null

        return try {
            decodeBitmap(bitmap)
        } finally {
            if (!bitmap.isRecycled) {
                bitmap.recycle()
            }
        }
    }

    private fun estimateSpanPx(position: BarcodeReader.Position): Float {
        val top = hypot(
            (position.topRight.x - position.topLeft.x).toDouble(),
            (position.topRight.y - position.topLeft.y).toDouble(),
        )
        val right = hypot(
            (position.bottomRight.x - position.topRight.x).toDouble(),
            (position.bottomRight.y - position.topRight.y).toDouble(),
        )
        val bottom = hypot(
            (position.bottomLeft.x - position.bottomRight.x).toDouble(),
            (position.bottomLeft.y - position.bottomRight.y).toDouble(),
        )
        val left = hypot(
            (position.topLeft.x - position.bottomLeft.x).toDouble(),
            (position.topLeft.y - position.bottomLeft.y).toDouble(),
        )
        return maxOf(top, right, bottom, left).toFloat()
    }
}
