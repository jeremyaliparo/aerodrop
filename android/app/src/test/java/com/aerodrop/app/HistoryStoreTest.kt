package com.aerodrop.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.nio.file.Files

class HistoryStoreTest {
    @Test
    fun subfolder_sanitization_and_receive_subpath() {
        assertEquals("AlicePC", sanitizeSubfolderName("Alice:PC?"))
        assertEquals("_CON", sanitizeSubfolderName("CON"))
        assertEquals("_NUL.txt", sanitizeSubfolderName("NUL.txt"))
        assertEquals("Device", sanitizeSubfolderName("   ...  "))
        assertEquals(64, sanitizeSubfolderName("a".repeat(80)).length)

        assertNull(buildReceiveSubpath(OrganizeMode.FLAT, "Alice", "2027-01-02"))
        assertEquals("AlicePC", buildReceiveSubpath(OrganizeMode.BY_DEVICE, "Alice:PC?", "2027-01-02"))
        assertEquals("2027-01-02", buildReceiveSubpath(OrganizeMode.BY_DATE, "Alice", "2027-01-02"))
    }

    @Test
    fun extract_http_url_filters_safely() {
        assertEquals(
            "https://example.com/a/b?x=1",
            extractFirstHttpUrl("Open https://example.com/a/b?x=1."),
        )
        assertEquals(
            "http://192.168.1.5:8080/hi",
            extractFirstHttpUrl("(http://192.168.1.5:8080/hi), thanks"),
        )
        assertNull(extractFirstHttpUrl("just plain text"))
        assertNull(extractFirstHttpUrl("file:///etc/passwd"))
        assertNull(extractFirstHttpUrl("ftp://example.com/a"))
    }

    @Test
    fun history_roundtrip_escaping_cap_and_corrupt_recovery() {
        val dir = Files.createTempDirectory("aerodrop-hist-test").toFile()
        try {
            val file = File(dir, "history.json")
            assertTrue(HistoryStore.load(file).isEmpty())

            val items = (0 until (HistoryStore.MAX_ITEMS + 10)).map { i ->
                StoredHistoryItem(
                    incoming = i % 2 == 0,
                    isText = i == 0,
                    target = "Peer \"$i\"\\test",
                    files = if (i == 0) emptyList() else listOf("file-$i.bin"),
                    textContent = if (i == 0) "Line 1\nLine 2\thttps://example.com" else null,
                    size = i.toLong(),
                    avgMbps = if (i == 0) null else 42.5,
                    ok = true,
                    cancelled = false,
                    message = "",
                    timestampMs = 1_700_000_000_000L + i,
                )
            }
            HistoryStore.save(file, items)
            val loaded = HistoryStore.load(file)
            assertEquals(HistoryStore.MAX_ITEMS, loaded.size)
            assertTrue(loaded[0].isText)
            assertEquals("Peer \"0\"\\test", loaded[0].target)
            assertEquals("Line 1\nLine 2\thttps://example.com", loaded[0].textContent)
            assertEquals(listOf("file-1.bin"), loaded[1].files)

            file.writeText("{broken json")
            assertTrue(HistoryStore.load(file).isEmpty())
        } finally {
            dir.deleteRecursively()
        }
    }
}
