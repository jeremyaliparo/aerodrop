package com.aerodrop.app

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.os.Build
import androidx.core.content.FileProvider
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest

internal data class SemVer(
    val major: Int,
    val minor: Int,
    val patch: Int,
) : Comparable<SemVer> {
    override fun compareTo(other: SemVer): Int {
        if (major != other.major) return major.compareTo(other.major)
        if (minor != other.minor) return minor.compareTo(other.minor)
        return patch.compareTo(other.patch)
    }

    override fun toString(): String = "$major.$minor.$patch"
}

data class ReleaseUpdateInfo(
    internal val version: SemVer,
    val tag: String,
    val releaseUrl: String,
    val notes: String,
    val assetName: String,
    val apkDownloadUrl: String,
    val assetSize: Long,
    val checksumsUrl: String,
) {
    val versionLabel: String get() = version.toString()
}

sealed class UpdateCheckResult {
    data class UpToDate(
        internal val current: SemVer,
        internal val latest: SemVer,
    ) : UpdateCheckResult() {
        val latestLabel: String get() = latest.toString()
    }

    data class Available(val info: ReleaseUpdateInfo) : UpdateCheckResult()
}

sealed class InstallLaunchResult {
    data object Launched : InstallLaunchResult()
    data object NeedsUnknownSourcesPermission : InstallLaunchResult()
    data class Failed(val message: String) : InstallLaunchResult()
}

class UpdateException(message: String, cause: Throwable? = null) : IOException(message, cause)

object AppUpdater {
    const val LATEST_RELEASE_API_URL =
        "https://api.github.com/repos/jeremyaliparo/aerodrop/releases/latest"
    const val RELEASES_PAGE_URL =
        "https://github.com/jeremyaliparo/aerodrop/releases"
    const val AUTO_CHECK_INTERVAL_MS = 12L * 3600L * 1000L

    private const val MAX_API_JSON_BYTES = 2 * 1024 * 1024
    private const val MAX_CHECKSUMS_BYTES = 64 * 1024
    private const val MAX_APK_BYTES = 128L * 1024L * 1024L
    private const val MAX_REDIRECTS = 5
    private const val CONNECT_TIMEOUT_MS = 15_000
    private const val READ_TIMEOUT_MS = 30_000
    private const val UPDATES_SUBDIR = "updates"

    internal fun parseSemVer(raw: String): SemVer? {
        val trimmed = raw.trim()
        val stripped = when {
            trimmed.startsWith('v') || trimmed.startsWith('V') -> trimmed.substring(1)
            else -> trimmed
        }
        val parts = stripped.split('.')
        if (parts.size != 3) return null
        if (parts.any { p -> p.isEmpty() || p.any { ch -> ch !in '0'..'9' } }) return null
        val major = parts[0].toIntOrNull() ?: return null
        val minor = parts[1].toIntOrNull() ?: return null
        val patch = parts[2].toIntOrNull() ?: return null
        return SemVer(major, minor, patch)
    }

    private fun extractHttpsHost(rawUrl: String): String? {
        if (!rawUrl.startsWith("https://")) return null
        if (rawUrl.any { it.code < 32 || it.code == 127 || it.isWhitespace() }) return null
        val rest = rawUrl.substring("https://".length)
        val authorityEnd = rest.indexOfFirst { it == '/' || it == '?' || it == '#' }
            .let { if (it < 0) rest.length else it }
        val authority = rest.substring(0, authorityEnd)
        if (authority.isEmpty() || authority.contains('@')) return null
        val colonIdx = authority.lastIndexOf(':')
        val host = if (colonIdx >= 0) {
            val port = authority.substring(colonIdx + 1)
            if (port != "443") return null
            authority.substring(0, colonIdx)
        } else {
            authority
        }
        return host.lowercase()
    }

    internal fun isAllowedGitHubUrl(rawUrl: String): Boolean {
        val host = extractHttpsHost(rawUrl) ?: return false
        if (host == "api.github.com" ||
            host == "github.com" ||
            host == "objects.githubusercontent.com" ||
            host == "release-assets.githubusercontent.com"
        ) {
            return true
        }
        if (host.endsWith(".githubusercontent.com")) {
            val sub = host.removeSuffix(".githubusercontent.com")
            if (sub.isEmpty() ||
                sub.startsWith('.') ||
                sub.endsWith('.') ||
                sub.startsWith('-') ||
                sub.endsWith('-') ||
                sub.contains("..")
            ) {
                return false
            }
            return sub.all { it in 'a'..'z' || it in '0'..'9' || it == '.' || it == '-' }
        }
        return false
    }

