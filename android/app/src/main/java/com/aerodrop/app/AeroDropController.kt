package com.aerodrop.app

import android.content.ContentValues
import android.content.Context
import android.net.Uri
import android.os.Build
import android.os.ParcelFileDescriptor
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

class AeroDropController(private val appContext: Context) : FfiEventListener, FfiReceiveTarget {
    private val _state = MutableStateFlow(UiState())
    val state: StateFlow<UiState> = _state.asStateFlow()

    @Volatile
    private var service: FfiService? = null
    private val startLock = Any()
    private val openUris = ConcurrentHashMap<ULong, Uri>()

    fun ensureStarted() {
        synchronized(startLock) {
            if (service != null) return
            Thread {
                try {
                    val cfg = FfiServiceConfig(
                        name = Build.MODEL ?: "Android phone",
                        configDir = File(appContext.filesDir, "service").absolutePath,
                        downloadsDir = null,
                        port = 47820u,
                        enableMdns = true,
                        streams = 4u,
                    )
                    val svc = FfiService.start(cfg, this, this)
                    service = svc
                    _state.update { it.copy(qr = runCatching { svc.pairingQr() }.getOrNull()) }
                } catch (e: Exception) {
                    toast("Failed to start AeroDrop service: ${e.message}")
                }
            }.start()
        }
    }

    fun localAddr(): String? = service?.let { runCatching { it.localAddr() }.getOrNull() }
    fun deviceId(): String? = service?.let { runCatching { it.deviceId() }.getOrNull() }

    fun pairWithUri(uri: String) {
        val svc = service ?: run { toast("Service not ready yet"); return }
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
        try {
            service?.respondOffer(transferId, accept)
        } catch (e: Exception) {
            toast("Failed to respond: ${e.message}")
        }
    }

    fun sendUris(deviceId: String, uris: List<Uri>) {
        val svc = service ?: run { toast("Service not ready yet"); return }
        val items = mutableListOf<FfiSendItem>()
        val detached = mutableListOf<Int>()
        try {
            val resolver = appContext.contentResolver
            for (uri in uris) {
                var name: String? = null
                resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
                    if (c.moveToFirst()) {
                        val idx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                        if (idx >= 0) name = c.getString(idx)
                    }
                }
                val displayName = name ?: uri.lastPathSegment ?: "file"
                val pfd = resolver.openFileDescriptor(uri, "r")
                    ?: throw IllegalArgumentException("cannot open $displayName")
                val size = pfd.statSize
                if (size <= 0) {
                    pfd.close()
                    throw IllegalArgumentException("empty or unavailable file: $displayName")
                }
                val fd = pfd.detachFd()
                detached.add(fd)
                items.add(FfiSendItem(name = displayName, size = size.toULong(), fd = fd))
            }
            svc.sendItems(deviceId, items)
        } catch (e: Exception) {
            // Close fds we detached but whose ownership did not transfer on success.
            detached.forEach { fd ->
                try {
                    ParcelFileDescriptor.adoptFd(fd).close()
                } catch (_: Exception) {
                }
            }
            toast("Send failed: ${e.message}")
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
                    val idx = s.transfers.indexOfFirst { it.id == event.transferId && it.incoming == incoming }
                    val row = if (idx >= 0) s.transfers[idx] else UiTransfer(
                        event.transferId, incoming, event.target,
                    )
                    val samples = (row.samples + (now to event.bytes))
                        .filter { now - it.first <= 2000 }
                    val updated = row.copy(bytes = event.bytes, total = event.total, samples = samples)
                    val list = if (idx >= 0) s.transfers.toMutableList().also { it[idx] = updated }
                    else s.transfers + updated
                    s.copy(transfers = list.takeLast(8))
                }
                is FfiEvent.Finished -> {
                    val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                    val idx = s.transfers.indexOfFirst { it.id == event.transferId && it.incoming == incoming }
                    val row = if (idx >= 0) s.transfers[idx] else UiTransfer(
                        event.transferId, incoming, event.target,
                    )
                    val done = row.copy(
                        bytes = if (event.ok && row.total > 0uL) row.total else row.bytes,
                        finished = Triple(event.ok, event.message, now),
                    )
                    val list = if (idx >= 0) s.transfers.toMutableList().also { it[idx] = done }
                    else s.transfers + done
                    s.copy(transfers = list.takeLast(8))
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
        val parts = relPath.split('/').filter { it.isNotEmpty() }
        val filename = parts.lastOrNull() ?: throw FfiException.Msg("empty path")
        val subdirs = parts.dropLast(1)
        val relativePath = buildString {
            append("Download/AeroDrop/")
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
        val uri = appContext.contentResolver
            .insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: throw FfiException.Msg("MediaStore insert failed for $relPath")
        openUris[fileId] = uri
        val pfd = appContext.contentResolver.openFileDescriptor(uri, "rw")
            ?: throw FfiException.Msg("cannot open created file $relPath")
        return pfd.detachFd()
    }

    override fun commit(fileId: ULong) {
        val uri = openUris.remove(fileId)
            ?: throw FfiException.Msg("unknown fileId $fileId")
        val values = ContentValues().apply {
            put(MediaStore.Downloads.IS_PENDING, 0)
        }
        appContext.contentResolver.update(uri, values, null, null)
    }

    override fun abort(fileId: ULong) {
        val uri = openUris.remove(fileId) ?: return
        appContext.contentResolver.delete(uri, null, null)
    }
}

fun Context.toast(msg: String) {
    Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
}
