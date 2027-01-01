package com.aerodrop.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.nio.file.Files

class AppUpdaterTest {
    @Test
    fun parse_semver_valid_and_invalid() {
        assertEquals(SemVer(0, 4, 4), AppUpdater.parseSemVer("0.4.4"))
        assertEquals(SemVer(1, 2, 10), AppUpdater.parseSemVer("  v1.2.10  "))
        assertEquals(SemVer(0, 5, 0), AppUpdater.parseSemVer("V0.5.0"))
        assertTrue(AppUpdater.parseSemVer("0.5.0")!! > AppUpdater.parseSemVer("0.4.9")!!)
        assertTrue(AppUpdater.parseSemVer("1.0.0")!! > AppUpdater.parseSemVer("0.99.99")!!)

        assertNull(AppUpdater.parseSemVer("v0.5.0-beta.1"))
        assertNull(AppUpdater.parseSemVer("0.5.0+build1"))
        assertNull(AppUpdater.parseSemVer("0.5"))
        assertNull(AppUpdater.parseSemVer("0.5.0.1"))
        assertNull(AppUpdater.parseSemVer("vv0.5.0"))
    }

    @Test
    fun github_url_allowlist_and_sanitization() {
        assertTrue(AppUpdater.isAllowedGitHubUrl("https://api.github.com/repos/jeremyaliparo/aerodrop/releases/latest"))
        assertTrue(AppUpdater.isAllowedGitHubUrl("https://github.com/jeremyaliparo/aerodrop/releases/download/v0.5.0/app.apk"))
        assertTrue(AppUpdater.isAllowedGitHubUrl("https://objects.githubusercontent.com/some/path"))
        assertTrue(AppUpdater.isAllowedGitHubUrl("https://release-assets.githubusercontent.com/some/path"))
        assertTrue(AppUpdater.isAllowedGitHubUrl("https://github.com:443/jeremyaliparo/aerodrop"))

        assertFalse(AppUpdater.isAllowedGitHubUrl("http://github.com/jeremyaliparo/aerodrop"))
        assertFalse(AppUpdater.isAllowedGitHubUrl("https://evil.example/app.apk"))
        assertFalse(AppUpdater.isAllowedGitHubUrl("https://github.com.evil.example/app.apk"))
        assertFalse(AppUpdater.isAllowedGitHubUrl("https://user@github.com/app.apk"))
        assertFalse(AppUpdater.isAllowedGitHubUrl("https://github.com:8443/app.apk"))
        assertFalse(AppUpdater.isAllowedGitHubUrl("https://..githubusercontent.com/a"))
        assertFalse(AppUpdater.isAllowedGitHubUrl("https://github.com/a b"))

        assertEquals(
            "https://github.com/jeremyaliparo/aerodrop/releases/tag/v0.5.0",
            AppUpdater.sanitizeReleasePageUrl("https://github.com/jeremyaliparo/aerodrop/releases/tag/v0.5.0"),
        )
        assertEquals(
            AppUpdater.RELEASES_PAGE_URL,
            AppUpdater.sanitizeReleasePageUrl("https://evil.example/phish"),
        )
    }

    @Test
    fun parse_sha256sums_formats_and_errors() {
        val hexA = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        val hexB = "FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210"
        val parsed = AppUpdater.parseSha256Sums(
            "$hexA  aerodrop-android-v0.5.0.apk\r\n\n$hexB *./SHA256SUMS-v0.5.0.txt\n",
        )
        assertEquals(hexA, parsed["aerodrop-android-v0.5.0.apk"])
        assertEquals(hexB.lowercase(), parsed["SHA256SUMS-v0.5.0.txt"])

        assertThrows(UpdateException::class.java) { AppUpdater.parseSha256Sums("malformed-line") }
        assertThrows(UpdateException::class.java) { AppUpdater.parseSha256Sums("1234  short.apk") }
        assertThrows(UpdateException::class.java) { AppUpdater.parseSha256Sums("$hexA  ") }
    }

    @Test
    fun parse_latest_release_json_cases() {
        val json = """
            {
              "tag_name": "v0.5.0",
              "html_url": "https://github.com/jeremyaliparo/aerodrop/releases/tag/v0.5.0",
              "body": "Line 1\nLine 2 \u2022 verified",
              "draft": false,
              "prerelease": false,
              "assets": [
                {
                  "name": "aerodrop-android-v0.5.0.apk",
                  "browser_download_url": "https://github.com/jeremyaliparo/aerodrop/releases/download/v0.5.0/aerodrop-android-v0.5.0.apk",
                  "size": 4684229
                },
                {
                  "name": "SHA256SUMS-v0.5.0.txt",
                  "browser_download_url": "https://github.com/jeremyaliparo/aerodrop/releases/download/v0.5.0/SHA256SUMS-v0.5.0.txt",
                  "size": 462
                }
              ]
            }
        """.trimIndent()

        val avail = AppUpdater.parseLatestReleaseJson(json, "0.4.4") as UpdateCheckResult.Available
        assertEquals("0.5.0", avail.info.versionLabel)
        assertEquals("aerodrop-android-v0.5.0.apk", avail.info.assetName)
        assertEquals(4684229L, avail.info.assetSize)
        assertTrue(avail.info.notes.contains("Line 1\nLine 2"))

        val upToDate = AppUpdater.parseLatestReleaseJson(json, "0.5.0") as UpdateCheckResult.UpToDate
        assertEquals("0.5.0", upToDate.latestLabel)

        val prerelease = """{"tag_name":"v0.6.0","draft":false,"prerelease":true,"assets":[]}"""
        assertThrows(UpdateException::class.java) {
            AppUpdater.parseLatestReleaseJson(prerelease, "0.4.4")
        }

        val missingApk = """
            {
              "tag_name": "v0.5.0",
              "draft": false,
              "prerelease": false,
              "assets": [
                {
                  "name": "SHA256SUMS-v0.5.0.txt",
                  "browser_download_url": "https://github.com/jeremyaliparo/aerodrop/releases/download/v0.5.0/SHA256SUMS-v0.5.0.txt",
                  "size": 462
                }
              ]
            }
        """.trimIndent()
        assertThrows(UpdateException::class.java) {
            AppUpdater.parseLatestReleaseJson(missingApk, "0.4.4")
        }
    }

    @Test
    fun cleanup_old_apks_removes_stale_and_tmp_only() {
        val cache = Files.createTempDirectory("aerodrop-upd-test").toFile()
        try {
            val dir = File(cache, "updates").apply { mkdirs() }
            val oldApk = File(dir, "aerodrop-android-v0.4.3.apk").apply { writeText("old") }
            val sameApk = File(dir, "aerodrop-android-v0.4.4.apk").apply { writeText("same") }
            val newerApk = File(dir, "aerodrop-android-v0.5.0.apk").apply { writeText("new") }
            val tmpFile = File(dir, "aerodrop-android-v0.5.0.apk.tmp").apply { writeText("part") }

            AppUpdater.cleanupOldApks(cache, "0.4.4")

            assertFalse(oldApk.exists())
            assertFalse(sameApk.exists())
            assertFalse(tmpFile.exists())
            assertTrue(newerApk.exists())
        } finally {
            cache.deleteRecursively()
        }
    }
}