    internal fun sanitizeReleasePageUrl(rawUrl: String?): String {
        if (rawUrl != null && isAllowedGitHubUrl(rawUrl) && rawUrl.startsWith("https://github.com/")) {
            return rawUrl
        }
        return RELEASES_PAGE_URL
    }

    internal fun parseSha256Sums(content: String): Map<String, String> {
        val result = LinkedHashMap<String, String>()
        val lines = content.split('\n')
        for ((idx, rawLine) in lines.withIndex()) {
            val line = rawLine.trimEnd('\r').trim()
            if (line.isEmpty()) continue
            val wsIdx = line.indexOfFirst { it == ' ' || it == '\t' }
            if (wsIdx <= 0) {
                throw UpdateException("Malformed checksum line ${idx + 1}")
            }
            val hex = line.substring(0, wsIdx).lowercase()
            if (hex.length != 64 || hex.any { ch -> ch !in '0'..'9' && ch !in 'a'..'f' }) {
                throw UpdateException("Invalid SHA-256 digest on line ${idx + 1}")
            }
            var rest = line.substring(wsIdx).trimStart()
            if (rest.startsWith('*')) {
                rest = rest.substring(1)
            }
            if (rest.startsWith("./")) {
                rest = rest.substring(2)
            }
            if (rest.isEmpty()) {
                throw UpdateException("Missing filename on checksum line ${idx + 1}")
            }
            result[rest] = hex
        }
        return result
    }

    internal fun parseLatestReleaseJson(jsonText: String, currentVersion: String): UpdateCheckResult {
        val root = MiniJson.parse(jsonText) as? Map<*, *>
            ?: throw UpdateException("Invalid release JSON object")
        val draft = root["draft"] as? Boolean ?: false
        val prerelease = root["prerelease"] as? Boolean ?: false
        if (draft || prerelease) {
            throw UpdateException("Latest release is a draft or prerelease")
        }
        val tagName = root["tag_name"] as? String
            ?: throw UpdateException("Release JSON missing tag_name")
        val current = parseSemVer(currentVersion)
            ?: throw UpdateException("Invalid current version: $currentVersion")
        val latest = parseSemVer(tagName)
            ?: throw UpdateException("Invalid release tag: $tagName")
        if (latest <= current) {
            return UpdateCheckResult.UpToDate(current = current, latest = latest)
        }

        val tag = if (tagName.startsWith('v')) tagName else "v${tagName.trimStart('V')}"
        val expectedApk = "aerodrop-android-$tag.apk"
        val expectedSums = "SHA256SUMS-$tag.txt"

        val assets = root["assets"] as? List<*>
            ?: throw UpdateException("Release JSON missing assets array")
        var apkUrl: String? = null
        var apkSize = 0L
        var sumsUrl: String? = null
        for (item in assets) {
            val obj = item as? Map<*, *> ?: continue
            val name = obj["name"] as? String ?: continue
            val dlUrl = obj["browser_download_url"] as? String ?: continue
            when (name) {
                expectedApk -> {
                    apkUrl = dlUrl
                    apkSize = (obj["size"] as? Number)?.toLong() ?: 0L
                }
                expectedSums -> sumsUrl = dlUrl
            }
        }
        if (apkUrl == null) throw UpdateException("Release is missing $expectedApk")
        if (sumsUrl == null) throw UpdateException("Release is missing $expectedSums")
        if (!isAllowedGitHubUrl(apkUrl)) throw UpdateException("Disallowed APK download URL")
        if (!isAllowedGitHubUrl(sumsUrl)) throw UpdateException("Disallowed checksums download URL")

        val releaseUrl = sanitizeReleasePageUrl(root["html_url"] as? String)
        val notes = (root["body"] as? String)?.trim().orEmpty()

        return UpdateCheckResult.Available(
            ReleaseUpdateInfo(
                version = latest,
                tag = tag,
                releaseUrl = releaseUrl,
                notes = notes,
                assetName = expectedApk,
                apkDownloadUrl = apkUrl,
                assetSize = apkSize,
                checksumsUrl = sumsUrl,
            ),
        )
    }

    private fun resolveRedirect(currentUrl: String, location: String): String {
        val target = when {
            location.startsWith("https://") -> location
            location.startsWith("/") -> {
                val host = extractHttpsHost(currentUrl)
                    ?: throw UpdateException("Invalid redirect origin URL")
                "https://$host$location"
            }
            else -> throw UpdateException("Disallowed redirect location")
        }
        if (!isAllowedGitHubUrl(target)) {
            throw UpdateException("Redirect host is not an allowed GitHub host")
        }
        return target
    }

