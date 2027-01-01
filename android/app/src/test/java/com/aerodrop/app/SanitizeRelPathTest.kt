package com.aerodrop.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test
import java.io.File
import java.nio.file.Files

class SanitizeRelPathTest {
    @Test
    fun allows_normal_and_unicode() {
        assertEquals(listOf("a", "b.txt"), sanitizeRelPath("a/b.txt"))
        assertEquals(listOf("café", "日本", "a b.txt"), sanitizeRelPath("café/日本/a b.txt"))
        assertEquals(listOf("a", "b"), sanitizeRelPath("a//b"))
        assertEquals(listOf("notes"), sanitizeRelPath("notes"))
    }

    @Test
    fun rejects_traversal_and_absolute() {
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("..") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("a/../b") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("/abs/path") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("./a") }
    }

    @Test
    fun rejects_backslash_and_invalid_chars() {
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("a\\b.txt") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("a<b") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("a:b") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("a?b") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("a\u0001b") }
    }

    @Test
    fun rejects_reserved_and_trailing() {
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("CON") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("con.txt") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("CON .txt") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("NUL  .dat") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("dir/LPT1.dat") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("x.") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("x ") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("é".repeat(130)) }
    }

    @Test
    fun unique_legacy_file_bumps_collisions() {
        val root = Files.createTempDirectory("aerodrop-legacy-test").toFile()
        try {
            assertEquals(File(root, "photo.jpg"), uniqueLegacyFile(root, listOf("photo.jpg")))

            File(root, "photo.jpg").writeText("existing")
            assertEquals(File(root, "photo (1).jpg"), uniqueLegacyFile(root, listOf("photo.jpg")))

            File(root, "photo (1).jpg.aerodrop-part").writeText("inflight")
            assertEquals(File(root, "photo (2).jpg"), uniqueLegacyFile(root, listOf("photo.jpg")))

            assertEquals(
                File(root, "photo (3).jpg"),
                uniqueLegacyFile(root, listOf("photo.jpg"), reserved = setOf(File(root, "photo (2).jpg"))),
            )

            File(root, "photo (1).jpg").writeText("taken")
            assertEquals(
                File(root, "photo (2).jpg"),
                uniqueLegacyFile(root, listOf("photo (1).jpg")),
            )

            val dirCollide = File(root, "report.pdf")
            dirCollide.mkdirs()
            assertEquals(
                File(root, "report (1).pdf"),
                uniqueLegacyFile(root, listOf("report.pdf")),
            )
        } finally {
            root.deleteRecursively()
        }
    }
}
