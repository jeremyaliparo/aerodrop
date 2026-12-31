package com.aerodrop.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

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
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("ab") }
    }

    @Test
    fun rejects_reserved_and_trailing() {
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("CON") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("con.txt") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("dir/LPT1.dat") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("x.") }
        assertThrows(IllegalArgumentException::class.java) { sanitizeRelPath("x ") }
    }
}