    private fun openValidatedConnection(
        initialUrl: String,
        currentVersion: String,
        initialAccept: String? = null,
    ): HttpURLConnection {
        if (!isAllowedGitHubUrl(initialUrl)) {
            throw UpdateException("Disallowed update URL")
        }
        var currentUrl = initialUrl
        var accept = initialAccept
        for (hop in 0..MAX_REDIRECTS) {
            val conn = (URL(currentUrl).openConnection() as HttpURLConnection).apply {
                instanceFollowRedirects = false
                requestMethod = "GET"
                connectTimeout = CONNECT_TIMEOUT_MS
                readTimeout = READ_TIMEOUT_MS
                setRequestProperty("User-Agent", "aerodrop-android/$currentVersion")
                if (accept != null) {
                    setRequestProperty("Accept", accept)
                }
            }
            val status = conn.responseCode
            if (status == 301 || status == 302 || status == 303 || status == 307 || status == 308) {
                val location = conn.getHeaderField("Location")
                conn.disconnect()
                if (hop == MAX_REDIRECTS || location.isNullOrBlank()) {
                    throw UpdateException("Too many redirects or missing Location header")
                }
                currentUrl = resolveRedirect(currentUrl, location)
                accept = null
                continue
            }
            if (status != HttpURLConnection.HTTP_OK) {
                conn.disconnect()
                val msg = when (status) {
                    401 -> "GitHub authentication failed (401)."
                    403, 429 -> "GitHub API rate limit reached. Try again later."
                    404 -> "Release feed not found (404). The repository may be private."
                    else -> "GitHub returned HTTP $status."
                }
                throw UpdateException(msg)
            }
            return conn
        }
        throw UpdateException("Too many redirects")
    }

    private fun readTextLimited(conn: HttpURLConnection, maxBytes: Int): String {
        val out = ByteArrayOutputStream()
        conn.inputStream.use { input ->
            val buf = ByteArray(8 * 1024)
            var total = 0
            while (true) {
                val n = input.read(buf)
                if (n < 0) break
                total += n
                if (total > maxBytes) {
                    throw UpdateException("Response exceeded size limit")
                }
                out.write(buf, 0, n)
            }
        }
        return out.toString(Charsets.UTF_8.name())
    }

    fun checkForUpdate(currentVersion: String): UpdateCheckResult {
        val conn = openValidatedConnection(
            initialUrl = LATEST_RELEASE_API_URL,
            currentVersion = currentVersion,
            initialAccept = "application/vnd.github+json",
        )
        return try {
            val body = readTextLimited(conn, MAX_API_JSON_BYTES)
            parseLatestReleaseJson(body, currentVersion)
        } finally {
            conn.disconnect()
        }
    }

    private fun sha256HexOfFile(file: File): String {
        val md = MessageDigest.getInstance("SHA-256")
        FileInputStream(file).use { input ->
            val buf = ByteArray(64 * 1024)
            while (true) {
                val n = input.read(buf)
                if (n < 0) break
                md.update(buf, 0, n)
            }
        }
        return md.digest().joinToString("") { "%02x".format(it) }
    }

    private fun hexToBytes(hex: String): ByteArray {
        val out = ByteArray(hex.length / 2)
        for (i in out.indices) {
            out[i] = hex.substring(i * 2, i * 2 + 2).toInt(16).toByte()
        }
        return out
    }

