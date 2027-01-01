package com.aerodrop.app

import android.content.ContentValues
import android.content.Context
import android.content.Intent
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

fun summarizeFiles(files: List<String>): String = when (files.size) {
    0 -> "Transfer"
    1 -> files[0]
    2 -> "${files[0]}, ${files[1]}"
    else -> "${files[0]}, ${files[1]} +${files.size - 2} more"
}

data class UiTransfer(
    val id: ULong,
    val incoming: Boolean,
    val target: String,
    val files: List<String> = emptyList(),
    val paused: Boolean = false,
    val bytes: ULong = 0uL,
    val total: ULong = 0uL,
    val samples: List<Pair<Long, ULong>> = emptyList(),
    val sparkSamples: List<Float> = emptyList(),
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

    fun etaSecs(nowMs: Long): Double? {
        if (finished != null || total == 0uL || bytes >= total) return null
        val speedBps = speedMbps(nowMs) * 1e6
        if (speedBps <= 10_000.0) return null
        return (total - bytes).toDouble() / speedBps
    }

    val fraction: Float
        get() = when {
            total == 0uL -> if (finished != null) 1f else 0f
            else -> (bytes.toFloat() / total.toFloat()).coerceIn(0f, 1f)
        }
}

data class ActivityItem(
    val incoming: Boolean,
    val target: String,
    val files: List<String>,
    val size: ULong,
    val avgMbps: Double?,
    val ok: Boolean,
    val cancelled: Boolean,
    val message: String,
    val uri: Uri? = null,
    val mime: String = "*/*",
)

data class UiOffer(
    val transferId: ULong,
    val fromDeviceId: String,
    val fromName: String,
    val entries: List<FfiEntry>,
    val totalBytes: ULong,
    val receivedAtMs: Long = System.currentTimeMillis(),
)

