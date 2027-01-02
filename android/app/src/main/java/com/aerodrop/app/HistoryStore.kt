package com.aerodrop.app

import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

enum class OrganizeMode {
    FLAT,
    BY_DEVICE,
    BY_DATE;

    fun label(): String = when (this) {
        FLAT -> "Flat"
        BY_DEVICE -> "By device"
        BY_DATE -> "By date"
    }

    fun next(): OrganizeMode = when (this) {
        FLAT -> BY_DEVICE
        BY_DEVICE -> BY_DATE
        BY_DATE -> FLAT
    }
}

private val SUBFOLDER_WINDOWS_RESERVED = setOf(
    "CON", "PRN", "AUX", "NUL",
    "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
)

fun sanitizeSubfolderName(raw: String): String {
    val cleaned = buildString {
        for (ch in raw) {
            if (ch.code < 32 || ch.code == 127) continue
            if (ch in "<>:\"/\\|?*") continue
            append(ch)
        }
    }
    var trimmed = cleaned.trim().trimEnd('.', ' ')
    if (trimmed.length > 64) {
        trimmed = trimmed.substring(0, 64).trimEnd('.', ' ')
    }
    if (trimmed.isEmpty() || trimmed == "." || trimmed == "..") {
        return "Device"
    }
    val base = trimmed.substringBefore('.').trimEnd(' ').uppercase(Locale.US)
    return if (base in SUBFOLDER_WINDOWS_RESERVED) "_$trimmed" else trimmed
}

fun todayYmdUtc(nowMs: Long = System.currentTimeMillis()): String {
    val fmt = SimpleDateFormat("yyyy-MM-dd", Locale.US)
    fmt.timeZone = java.util.TimeZone.getTimeZone("UTC")
    return fmt.format(Date(nowMs))
}

fun buildReceiveSubpath(
    mode: OrganizeMode,
    peerName: String?,
    dateYmd: String,
): String? = when (mode) {
    OrganizeMode.FLAT -> null
    OrganizeMode.BY_DEVICE -> sanitizeSubfolderName(peerName ?: "Device")
    OrganizeMode.BY_DATE -> sanitizeSubfolderName(dateYmd)
}

fun extractFirstHttpUrl(text: String): String? {
    val trailing = charArrayOf('.', ',', ';', ':', '!', '?', ')', ']', '}', '>', '"', '\'')
    for (raw in text.split(Regex("\\s+"))) {
        if (raw.isEmpty()) continue
        val lower = raw.lowercase(Locale.US)
        val start = when {
            lower.contains("https://") -> lower.indexOf("https://")
            lower.contains("http://") -> lower.indexOf("http://")
            else -> continue
        }
        val candidate = raw.substring(start).trimEnd { it in trailing }
        if (candidate.any { it.code < 32 || it.code == 127 || it.isWhitespace() }) continue
        val schemeEnd = candidate.indexOf("://")
        if (schemeEnd < 0) continue
        val rest = candidate.substring(schemeEnd + 3)
        if (rest.isNotEmpty() && !rest.startsWith('/')) {
            return candidate
        }
    }
    return null
}

private val EXECUTABLE_EXTENSIONS = setOf(
    "exe", "msi", "msp", "bat", "cmd", "ps1", "psm1", "vbs", "vbe",
    "js", "jse", "wsf", "wsh", "scr", "com", "pif", "reg", "lnk",
    "hta", "sh", "bash", "zsh", "appimage", "run", "apk", "jar",
    "dll", "so", "dylib",
)

fun isExecutableOrScript(relPath: String): Boolean {
    val leaf = relPath.substringAfterLast('/').substringAfterLast('\\')
    val dot = leaf.lastIndexOf('.')
    if (dot <= 0 || dot == leaf.length - 1) return false
    return leaf.substring(dot + 1).lowercase(Locale.US) in EXECUTABLE_EXTENSIONS
}

fun looksLikeSecretText(text: String): Boolean =
    text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----")

data class StoredHistoryItem(
    val incoming: Boolean,
    val isText: Boolean,
    val target: String,
    val files: List<String>,
    val textContent: String?,
    val size: Long,
    val avgMbps: Double?,
    val ok: Boolean,
    val cancelled: Boolean,
    val message: String,
    val timestampMs: Long,
)

object HistoryStore {
    const val MAX_ITEMS = 100

    private fun jsonEscape(value: String): String = buildString(value.length + 2) {
        append('"')
        for (ch in value) {
            when (ch) {
                '"' -> append("\\\"")
                '\\' -> append("\\\\")
                '\b' -> append("\\b")
                '\u000C' -> append("\\f")
                '\n' -> append("\\n")
                '\r' -> append("\\r")
                '\t' -> append("\\t")
                else -> if (ch.code < 0x20) {
                    append("\\u%04x".format(ch.code))
                } else {
                    append(ch)
                }
            }
        }
        append('"')
    }

    private fun serialize(items: List<StoredHistoryItem>): String = buildString {
        append('[')
        items.take(MAX_ITEMS).forEachIndexed { idx, item ->
            if (idx > 0) append(',')
            append('{')
            append("\"incoming\":").append(item.incoming).append(',')
            append("\"isText\":").append(item.isText).append(',')
            append("\"target\":").append(jsonEscape(item.target)).append(',')
            append("\"files\":[")
            item.files.forEachIndexed { fi, f ->
                if (fi > 0) append(',')
                append(jsonEscape(f))
            }
            append("],")
            append("\"textContent\":").append(item.textContent?.let(::jsonEscape) ?: "null").append(',')
            append("\"size\":").append(item.size).append(',')
            val avg = item.avgMbps
            append("\"avgMbps\":").append(if (avg != null && avg.isFinite()) avg.toString() else "null").append(',')
            append("\"ok\":").append(item.ok).append(',')
            append("\"cancelled\":").append(item.cancelled).append(',')
            append("\"message\":").append(jsonEscape(item.message)).append(',')
            append("\"timestampMs\":").append(item.timestampMs)
            append('}')
        }
        append(']')
    }

    fun load(file: File): List<StoredHistoryItem> {
        if (!file.isFile) return emptyList()
        return runCatching {
            val parsed = MiniJson.parse(file.readText(Charsets.UTF_8)) as? List<*> ?: return emptyList()
            parsed.take(MAX_ITEMS).mapNotNull { raw ->
                val m = raw as? Map<*, *> ?: return@mapNotNull null
                val files = (m["files"] as? List<*>)?.mapNotNull { it as? String } ?: emptyList()
                StoredHistoryItem(
                    incoming = m["incoming"] as? Boolean ?: false,
                    isText = m["isText"] as? Boolean ?: false,
                    target = m["target"] as? String ?: "",
                    files = files,
                    textContent = m["textContent"] as? String,
                    size = (m["size"] as? Number)?.toLong() ?: 0L,
                    avgMbps = (m["avgMbps"] as? Number)?.toDouble(),
                    ok = m["ok"] as? Boolean ?: false,
                    cancelled = m["cancelled"] as? Boolean ?: false,
                    message = m["message"] as? String ?: "",
                    timestampMs = (m["timestampMs"] as? Number)?.toLong() ?: 0L,
                )
            }
        }.getOrDefault(emptyList())
    }

    fun save(file: File, items: List<StoredHistoryItem>) {
        runCatching {
            file.parentFile?.mkdirs()
            val tmp = File(file.parentFile, "${file.name}.tmp")
            tmp.writeText(serialize(items), Charsets.UTF_8)
            if (!tmp.renameTo(file)) {
                file.writeText(serialize(items), Charsets.UTF_8)
                tmp.delete()
            }
        }
    }
}