    fun downloadAndVerifyApk(
        cacheDir: File,
        info: ReleaseUpdateInfo,
        currentVersion: String,
        onProgress: (Long, Long) -> Unit,
    ): File {
        val updatesDir = File(cacheDir, UPDATES_SUBDIR)
        if (!updatesDir.exists() && !updatesDir.mkdirs()) {
            throw UpdateException("Could not create updates cache directory")
        }

        val sumsConn = openValidatedConnection(
            initialUrl = info.checksumsUrl,
            currentVersion = currentVersion,
        )
        val sumsText = try {
            readTextLimited(sumsConn, MAX_CHECKSUMS_BYTES)
        } finally {
            sumsConn.disconnect()
        }
        val checksums = parseSha256Sums(sumsText)
        val expectedHex = checksums[info.assetName]
            ?: throw UpdateException("SHA256SUMS is missing entry for ${info.assetName}")
        val expectedBytes = hexToBytes(expectedHex)

        val finalFile = File(updatesDir, info.assetName)
        if (finalFile.isFile) {
            val existingOk = runCatching {
                MessageDigest.isEqual(expectedBytes, hexToBytes(sha256HexOfFile(finalFile)))
            }.getOrDefault(false)
            if (existingOk) {
                onProgress(finalFile.length(), finalFile.length())
                return finalFile
            }
            finalFile.delete()
        }

        val tmpFile = File(updatesDir, "${info.assetName}.tmp")
        if (tmpFile.exists()) {
            tmpFile.delete()
        }

        val apkConn = openValidatedConnection(
            initialUrl = info.apkDownloadUrl,
            currentVersion = currentVersion,
        )
        try {
            val totalHeader = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                apkConn.contentLengthLong
            } else {
                apkConn.contentLength.toLong()
            }
            val totalBytes = if (totalHeader > 0L) totalHeader else info.assetSize
            val md = MessageDigest.getInstance("SHA-256")
            var downloaded = 0L
            var lastEmitMs = 0L
            FileOutputStream(tmpFile).use { output ->
                apkConn.inputStream.use { input ->
                    val buf = ByteArray(64 * 1024)
                    while (true) {
                        val n = input.read(buf)
                        if (n < 0) break
                        downloaded += n
                        if (downloaded > MAX_APK_BYTES) {
                            throw UpdateException("APK exceeded size limit")
                        }
                        output.write(buf, 0, n)
                        md.update(buf, 0, n)
                        val now = System.currentTimeMillis()
                        if (now - lastEmitMs >= 150L) {
                            lastEmitMs = now
                            onProgress(downloaded, totalBytes)
                        }
                    }
                }
                output.fd.sync()
            }
            onProgress(downloaded, totalBytes)

            val actualBytes = md.digest()
            if (!MessageDigest.isEqual(expectedBytes, actualBytes)) {
                tmpFile.delete()
                throw UpdateException("SHA-256 verification failed for ${info.assetName}")
            }
            if (!tmpFile.renameTo(finalFile)) {
                tmpFile.delete()
                throw UpdateException("Could not finalize downloaded APK")
            }
            return finalFile
        } catch (t: Throwable) {
            tmpFile.delete()
            if (t is UpdateException) throw t
            throw UpdateException(t.message ?: "Download failed", t)
        } finally {
            apkConn.disconnect()
        }
    }

    internal fun cleanupOldApks(cacheDir: File, currentVersion: String) {
        val updatesDir = File(cacheDir, UPDATES_SUBDIR)
        if (!updatesDir.isDirectory) return
        val current = parseSemVer(currentVersion)
        val files = updatesDir.listFiles() ?: return
        for (file in files) {
            val name = file.name
            if (name.endsWith(".tmp")) {
                file.delete()
                continue
            }
            if (name.startsWith("aerodrop-android-") && name.endsWith(".apk") && current != null) {
                val verStr = name
                    .removePrefix("aerodrop-android-")
                    .removeSuffix(".apk")
                val fileVer = parseSemVer(verStr)
                if (fileVer == null || fileVer <= current) {
                    file.delete()
                }
            }
        }
    }

    fun launchApkInstaller(context: Context, apkFile: File): InstallLaunchResult {
        if (!apkFile.isFile) {
            return InstallLaunchResult.Failed("Downloaded APK is missing")
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            !context.packageManager.canRequestPackageInstalls()
        ) {
            return InstallLaunchResult.NeedsUnknownSourcesPermission
        }
        return try {
            val uri = FileProvider.getUriForFile(
                context,
                "${context.packageName}.fileprovider",
                apkFile,
            )
            val intent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, "application/vnd.android.package-archive")
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            context.startActivity(intent)
            InstallLaunchResult.Launched
        } catch (e: ActivityNotFoundException) {
            InstallLaunchResult.Failed("No package installer available on this device")
        } catch (e: Exception) {
            InstallLaunchResult.Failed(e.message ?: "Could not launch installer")
        }
    }
}

/**
 * Minimal pure-Kotlin RFC 8259 JSON parser so unit tests run on the JVM without
 * depending on Android's stubbed org.json implementation.
 */
internal object MiniJson {
    fun parse(text: String): Any? {
        val p = Parser(text)
        val value = p.parseValue()
        p.skipWhitespace()
        if (!p.isAtEnd()) {
            throw UpdateException("Unexpected trailing JSON content")
        }
        return value
    }

    private class Parser(private val src: String) {
        private var pos = 0

        fun isAtEnd(): Boolean = pos >= src.length

