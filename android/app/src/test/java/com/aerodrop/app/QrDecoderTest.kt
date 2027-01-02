// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

package com.aerodrop.app

import com.google.zxing.BarcodeFormat
import com.google.zxing.qrcode.QRCodeWriter
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class QrDecoderTest {
    private val sampleUri = "aerodrop://pair?v=1&ip=192.168.1.42&port=47820&fp=abcdef0123456789&tok=fedcba9876543210&id=dev123&name=WorkPC"

    private fun renderLuma(
        content: String,
        size: Int = 256,
        rowStride: Int = size,
        invert: Boolean = false,
    ): ByteArray {
        val matrix = QRCodeWriter().encode(content, BarcodeFormat.QR_CODE, size, size)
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

    @Test
    fun decodesStandardGrayscaleQr() {
        val luma = renderLuma(sampleUri, size = 256, rowStride = 256, invert = false)
        assertEquals(sampleUri, decodeQrFromLuma(luma, 256, 256, 256))
    }

    @Test
    fun decodesPaddedRowStrideQr() {
        val stride = 256 + 24
        val luma = renderLuma(sampleUri, size = 256, rowStride = stride, invert = false)
        assertEquals(sampleUri, decodeQrFromLuma(luma, 256, 256, stride))
    }

    @Test
    fun decodesInvertedQr() {
        val luma = renderLuma(sampleUri, size = 256, rowStride = 256, invert = true)
        assertEquals(sampleUri, decodeQrFromLuma(luma, 256, 256, 256))
    }

    @Test
    fun blankFrameReturnsNull() {
        val blank = ByteArray(256 * 256) { 0xFF.toByte() }
        assertNull(decodeQrFromLuma(blank, 256, 256, 256))
    }
}
