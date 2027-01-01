package com.aerodrop.app

import android.content.ContentValues
import android.content.Context
import android.net.Uri
import android.os.Build
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import android.widget.Toast
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import uniffi.aerodrop_ffi.FfiEntry
import uniffi.aerodrop_ffi.FfiEvent
import uniffi.aerodrop_ffi.FfiEventListener
import uniffi.aerodrop_ffi.FfiException
import uniffi.aerodrop_ffi.FfiPairingQr
import uniffi.aerodrop_ffi.FfiPeerInfo
import uniffi.aerodrop_ffi.FfiReceiveTarget
import uniffi.aerodrop_ffi.FfiSendItem
import uniffi.aerodrop_ffi.FfiService
import uniffi.aerodrop_ffi.FfiServiceConfig
import uniffi.aerodrop_ffi.FfiTrustedInfo
import java.io.File
import java.util.concurrent.ConcurrentHashMap

data class UiTransfer(
    val id: ULong,
    val incoming: Boolean,
    val target: String,
    val bytes: ULong = 0uL,
    val total: ULong = 0uL,
    val samples: List<Pair<Long, ULong>> = emptyList(),
    val finished: Triple<Boolean, String, Long>? = null,
    val startedAtMs: Long? = null,
    val avgMbps: Double? = null,
) {
    fun speedMbps(nowMs: Long): Double {
        val first = samples.firstOrNull() ?: return 0.0
        val dt = (nowMs - first.first) / 1000.0
        if (dt < 0.05 || bytes <= first.second) return 0.0
        return (bytes - first.second).toDouble() / 1e6 / dt
    }
    val fraction: Float
        get() = when {
            total == 0uL -> if (finished != null) 1f else 0f
            else -> (bytes.toFloat() / total.toFloat()).coerceIn(0f, 1f)
        }
}

data class UiOffer(
    val transferId: ULong,
    val fromDeviceId: String,
    val fromName: String,
    val entries: List<FfiEntry>,
    val totalBytes: ULong,
)

data class UiState(
    val trusted: List<FfiTrustedInfo> = emptyList(),
    val peers: List<FfiPeerInfo> = emptyList(),
    val onlineIds: Set<String> = emptySet(),
    val transfers: List<UiTransfer> = emptyList(),
    val offer: UiOffer? = null,
    val qr: FfiPairingQr? = null,
    val toast: String? = null,
    val toastAt: Long = 0L,
)

private val WINDOWS_RESERVED = setOf(
    "CON", "PRN", "AUX", "NUL",
    "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
)

/**
 * Defense-in-depth receive-path validation (core already sanitizes).
 * Returns the validated components; throws [IllegalArgumentException] on any
 * unsafe input: empty, backslash/NUL/control, absolute, `.`/`..` components,
 * trailing dot/space, `<>:"|?*`, Windows reserved names, overlong component.
 */
fun sanitizeRelPath(relPath: String): List<String> {
    require(relPath.isNotEmpty()) { "empty path" }
    require(!relPath.contains('\\')) { "backslash in path" }
    require(relPath.none { it.code < 32 || it.code == 127 }) { "control char in path" }
    require(!relPath.startsWith('/')) { "absolute path" }
    val parts = relPath.split('/').filter { it.isNotEmpty() }
    require(parts.isNotEmpty()) { "empty path" }
    for (part in parts) {
        require(part != "." && part != "..") { "dot component: $part" }
        require(!part.endsWith('.') && !part.endsWith(' ')) { "trailing dot/space: $part" }
        require(part.none { it in "<>:\"|?*" }) { "invalid char in component: $part" }
        require(part.length <= 255) { "component too long: $part" }
        val base = part.substringBefore('.').uppercase()
        require(base !in WINDOWS_RESERVED) { "reserved name: $part" }
    }
    return parts
}

class AerodropController(private val appContext: Context) : FfiEventListener, FfiReceiveTarget {
    private val _state = MutableStateFlow(UiState())
    val state: StateFlow<UiState> = _state.asStateFlow()

    @Volatile
    private var service: FfiService? = null

    @Volatile
    private var startRequested = false
    private val startLock = Any()
    private val openUris = ConcurrentHashMap<ULong, Uri>()

