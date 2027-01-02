// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

package com.aerodrop.app

import com.google.zxing.BarcodeFormat
import com.google.zxing.EncodeHintType
import com.google.zxing.qrcode.QRCodeWriter
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class QrDecoderTest {
    private val sampleUri =
        "aerodrop://192.168.1.42:47820?fp=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&t=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210&id=dev123456789&n=Work%20PC%20Studio"

    private fun renderLuma(
        content: String,
        size: Int = 256,
        rowStride: Int = size,
        invert: Boolean = false,
        ecLevel: ErrorCorrectionLevel = ErrorCorrectionLevel.M,
    ): ByteArray {
        val hints = mapOf(
            EncodeHintType.ERROR_CORRECTION to ecLevel,
            EncodeHintType.MARGIN to 2,
        )
        val matrix = QRCodeWriter().encode(content, BarcodeFormat.QR_CODE, size, size, hints)
        val out = ByteArray(size * rowStride) { if (invert) 0x00 else 0xFF.toByte() }
        val fg = if (invert) 0xFF.toByte() else 0x00
        val bg = if (invert) 0x00 else 0xFF.toByte()
        for (y in 0 until size) {
            val rowOffset = y * rowStride
            for (x in 0 until size) {
                out[rowOffset + x] = if (matrix.get(x, y)) fg else bg
            }
        }
        return out
    }

    private fun embedInSurround(
        qr: ByteArray,
        qrSize: Int,
        canvasW: Int,
        canvasH: Int,
        bgShade: Byte = 0x22,
    ): ByteArray {
        val out = ByteArray(canvasW * canvasH) { bgShade }
        val startX = (canvasW - qrSize) / 2
        val startY = (canvasH - qrSize) / 2
        for (y in 0 until qrSize) {
            System.arraycopy(qr, y * qrSize, out, (startY + y) * canvasW + startX, qrSize)
        }
        return out
    }

    @Test
    fun decodesStandardGrayscaleQr() {
        val luma = renderLuma(sampleUri, size = 320, rowStride = 320, invert = false)
        assertEquals(sampleUri, decodeQrFromLuma(luma, 320, 320, 320))
    }

    @Test
    fun decodesPaddedRowStrideQr() {
        val stride = 320 + 24
        val luma = renderLuma(sampleUri, size = 320, rowStride = stride, invert = false)
        assertEquals(sampleUri, decodeQrFromLuma(luma, 320, 320, stride))
    }

    @Test
    fun decodesInvertedQr() {
        val luma = renderLuma(sampleUri, size = 320, rowStride = 320, invert = true)
        assertEquals(sampleUri, decodeQrFromLuma(luma, 320, 320, 320))
    }

    @Test
    fun decodesDenseEcLevelHDesktopPairingQr() {
        val qrSize = 512
        val luma = renderLuma(
            sampleUri,
            size = qrSize,
            rowStride = qrSize,
            invert = false,
            ecLevel = ErrorCorrectionLevel.H,
        )
        assertEquals(sampleUri, decodeQrFromLuma(luma, qrSize, qrSize, qrSize))
    }

    @Test
    fun decodesDenseQrEmbeddedInLargeMonitorSurround() {
        val qrSize = 420
        val qr = renderLuma(
            sampleUri,
            size = qrSize,
            rowStride = qrSize,
            invert = false,
            ecLevel = ErrorCorrectionLevel.H,
        )
        val scene = embedInSurround(qr, qrSize, canvasW = 1280, canvasH = 720, bgShade = 0x18)
        assertEquals(sampleUri, decodeQrFromLuma(scene, 1280, 720, 1280))
    }

    @Test
    fun blankFrameReturnsNull() {
        val blank = ByteArray(256 * 256) { 0xFF.toByte() }
        assertNull(decodeQrFromLuma(blank, 256, 256, 256))
    }

    @Test
    fun classifyScannedQrHandlesValidInvalidAndWebLinks() {
        assertTrue(isAerodropPairingUri(sampleUri))
        assertEquals(QrPayloadCheck.ValidPairing(sampleUri), classifyScannedQr("  $sampleUri  "))

        val ipv6Uri =
            "AERODROP://[2001:db8::1]:47820?fp=001122&t=334455&id=v6node&n=IPv6%20PC"
        val normalizedIpv6 =
            "aerodrop://[2001:db8::1]:47820?fp=001122&t=334455&id=v6node&n=IPv6%20PC"
        assertTrue(isAerodropPairingUri(ipv6Uri))
        assertEquals(QrPayloadCheck.ValidPairing(normalizedIpv6), classifyScannedQr(ipv6Uri))

        val legacyTokUri =
            "aerodrop://10.0.0.5:47820?fp=aa&tok=bb&id=legacy"
        assertTrue(isAerodropPairingUri(legacyTokUri))
        assertEquals(QrPayloadCheck.ValidPairing(legacyTokUri), classifyScannedQr(legacyTokUri))

        assertEquals(
            QrPayloadCheck.WebLink("http://192.168.1.42:8080/drop/abc"),
            classifyScannedQr("http://192.168.1.42:8080/drop/abc"),
        )
        assertEquals(
            QrPayloadCheck.WebLink("https://example.com"),
            classifyScannedQr("https://example.com"),
        )

        assertFalse(isAerodropPairingUri("aerodrop://192.168.1.42:47820?fp=abc"))
        assertEquals(
            QrPayloadCheck.OtherQr("aerodrop://192.168.1.42:47820?fp=abc"),
            classifyScannedQr("aerodrop://192.168.1.42:47820?fp=abc"),
        )
        assertEquals(
            QrPayloadCheck.OtherQr("WIFI:T:WPA;S:Home;P:secret;;"),
            classifyScannedQr("WIFI:T:WPA;S:Home;P:secret;;"),
        )
    }

    @Test
    fun computeCenterSquareRoiHandlesOrientationsAndBounds() {
        val landscape = computeCenterSquareRoi(1920, 1080, 0.78f)
        assertEquals(842, landscape.width)
        assertEquals(842, landscape.height)
        assertEquals(539, landscape.left)
        assertEquals(119, landscape.top)

        val portrait = computeCenterSquareRoi(1080, 1920, 0.78f)
        assertEquals(842, portrait.width)
        assertEquals(842, portrait.height)
        assertEquals(119, portrait.left)
        assertEquals(539, portrait.top)

        val square = computeCenterSquareRoi(500, 500, 0.5f)
        assertEquals(PixelRect(125, 125, 250, 250), square)

        assertEquals(PixelRect(0, 0, 0, 0), computeCenterSquareRoi(0, 100))
        assertEquals(PixelRect(0, 0, 0, 0), computeCenterSquareRoi(100, -10))
    }

    @Test
    fun computeAutoZoomStepRespectsThresholdsAndCaps() {
        val step1 = computeAutoZoomStep(
            detectedSpanPx = 180f,
            searchShortSidePx = 840,
            currentZoom = 1.0f,
            maxZoom = 8.0f,
        )
        assertNotNull(step1)
        assertEquals(1.4f, step1!!, 0.001f)

        // Already large enough in frame.
        assertNull(
            computeAutoZoomStep(
                detectedSpanPx = 320f,
                searchShortSidePx = 840,
                currentZoom = 1.0f,
                maxZoom = 8.0f,
            ),
        )

        // Respects maxAutoZoom cap.
        val capped = computeAutoZoomStep(
            detectedSpanPx = 120f,
            searchShortSidePx = 840,
            currentZoom = 2.4f,
            maxZoom = 10.0f,
            maxAutoZoom = 2.6f,
        )
        assertNotNull(capped)
        assertEquals(2.6f, capped!!, 0.001f)

        assertNull(
            computeAutoZoomStep(
                detectedSpanPx = 120f,
                searchShortSidePx = 840,
                currentZoom = 2.58f,
                maxZoom = 10.0f,
                maxAutoZoom = 2.6f,
            ),
        )

        // Respects device maxZoom below maxAutoZoom.
        val deviceCapped = computeAutoZoomStep(
            detectedSpanPx = 120f,
            searchShortSidePx = 840,
            currentZoom = 1.6f,
            maxZoom = 1.8f,
        )
        assertNotNull(deviceCapped)
        assertEquals(1.8f, deviceCapped!!, 0.001f)
    }

    @Test
    fun downsample2xLumaAverages2x2Blocks() {
        val src = byteArrayOf(
            0, 100.toByte(), 200.toByte(), 200.toByte(),
            100.toByte(), 200.toByte(), 200.toByte(), 200.toByte(),
            40, 40, 80, 80,
            40, 40, 80, 80,
        )
        val (dst, dims) = downsample2xLuma(src, 4, 4)
        assertEquals(2 to 2, dims)
        assertEquals(4, dst.size)
        assertEquals(100, dst[0].toInt() and 0xFF)
        assertEquals(200, dst[1].toInt() and 0xFF)
        assertEquals(40, dst[2].toInt() and 0xFF)
        assertEquals(80, dst[3].toInt() and 0xFF)
    }

    @Test
    fun computeBitmapSampleSizeBoundsLargePhotos() {
        assertEquals(1, computeBitmapSampleSize(1200, 900, 2048))
        assertEquals(1, computeBitmapSampleSize(2048, 1536, 2048))
        assertEquals(2, computeBitmapSampleSize(4000, 3000, 2048))
        assertEquals(4, computeBitmapSampleSize(8000, 6000, 2048))
        assertEquals(1, computeBitmapSampleSize(0, 0, 2048))
    }
}
