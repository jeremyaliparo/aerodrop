package com.aerodrop.app

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SafetyHelpersTest {
    @Test
    fun executableAndScriptDetectionMatchesCore() {
        assertTrue(isExecutableOrScript("app-release.APK"))
        assertTrue(isExecutableOrScript("sub/install.sh"))
        assertTrue(isExecutableOrScript("setup.exe"))
        assertTrue(isExecutableOrScript("script.ps1"))
        assertFalse(isExecutableOrScript("photo.jpg"))
        assertFalse(isExecutableOrScript("notes.txt"))
        assertFalse(isExecutableOrScript("noext"))
    }

    @Test
    fun secretTextDetectionCatchesPrivateKeys() {
        assertTrue(looksLikeSecretText("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"))
        assertFalse(looksLikeSecretText("https://example.com"))
        assertFalse(looksLikeSecretText("hello world"))
    }
}