data class UiState(
    val trusted: List<FfiTrustedInfo> = emptyList(),
    val peers: List<FfiPeerInfo> = emptyList(),
    val onlineIds: Set<String> = emptySet(),
    val transfers: List<UiTransfer> = emptyList(),
    val recentActivity: List<ActivityItem> = emptyList(),
    val offer: UiOffer? = null,
    val qr: FfiPairingQr? = null,
    val toast: String? = null,
    val toastAt: Long = 0L,
    val themeMode: ThemeMode = ThemeMode.SYSTEM,
    val listeningAddr: String? = null,
    val deviceName: String = Build.MODEL ?: "Android phone",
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
    private val prefs = appContext.getSharedPreferences("aerodrop_prefs", Context.MODE_PRIVATE)
    private val _state = MutableStateFlow(
        UiState(themeMode = loadThemeMode()),
    )
    val state: StateFlow<UiState> = _state.asStateFlow()

    @Volatile
    private var service: FfiService? = null

    @Volatile
    private var startRequested = false
    private val startLock = Any()
    private val openUris = ConcurrentHashMap<ULong, Triple<Uri, String, String>>()
    private var lastCommittedMeta: Triple<Uri, String, String>? = null
    private var lastNotifUpdateMs = 0L

    // Held only while a transfer is active (reference-counted off, timed acquire).
    private val transferWakeLock: PowerManager.WakeLock by lazy {
        (appContext.getSystemService(Context.POWER_SERVICE) as PowerManager)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "aerodrop:transfer")
            .also { it.setReferenceCounted(false) }
    }

    @Volatile
    private var wakeLockHeld = false

    private fun loadThemeMode(): ThemeMode {
        val raw = prefs.getString("theme_mode", ThemeMode.SYSTEM.name)
        return runCatching { ThemeMode.valueOf(raw ?: ThemeMode.SYSTEM.name) }
            .getOrDefault(ThemeMode.SYSTEM)
    }

    fun cycleTheme() {
        val next = _state.value.themeMode.next()
        prefs.edit().putString("theme_mode", next.name).apply()
        _state.update { it.copy(themeMode = next) }
    }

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

    fun removeTrusted(deviceId: String) {
        val svc = service ?: run {
            toast("Starting…")
            return
        }
        try {
            svc.removeTrusted(deviceId)
            toast("Device removed")
        } catch (e: Exception) {
            toast("Failed: ${e.message}")
        }
    }

    fun refreshPairToken() {
        val svc = service ?: return
        runCatching { svc.refreshPairToken() }.onSuccess { qr ->
            _state.update { it.copy(qr = qr) }
        }
    }

    fun setTransferPaused(transferId: ULong, paused: Boolean) {
        val svc = service ?: run { toast("Starting…"); return }
        runCatching { svc.setTransferPaused(transferId, paused) }
            .onFailure { toast("Failed: ${it.message}") }
    }

    fun cancelTransfer(transferId: ULong) {
        val svc = service ?: run { toast("Starting…"); return }
        runCatching { svc.cancelTransfer(transferId) }
            .onFailure { toast("Failed: ${it.message}") }
    }

    fun setDeviceName(name: String): Boolean {
        val svc = service ?: run { toast("Starting…"); return false }
        return try {
            val saved = svc.setDeviceName(name)
            _state.update { it.copy(deviceName = saved) }
            pushIdleNotification(_state.value)
            toast("Renamed to $saved")
            true
        } catch (e: FfiException.Msg) {
            toast(e.msg)
            false
        } catch (e: Exception) {
            toast("Rename failed: ${e.message}")
            false
        }
    }

    private fun pushIdleNotification(s: UiState) {
        if (s.transfers.any { it.finished == null }) return
        val ip = (s.qr?.addr ?: s.listeningAddr)?.substringBeforeLast(':')
        val onlineNames = s.trusted
            .filter { s.onlineIds.contains(it.deviceId) }
            .map { it.name }
        val title: String
        val subText: String?
        val content: String
        when {
            onlineNames.isNotEmpty() -> {
                title = "${s.deviceName} · Ready"
                subText = "${onlineNames.size} online"
                val shown = onlineNames.take(2).joinToString(", ")
                val extra = if (onlineNames.size > 2) " +${onlineNames.size - 2}" else ""
                content = if (!ip.isNullOrBlank()) "$shown$extra · $ip" else "Connected to $shown$extra"
            }
            s.trusted.isEmpty() -> {
                title = "${s.deviceName} · Ready to pair"
                subText = ip
                content = "Tap to scan your PC's QR code"
            }
            else -> {
                title = "${s.deviceName} · Standby"
                subText = ip
                content = "Listening on LAN · Tap to open"
            }
        }
        TransferService.updateIdleStatus(appContext, title, subText, content)
    }

    fun pushIdleStatusIfReady() {
        pushIdleNotification(_state.value)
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
                    val snapQr = runCatching { svc.pairingQr() }.getOrNull()
                    val snapAddr = runCatching { svc.localAddr() }.getOrNull()
                    val snapName = runCatching { svc.deviceName() }.getOrNull()
                    _state.update {
                        it.copy(
                            qr = snapQr,
                            trusted = snapTrusted,
                            peers = snapPeers,
                            onlineIds = snapPeers.map { p -> p.deviceId }.toSet(),
                            listeningAddr = snapAddr,
                            deviceName = snapName ?: it.deviceName,
                        )
                    }
                    pushIdleNotification(_state.value)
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

    fun respondOffer(transferId: ULong, accept: Boolean, alwaysAutoAcceptDeviceId: String? = null) {
        _state.update { it.copy(offer = null) }
        TransferService.dismissOffer(appContext)
        val svc = service ?: run { toast("Starting…"); return }
        try {
            if (accept && !alwaysAutoAcceptDeviceId.isNullOrEmpty()) {
                runCatching { svc.setAutoAccept(alwaysAutoAcceptDeviceId, true) }
            }
            svc.respondOffer(transferId, accept)
        } catch (e: Exception) {
            toast("Failed to respond: ${e.message}")
        }
    }

    fun openDownloaded(context: Context, item: ActivityItem) {
        val uri = item.uri ?: return
        runCatching {
            val intent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, item.mime)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            context.startActivity(intent)
        }.onFailure {
            toast("No app available to open ${summarizeFiles(item.files)}")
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
        var finishedNotif: (() -> Unit)? = null
        var pausedNotif: (() -> Unit)? = null
        var offerToNotify: UiOffer? = null
        var shouldPushIdle = false
        _state.update { s ->
            when (event) {
                is FfiEvent.Peers -> {
                    shouldPushIdle = true
                    s.copy(
                        peers = event.peers,
                        onlineIds = event.peers.map { it.deviceId }.toSet(),
                    )
                }
                is FfiEvent.Trusted -> {
                    shouldPushIdle = true
                    s.copy(trusted = event.devices)
                }
                is FfiEvent.PairingQr -> {
                    shouldPushIdle = true
                    s.copy(qr = event.info)
                }
                is FfiEvent.Offer -> {
                    val offer = UiOffer(
                        event.transferId, event.fromDeviceId, event.fromName,
                        event.entries, event.totalBytes, receivedAtMs = now,
                    )
                    offerToNotify = offer
                    s.copy(offer = offer)
                }
                is FfiEvent.TransferStarted -> {
                    val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                    val targetLabel =
                        s.trusted.firstOrNull { it.deviceId == event.target }?.name ?: event.target
                    val idx = s.transfers.indexOfFirst { it.id == event.transferId && it.incoming == incoming }
                    val row = if (idx >= 0) {
                        s.transfers[idx].copy(files = event.files, total = event.total)
                    } else {
                        UiTransfer(
                            id = event.transferId,
                            incoming = incoming,
                            target = targetLabel,
                            files = event.files,
                            total = event.total,
                            startedAtMs = now,
                        )
                    }
                    val list = if (idx >= 0) s.transfers.toMutableList().also { it[idx] = row }
                    else s.transfers + row
                    refreshTransferWakeLock(true)
                    s.copy(transfers = list.takeLast(8))
                }
                is FfiEvent.Paused -> {
                    val updatedList = s.transfers.map { t ->
                        if (t.id == event.transferId) {
                            val nextSamples = if (event.paused) emptyList() else listOf(now to t.bytes)
                            val copy = t.copy(paused = event.paused, samples = nextSamples)
                            pausedNotif = {
                                val pct = (copy.fraction * 100f).toInt()
                                val title = "${if (copy.incoming) "↓ Receiving from" else "↑ Sending to"} ${copy.target}"
                                val sub = "${fmtBytes(copy.bytes)} / ${fmtBytes(copy.total)}"
                                val detail = if (event.paused) "$pct% · Paused" else "$pct% · Resuming…"
                                TransferService.updateProgress(appContext, copy.id, event.paused, title, sub, detail, pct)
                            }
                            copy
                        } else {
                            t
                        }
                    }
                    s.copy(transfers = updatedList)
                }
                is FfiEvent.Progress -> {
                    val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                    val targetLabel =
                        s.trusted.firstOrNull { it.deviceId == event.target }?.name ?: event.target
                    val idx = s.transfers.indexOfFirst { it.id == event.transferId && it.incoming == incoming }
                    val row = if (idx >= 0) s.transfers[idx] else UiTransfer(
                        event.transferId, incoming, targetLabel, startedAtMs = now,
                    )
                    val samples = (row.samples + (now to event.bytes))
                        .filter { now - it.first <= 1500 }
                    val tempRow = row.copy(bytes = event.bytes, total = event.total, samples = samples)
                    val spd = tempRow.speedMbps(now).toFloat()
                    val spark = if (spd > 0f || row.sparkSamples.isEmpty()) {
                        (row.sparkSamples + spd).takeLast(40)
                    } else {
                        row.sparkSamples
                    }
                    val updated = tempRow.copy(sparkSamples = spark)
                    val list = if (idx >= 0) s.transfers.toMutableList().also { it[idx] = updated }
                    else s.transfers + updated
                    refreshTransferWakeLock(true)

                    // Throttle foreground notification updates to ~2 Hz.
                    if (now - lastNotifUpdateMs >= 500L) {
                        lastNotifUpdateMs = now
                        val pct = (updated.fraction * 100f).toInt()
                        val title = "${if (incoming) "↓ Receiving from" else "↑ Sending to"} $targetLabel"
                        val sub = "${fmtBytes(updated.bytes)} / ${fmtBytes(updated.total)}"
                        val detail = if (updated.paused) {
                            "$pct% · Paused"
                        } else {
                            val etaPart = updated.etaSecs(now)?.let {
                                if (it >= 1.0) String.format(java.util.Locale.US, " · %.0fs left", it) else " · Finishing…"
                            } ?: ""
                            String.format(java.util.Locale.US, "%d%% · %.1f MB/s%s", pct, spd, etaPart)
                        }
                        TransferService.updateProgress(appContext, updated.id, updated.paused, title, sub, detail, pct)
                    }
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
                    val finalFiles = if (event.files.isNotEmpty()) event.files else row.files
                    val cancelled = !event.ok && event.message.lowercase().contains("cancel")
                    val done = row.copy(
                        bytes = finalBytes,
                        files = finalFiles,
                        paused = false,
                        finished = Triple(event.ok, event.message, now),
                        avgMbps = avg,
                    )
                    val list = if (idx >= 0) s.transfers.toMutableList().also { it[idx] = done }
                    else s.transfers + done
                    val capped = list.takeLast(8)
                    val stillActive = capped.any { it.finished == null }
                    refreshTransferWakeLock(stillActive)
                    if (!stillActive) {
                        shouldPushIdle = true
                    }
                    val meta = if (event.ok && incoming) {
                        val m = lastCommittedMeta
                        lastCommittedMeta = null
                        m
                    } else null
                    val item = ActivityItem(
                        incoming = incoming,
                        target = targetLabel,
                        files = finalFiles,
                        size = finalBytes,
                        avgMbps = avg,
                        ok = event.ok,
                        cancelled = cancelled,
                        message = event.message,
                        uri = meta?.first,
                        mime = meta?.third ?: "*/*",
                    )
                    val summary = summarizeFiles(finalFiles)
                    if (event.ok && incoming) {
                        val avgStr = avg?.let { String.format(java.util.Locale.US, " · %.1f MB/s avg", it) } ?: ""
                        finishedNotif = {
                            TransferService.showFinishedNotification(
                                appContext,
                                ok = true,
                                title = "Received from $targetLabel",
                                content = "$summary · ${fmtBytes(finalBytes)}$avgStr",
                                openUri = item.uri,
                                mime = item.mime,
                            )
                        }
                    } else if (!event.ok && !cancelled) {
                        finishedNotif = {
                            TransferService.showFinishedNotification(
                                appContext,
                                ok = false,
                                title = "Transfer failed · $targetLabel",
                                content = "$summary · ${event.message.ifBlank { "Transfer interrupted" }}",
                            )
                        }
                    }
                    s.copy(
                        transfers = capped,
                        recentActivity = (listOf(item) + s.recentActivity).take(15),
                    )
                }
                is FfiEvent.Paired -> {
                    val trusted = s.trusted.filter { it.deviceId != event.device.deviceId } + event.device
                    shouldPushIdle = true
                    s.copy(
                        trusted = trusted,
                        toast = "${event.device.name} paired",
                        toastAt = now,
                    )
                }
                is FfiEvent.Error -> s.copy(toast = event.message, toastAt = now)
            }
        }
        offerToNotify?.let { TransferService.showOfferNotification(appContext, it) }
        pausedNotif?.invoke()
        finishedNotif?.invoke()
        if (shouldPushIdle) {
            pushIdleNotification(_state.value)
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
            runCatching { resolver.delete(uri, null, null) }
            openUris.remove(fileId)
            throw e
        }
        openUris[fileId] = Triple(uri, filename, mime)
        return fd
    }

    override fun commit(fileId: ULong) {
        val meta = openUris[fileId]
            ?: throw FfiException.Msg("unknown fileId $fileId")
        val values = ContentValues().apply {
            put(MediaStore.Downloads.IS_PENDING, 0)
        }
        val updated = appContext.contentResolver.update(meta.first, values, null, null)
        if (updated <= 0) {
            throw FfiException.Msg("MediaStore commit failed for $fileId")
        }
        lastCommittedMeta = meta
        openUris.remove(fileId)
    }

    override fun abort(fileId: ULong) {
        val meta = openUris.remove(fileId) ?: return
        appContext.contentResolver.delete(meta.first, null, null)
    }
}

fun Context.toast(msg: String) {
    Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
}