    // Held only while a transfer is active (reference-counted off, timed acquire).
    private val transferWakeLock: PowerManager.WakeLock by lazy {
        (appContext.getSystemService(Context.POWER_SERVICE) as PowerManager)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "aerodrop:transfer")
            .also { it.setReferenceCounted(false) }
    }

    @Volatile
    private var wakeLockHeld = false

    fun refreshTransferWakeLock(active: Boolean) {
        try {
            if (active && !wakeLockHeld) {
                transferWakeLock.acquire(10 * 60 * 1000L)
                wakeLockHeld = true
            } else if (!active && wakeLockHeld) {
                transferWakeLock.release()
                wakeLockHeld = false
            }
        } catch (_: Exception) {
        }
    }

    fun setAutoAccept(deviceId: String, enabled: Boolean) {
        val svc = service ?: run {
            toast("Starting…")
            return
        }
        try {
            svc.setAutoAccept(deviceId, enabled)
        } catch (e: Exception) {
            toast("Failed: ${e.message}")
        }
    }

    fun ensureStarted() {
        synchronized(startLock) {
            if (service != null || startRequested) return
            startRequested = true
            Thread {
                try {
                    val cfg = FfiServiceConfig(
                        name = Build.MODEL ?: "Android phone",
                        configDir = File(appContext.filesDir, "service").absolutePath,
                        downloadsDir = null,
                        port = 47820u,
                        enableMdns = true,
                        // 0 = core DEFAULT_STREAMS (24; tuned on real Wi-Fi).
                        streams = 0u,
                    )
                    val svc = FfiService.start(cfg, this, this)
                    service = svc
                    val snapTrusted =
                        runCatching { svc.trusted() }.getOrDefault(emptyList<FfiTrustedInfo>())
                    val snapPeers =
                        runCatching { svc.peers() }.getOrDefault(emptyList<FfiPeerInfo>())
                    _state.update {
                        it.copy(
                            qr = runCatching { svc.pairingQr() }.getOrNull(),
                            trusted = snapTrusted,
                            peers = snapPeers,
                            onlineIds = snapPeers.map { p -> p.deviceId }.toSet(),
                        )
                    }
                } catch (e: Exception) {
                    synchronized(startLock) { startRequested = false }
                    toast("Failed to start aerodrop service: ${e.message}")
                }
            }.start()
        }
    }

    fun localAddr(): String? = service?.let { runCatching { it.localAddr() }.getOrNull() }
    fun deviceId(): String? = service?.let { runCatching { it.deviceId() }.getOrNull() }

    fun pairWithUri(uri: String) {
        val svc = service ?: run { toast("Starting…"); return }
        try {
            svc.pairWithUri(uri)
        } catch (e: FfiException.Msg) {
            toast("Pairing failed: ${e.msg}")
        } catch (e: Exception) {
            toast("Pairing failed: ${e.message}")
        }
    }

    fun respondOffer(transferId: ULong, accept: Boolean) {
        _state.update { it.copy(offer = null) }
        val svc = service ?: run { toast("Starting…"); return }
        try {
            svc.respondOffer(transferId, accept)
        } catch (e: Exception) {
            toast("Failed to respond: ${e.message}")
        }
    }

    fun sendUris(deviceId: String, uris: List<Uri>): Boolean {
        val svc = service ?: run { toast("Starting…"); return false }
        val items = mutableListOf<FfiSendItem>()
        val detached = mutableListOf<Int>()
        var handedOff = false
        try {
            val resolver = appContext.contentResolver
            for (uri in uris) {
                var name: String? = null
                var querySize: Long? = null
                resolver.query(
                    uri,
                    arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                    null, null, null,
                )?.use { c ->
                    if (c.moveToFirst()) {
                        val ni = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                        if (ni >= 0) name = c.getString(ni)
                        val si = c.getColumnIndex(OpenableColumns.SIZE)
                        if (si >= 0 && !c.isNull(si)) querySize = c.getLong(si)
                    }
                }
                val displayName = name ?: uri.lastPathSegment ?: "file"
                val pfd = resolver.openFileDescriptor(uri, "r")
                    ?: throw IllegalArgumentException("cannot open $displayName")
                // vivo/Android 17 returns bogus pfd.statSize for MediaStore downloads URIs; SIZE column is authoritative.
                val statSize = pfd.statSize
                val size = when {
                    querySize != null && querySize > 0 -> querySize
                    statSize > 0 -> statSize
                    else -> {
                        pfd.close()
                        throw IllegalArgumentException("empty or unavailable file: $displayName")
                    }
                }
                val fd = pfd.detachFd()
                detached.add(fd)
                items.add(FfiSendItem(name = displayName, size = size.toULong(), fd = fd))
            }
            handedOff = true
            svc.sendItems(deviceId, items)
            refreshTransferWakeLock(true)
            return true
        } catch (e: Exception) {
            // Only close fds if sendItems was never invoked: once invoked,
            // Rust owns all fds and closes them on its error paths.
            if (!handedOff) {
                detached.forEach { fd ->
                    try {
                        ParcelFileDescriptor.adoptFd(fd).close()
                    } catch (_: Exception) {
                    }
                }
            }
            toast("Send failed: ${e.message}")
            return false
        }
    }

    private fun toast(msg: String) {
        _state.update { it.copy(toast = msg, toastAt = System.currentTimeMillis()) }
    }

    fun showToast(msg: String) = toast(msg)

    // ---- FfiEventListener ----
    override fun onEvent(event: FfiEvent) {
        val now = System.currentTimeMillis()
        _state.update { s ->
            when (event) {
                is FfiEvent.Peers -> s.copy(
                    peers = event.peers,
                    onlineIds = event.peers.map { it.deviceId }.toSet(),
                )
                is FfiEvent.Trusted -> s.copy(trusted = event.devices)
                is FfiEvent.PairingQr -> s.copy(qr = event.info)
                is FfiEvent.Offer -> s.copy(
                    offer = UiOffer(
                        event.transferId, event.fromDeviceId, event.fromName,
                        event.entries, event.totalBytes,
                    ),
                )
                is FfiEvent.Progress -> {
                    val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                    val targetLabel =
                        s.trusted.firstOrNull { it.deviceId == event.target }?.name ?: event.target
                    val idx = s.transfers.indexOfFirst { it.id == event.transferId && it.incoming == incoming }
                    val row = if (idx >= 0) s.transfers[idx] else UiTransfer(
                        event.transferId, incoming, targetLabel, startedAtMs = now,
                    )
                    val samples = (row.samples + (now to event.bytes))
                        .filter { now - it.first <= 2000 }
                    val updated = row.copy(bytes = event.bytes, total = event.total, samples = samples)
                    val list = if (idx >= 0) s.transfers.toMutableList().also { it[idx] = updated }
                    else s.transfers + updated
                    refreshTransferWakeLock(true)
                    s.copy(transfers = list.takeLast(8))
                }
                is FfiEvent.Finished -> {
                    val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                    val targetLabel =
                        s.trusted.firstOrNull { it.deviceId == event.target }?.name ?: event.target
                    val idx = s.transfers.indexOfFirst { it.id == event.transferId && it.incoming == incoming }
                    val row = if (idx >= 0) s.transfers[idx] else UiTransfer(
                        event.transferId, incoming, targetLabel,
                    )
                    val finalBytes = if (event.ok && row.total > 0uL) row.total else row.bytes
                    val avg = row.startedAtMs?.let { st ->
                        val dt = (now - st) / 1000.0
                        if (dt >= 0.05 && finalBytes > 0uL) finalBytes.toDouble() / 1e6 / dt else null
                    }
                    val done = row.copy(
                        bytes = finalBytes,
                        finished = Triple(event.ok, event.message, now),
                        avgMbps = avg,
                    )
                    val list = if (idx >= 0) s.transfers.toMutableList().also { it[idx] = done }
                    else s.transfers + done
                    val capped = list.takeLast(8)
                    refreshTransferWakeLock(capped.any { it.finished == null })
                    s.copy(transfers = capped)
                }
                is FfiEvent.Paired -> {
                    val trusted = s.trusted.filter { it.deviceId != event.device.deviceId } + event.device
                    s.copy(
                        trusted = trusted,
                        toast = "${event.device.name} paired",
                        toastAt = now,
                    )
                }
                is FfiEvent.Error -> s.copy(toast = event.message, toastAt = now)
            }
        }
    }

    // ---- FfiReceiveTarget (MediaStore-backed) ----
    override fun open(fileId: ULong, relPath: String, size: ULong): Int {
        val parts = try {
            sanitizeRelPath(relPath)
        } catch (e: IllegalArgumentException) {
            throw FfiException.Msg("invalid receive path: ${e.message}")
        }
        val filename = parts.last()
        val subdirs = parts.dropLast(1)
        val relativePath = buildString {
            append("Download/aerodrop/")
            if (subdirs.isNotEmpty()) {
                append(subdirs.joinToString("/"))
                append('/')
            }
        }
        val ext = filename.substringAfterLast('.', "").lowercase()
        val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)
            ?: "application/octet-stream"
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, filename)
            put(MediaStore.Downloads.MIME_TYPE, mime)
            put(MediaStore.Downloads.RELATIVE_PATH, relativePath)
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val resolver = appContext.contentResolver
        val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: throw FfiException.Msg("MediaStore insert failed for $relPath")
        val fd = try {
            val pfd = resolver.openFileDescriptor(uri, "rw")
                ?: throw FfiException.Msg("cannot open created file $relPath")
            pfd.detachFd()
        } catch (e: Exception) {
            // Clean up the pending MediaStore entry we just created.
            runCatching { resolver.delete(uri, null, null) }
            openUris.remove(fileId)
            throw e
        }
        openUris[fileId] = uri
        return fd
    }

    override fun commit(fileId: ULong) {
        val uri = openUris[fileId]
            ?: throw FfiException.Msg("unknown fileId $fileId")
        val values = ContentValues().apply {
            put(MediaStore.Downloads.IS_PENDING, 0)
        }
        val updated = appContext.contentResolver.update(uri, values, null, null)
        if (updated <= 0) {
            // Leave the entry in the map so core's abort(fileId) deletes it.
            throw FfiException.Msg("MediaStore commit failed for $fileId")
        }
        openUris.remove(fileId)
    }

    override fun abort(fileId: ULong) {
        val uri = openUris.remove(fileId) ?: return
        appContext.contentResolver.delete(uri, null, null)
    }
}

fun Context.toast(msg: String) {
    Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
}