        fun skipWhitespace() {
            while (pos < src.length) {
                when (src[pos]) {
                    ' ', '\t', '\r', '\n' -> pos++
                    else -> return
                }
            }
        }

        fun parseValue(): Any? {
            skipWhitespace()
            if (isAtEnd()) throw UpdateException("Unexpected end of JSON")
            return when (src[pos]) {
                '{' -> parseObject()
                '[' -> parseArray()
                '"' -> parseString()
                't' -> parseLiteral("true", true)
                'f' -> parseLiteral("false", false)
                'n' -> parseLiteral("null", null)
                '-', in '0'..'9' -> parseNumber()
                else -> throw UpdateException("Unexpected JSON char '${src[pos]}' at $pos")
            }
        }

        private fun parseObject(): Map<String, Any?> {
            pos++ // '{'
            val map = LinkedHashMap<String, Any?>()
            skipWhitespace()
            if (!isAtEnd() && src[pos] == '}') {
                pos++
                return map
            }
            while (true) {
                skipWhitespace()
                if (isAtEnd() || src[pos] != '"') {
                    throw UpdateException("Expected object key string at $pos")
                }
                val key = parseString()
                skipWhitespace()
                if (isAtEnd() || src[pos] != ':') {
                    throw UpdateException("Expected ':' after object key at $pos")
                }
                pos++
                map[key] = parseValue()
                skipWhitespace()
                if (isAtEnd()) throw UpdateException("Unterminated JSON object")
                when (src[pos]) {
                    ',' -> pos++
                    '}' -> {
                        pos++
                        return map
                    }
                    else -> throw UpdateException("Expected ',' or '}' in object at $pos")
                }
            }
        }

        private fun parseArray(): List<Any?> {
            pos++ // '['
            val list = ArrayList<Any?>()
            skipWhitespace()
            if (!isAtEnd() && src[pos] == ']') {
                pos++
                return list
            }
            while (true) {
                list.add(parseValue())
                skipWhitespace()
                if (isAtEnd()) throw UpdateException("Unterminated JSON array")
                when (src[pos]) {
                    ',' -> pos++
                    ']' -> {
                        pos++
                        return list
                    }
                    else -> throw UpdateException("Expected ',' or ']' in array at $pos")
                }
            }
        }

        private fun parseString(): String {
            pos++ // '"'
            val sb = StringBuilder()
            while (pos < src.length) {
                val ch = src[pos++]
                when (ch) {
                    '"' -> return sb.toString()
                    '\\' -> {
                        if (pos >= src.length) throw UpdateException("Unterminated escape")
                        when (val esc = src[pos++]) {
                            '"', '\\', '/' -> sb.append(esc)
                            'b' -> sb.append('\b')
                            'f' -> sb.append('\u000C')
                            'n' -> sb.append('\n')
                            'r' -> sb.append('\r')
                            't' -> sb.append('\t')
                            'u' -> {
                                if (pos + 4 > src.length) {
                                    throw UpdateException("Invalid unicode escape")
                                }
                                val code = src.substring(pos, pos + 4).toIntOrNull(16)
                                    ?: throw UpdateException("Invalid unicode hex")
                                sb.append(code.toChar())
                                pos += 4
                            }
                            else -> throw UpdateException("Invalid escape '\\$esc'")
                        }
                    }
                    else -> sb.append(ch)
                }
            }
            throw UpdateException("Unterminated JSON string")
        }

        private fun parseLiteral(lit: String, value: Any?): Any? {
            if (src.startsWith(lit, pos)) {
                pos += lit.length
                return value
            }
            throw UpdateException("Expected literal '$lit' at $pos")
        }

        private fun parseNumber(): Number {
            val start = pos
            if (src[pos] == '-') pos++
            while (pos < src.length && src[pos] in '0'..'9') pos++
            var isFloat = false
            if (pos < src.length && src[pos] == '.') {
                isFloat = true
                pos++
                while (pos < src.length && src[pos] in '0'..'9') pos++
            }
            if (pos < src.length && (src[pos] == 'e' || src[pos] == 'E')) {
                isFloat = true
                pos++
                if (pos < src.length && (src[pos] == '+' || src[pos] == '-')) pos++
                while (pos < src.length && src[pos] in '0'..'9') pos++
            }
            val token = src.substring(start, pos)
            return if (isFloat) {
                token.toDoubleOrNull() ?: throw UpdateException("Invalid number '$token'")
            } else {
                token.toLongOrNull() ?: token.toDoubleOrNull()
                    ?: throw UpdateException("Invalid number '$token'")
            }
        }
    }
}
