package com.aerodrop.app

import android.Manifest
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.MediaScannerConnection
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.util.Log
import android.webkit.MimeTypeMap
import android.widget.Toast
import androidx.core.app.Person
import androidx.core.content.ContextCompat
import androidx.core.content.pm.ShortcutInfoCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.core.graphics.drawable.IconCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.flow.updateAndGet
import kotlinx.coroutines.launch
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import uniffi.aerodrop_ffi.FfiEntry
import uniffi.aerodrop_ffi.FfiEvent
import uniffi.aerodrop_ffi.FfiEventListener
import uniffi.aerodrop_ffi.FfiException
import uniffi.aerodrop_ffi.FfiNetInterface
import uniffi.aerodrop_ffi.FfiPairingQr
import uniffi.aerodrop_ffi.FfiPeerInfo
import uniffi.aerodrop_ffi.FfiReceiveMode
import uniffi.aerodrop_ffi.FfiReceiveTarget
import uniffi.aerodrop_ffi.FfiSendItem
import uniffi.aerodrop_ffi.FfiService
import uniffi.aerodrop_ffi.FfiServiceConfig
import uniffi.aerodrop_ffi.FfiTrustedInfo
import uniffi.aerodrop_ffi.FfiWebDropInfo
import uniffi.aerodrop_ffi.FfiWebDropOptions
import java.io.File
import java.util.concurrent.ConcurrentHashMap

fun summarizeFiles(files: List<String>): String = when (files.size) {
    0 -> "Transfer"
    1 -> files[0]
    2 -> "${files[0]}, ${files[1]}"
    else -> "${files[0]}, ${files[1]} +${files.size - 2} more"
}

fun FfiReceiveMode.label(): String = when (this) {
    FfiReceiveMode.EVERYONE -> "Everyone"
    FfiReceiveMode.EVERYONE_TEN_MIN -> "10 min"
    FfiReceiveMode.PAIRED_ONLY -> "Paired only"
}

fun FfiReceiveMode.next(): FfiReceiveMode = when (this) {
    FfiReceiveMode.EVERYONE -> FfiReceiveMode.EVERYONE_TEN_MIN
    FfiReceiveMode.EVERYONE_TEN_MIN -> FfiReceiveMode.PAIRED_ONLY
    FfiReceiveMode.PAIRED_ONLY -> FfiReceiveMode.EVERYONE
}

fun FfiReceiveMode.persisted(): FfiReceiveMode = when (this) {
    FfiReceiveMode.EVERYONE_TEN_MIN -> FfiReceiveMode.PAIRED_ONLY
    else -> this
}

data class UiTransfer(
    val id: ULong,
    val incoming: Boolean,
    val target: String,
    val files: List<String> = emptyList(),
    val bytes: ULong = 0uL,
    val total: ULong = 0uL,
    val verificationCode: String? = null,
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
    val isText: Boolean = false,
    val textContent: String? = null,
    val timestampMs: Long = System.currentTimeMillis(),
)

data class UiTextOffer(
    val transferId: ULong,
    val fromDeviceId: String,
    val fromName: String,
    val preview: String,
    val byteLen: ULong,
    val isPaired: Boolean = true,
    val verificationCode: String? = null,
    val receivedAtMs: Long = System.currentTimeMillis(),
)

data class UiOffer(
    val transferId: ULong,
    val fromDeviceId: String,
    val fromName: String,
    val entries: List<FfiEntry>,
    val totalBytes: ULong,
    val isPaired: Boolean = true,
    val verificationCode: String? = null,
    val receivedAtMs: Long = System.currentTimeMillis(),
)

sealed class UpdateUiState {
    data object Idle : UpdateUiState()
    data object Checking : UpdateUiState()
    data class UpToDate(val latestVersion: String) : UpdateUiState()
    data class Available(val info: ReleaseUpdateInfo) : UpdateUiState()
    data class Downloading(
        val info: ReleaseUpdateInfo,
        val downloadedBytes: Long,
        val totalBytes: Long,
    ) : UpdateUiState()
    data class ReadyToInstall(val info: ReleaseUpdateInfo, val apkPath: String) : UpdateUiState()
    data class Error(val message: String, val releaseUrl: String) : UpdateUiState()
}

data class UiState(
    val trusted: List<FfiTrustedInfo> = emptyList(),
    val peers: List<FfiPeerInfo> = emptyList(),
    val onlineIds: Set<String> = emptySet(),
    val transfers: List<UiTransfer> = emptyList(),
    val recentActivity: List<ActivityItem> = emptyList(),
    val offer: UiOffer? = null,
    val pendingOffers: List<UiOffer> = emptyList(),
    val textOffer: UiTextOffer? = null,
    val qr: FfiPairingQr? = null,
    val webDrop: FfiWebDropInfo? = null,
    val toast: String? = null,
    val toastAt: Long = 0L,
    val themeMode: ThemeMode = ThemeMode.SYSTEM,
    val listeningAddr: String? = null,
    val deviceName: String = Build.MODEL ?: "Android phone",
    val refreshingPeers: Boolean = false,
    val autoCheckUpdates: Boolean = true,
    val organizeMode: OrganizeMode = OrganizeMode.FLAT,
    val receiveMode: FfiReceiveMode = FfiReceiveMode.EVERYONE,
    val receiveModeExpiresAtSecs: Long? = null,
    val dnd: Boolean = false,
    val advertiseIp: String? = null,
    val netInterfaces: List<FfiNetInterface> = emptyList(),
    val updateState: UpdateUiState = UpdateUiState.Idle,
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
        require(part.toByteArray(Charsets.UTF_8).size <= 255) { "component too long: $part" }
        val base = part.substringBefore('.').trimEnd(' ').uppercase()
        require(base !in WINDOWS_RESERVED) { "reserved name: $part" }
    }
    return parts
}

private fun bumpLegacyFile(file: File): File {
    val parent = file.parentFile
    val name = file.name
    val dot = name.lastIndexOf('.')
    val stem = if (dot > 0) name.substring(0, dot) else name
    val ext = if (dot > 0) name.substring(dot) else ""
    if (stem.endsWith(')')) {
        val open = stem.lastIndexOf(" (")
        if (open >= 0) {
            val num = stem.substring(open + 2, stem.length - 1).toLongOrNull()
            if (num != null) {
                return File(parent, "${stem.substring(0, open)} (${num + 1})$ext")
            }
        }
    }
    return File(parent, "$stem (1)$ext")
}

internal fun uniqueLegacyFile(
    destRoot: File,
    parts: List<String>,
    reserved: Set<File> = emptySet(),
): File {
    var candidate = destRoot
    for (part in parts) {
        candidate = File(candidate, part)
    }
    while (true) {
        val partFile = File(candidate.parentFile, "${candidate.name}.aerodrop-part")
        if (!candidate.exists() && !partFile.exists() && !reserved.contains(candidate)) {
            return candidate
        }
        candidate = bumpLegacyFile(candidate)
    }
}

private data class LegacyOpenEntry(
    val partFile: File,
    val finalFile: File,
    val filename: String,
    val mime: String,
)

class AerodropController(private val appContext: Context) : FfiEventListener, FfiReceiveTarget {
    private val prefs = appContext.getSharedPreferences("aerodrop_prefs", Context.MODE_PRIVATE)
    private val historyFile = File(appContext.filesDir, "history.json")
    private val currentIncomingPeerName = AtomicReference<String?>(null)
    private val updateScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val autoCheckStarted = AtomicBoolean(false)
    private val _state = MutableStateFlow(
        UiState(
            themeMode = loadThemeMode(),
            autoCheckUpdates = prefs.getBoolean("auto_check_updates", true),
            organizeMode = loadOrganizeMode(),
            receiveMode = loadReceiveMode(),
            advertiseIp = prefs.getString("advertise_ip", null)?.takeIf { it.isNotBlank() },
            recentActivity = loadPersistedHistory(),
        ),
    )
    val state: StateFlow<UiState> = _state.asStateFlow()

    @Volatile
    private var service: FfiService? = null

    @Volatile
    private var startRequested = false
    private val startLock = Any()
    private val openUris = ConcurrentHashMap<ULong, Triple<Uri, String, String>>()
    private val openLegacyFiles = ConcurrentHashMap<ULong, LegacyOpenEntry>()
    private val legacyOpenLock = Any()
    private val lastCommittedMeta = AtomicReference<Triple<Uri, String, String>?>(null)
    private val mainHandler = android.os.Handler(android.os.Looper.getMainLooper())
    private var lastNotifUpdateMs = 0L
    private var lastShortcutSignature: String = ""

    private val lockSync = Any()
    private var multicastLock: WifiManager.MulticastLock? = null
    private var transferWifiLock: WifiManager.WifiLock? = null
    private var lastWakeAcquireMs = 0L

    // Held only while a transfer is active (reference-counted off, timed acquire).
    private val transferWakeLock: PowerManager.WakeLock by lazy {
        (appContext.getSystemService(Context.POWER_SERVICE) as PowerManager)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "aerodrop:transfer")
            .also { it.setReferenceCounted(false) }
    }

    @Volatile
    private var wakeLockHeld = false

    private fun acquireMulticastLock() {
        synchronized(lockSync) {
            if (multicastLock?.isHeld == true) return
            runCatching {
                val wifi = appContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
                val lock = multicastLock ?: wifi.createMulticastLock("aerodrop-mdns").also {
                    it.setReferenceCounted(false)
                    multicastLock = it
                }
                lock.acquire()
            }.onFailure { e -> Log.w("aerodrop", "MulticastLock acquire failed", e) }
        }
    }

    private fun releaseMulticastLock() {
        synchronized(lockSync) {
            runCatching {
                if (multicastLock?.isHeld == true) {
                    multicastLock?.release()
                }
            }
        }
    }

    private fun loadThemeMode(): ThemeMode {
        val raw = prefs.getString("theme_mode", ThemeMode.SYSTEM.name)
        return runCatching { ThemeMode.valueOf(raw ?: ThemeMode.SYSTEM.name) }
            .getOrDefault(ThemeMode.SYSTEM)
    }

    private fun loadOrganizeMode(): OrganizeMode {
        val raw = prefs.getString("organize_mode", OrganizeMode.FLAT.name)
        return runCatching { OrganizeMode.valueOf(raw ?: OrganizeMode.FLAT.name) }
            .getOrDefault(OrganizeMode.FLAT)
    }

    private fun loadReceiveMode(): FfiReceiveMode {
        val raw = prefs.getString("receive_mode", FfiReceiveMode.EVERYONE.name)
        val parsed = runCatching { FfiReceiveMode.valueOf(raw ?: FfiReceiveMode.EVERYONE.name) }
            .getOrDefault(FfiReceiveMode.EVERYONE)
        return parsed.persisted()
    }

    private fun loadPersistedHistory(): List<ActivityItem> =
        HistoryStore.load(historyFile).map { s ->
            ActivityItem(
                incoming = s.incoming,
                target = s.target,
                files = s.files,
                size = s.size.coerceAtLeast(0L).toULong(),
                avgMbps = s.avgMbps,
                ok = s.ok,
                cancelled = s.cancelled,
                message = s.message,
                isText = s.isText,
                textContent = s.textContent,
                timestampMs = s.timestampMs,
            )
        }

    private fun persistHistoryAsync(items: List<ActivityItem>) {
        val snapshot = items.take(HistoryStore.MAX_ITEMS).map { a ->
            StoredHistoryItem(
                incoming = a.incoming,
                isText = a.isText,
                target = a.target,
                files = a.files,
                textContent = a.textContent,
                size = a.size.toLong(),
                avgMbps = a.avgMbps,
                ok = a.ok,
                cancelled = a.cancelled,
                message = a.message,
                timestampMs = a.timestampMs,
            )
        }
        updateScope.launch {
            HistoryStore.save(historyFile, snapshot)
        }
    }

    fun cycleOrganizeMode() {
        val next = _state.value.organizeMode.next()
        prefs.edit().putString("organize_mode", next.name).apply()
        _state.update { it.copy(organizeMode = next) }
    }

    fun cycleReceiveMode() {
        val next = _state.value.receiveMode.next()
        prefs.edit().putString("receive_mode", next.persisted().name).apply()
        _state.update { it.copy(receiveMode = next) }
        service?.let { svc ->
            runCatching { svc.setReceiveMode(next) }
        }
        AerodropTileService.requestUpdate(appContext)
        val msg = when (next) {
            FfiReceiveMode.EVERYONE -> "Visibility: Everyone (asks before accepting)"
            FfiReceiveMode.EVERYONE_TEN_MIN -> "Visibility: Everyone for 10 min (then Paired only)"
            FfiReceiveMode.PAIRED_ONLY -> "Visibility: Paired only"
        }
        toast(msg)
    }

    fun toggleDnd() {
        val next = !_state.value.dnd
        _state.update { it.copy(dnd = next) }
        service?.let { svc ->
            runCatching { svc.setDnd(next) }
        }
        toast(if (next) "Do Not Disturb enabled" else "Do Not Disturb disabled")
    }

    fun setPeerAutoCopyText(deviceId: String, enabled: Boolean) {
        val svc = service ?: run { toast("Starting…"); return }
        runCatching { svc.setPeerAutoCopyText(deviceId, enabled) }
            .onFailure { toast("Failed: ${it.message}") }
    }

    private fun syncDirectShareShortcuts(trusted: List<FfiTrustedInfo>, onlineIds: Set<String>) {
        val ranked = trusted
            .sortedByDescending { onlineIds.contains(it.deviceId) }
            .take(4)
        val sig = ranked.joinToString("|") { "${it.deviceId}:${it.name}:${onlineIds.contains(it.deviceId)}" }
        if (sig == lastShortcutSignature) return
        lastShortcutSignature = sig
        runCatching {
            val existingIds = ShortcutManagerCompat.getDynamicShortcuts(appContext).map { it.id }
            val desiredIds = ranked.map { "device_${it.deviceId}" }.toSet()
            val toRemove = existingIds.filter { it.startsWith("device_") && it !in desiredIds }
            if (toRemove.isNotEmpty()) {
                ShortcutManagerCompat.removeDynamicShortcuts(appContext, toRemove)
            }
            val icon = IconCompat.createWithResource(appContext, R.mipmap.ic_launcher)
            val shortcuts = ranked.map { dev ->
                val person = Person.Builder()
                    .setName(dev.name)
                    .setKey(dev.deviceId)
                    .setIcon(icon)
                    .build()
                val intent = Intent(appContext, ShareActivity::class.java).apply {
                    action = Intent.ACTION_SEND
                    type = "*/*"
                    putExtra(ShortcutManagerCompat.EXTRA_SHORTCUT_ID, "device_${dev.deviceId}")
                }
                ShortcutInfoCompat.Builder(appContext, "device_${dev.deviceId}")
                    .setShortLabel(dev.name.take(24))
                    .setLongLabel(dev.name)
                    .setIcon(icon)
                    .setCategories(setOf("com.aerodrop.app.category.SHARE_TARGET"))
                    .setPerson(person)
                    .setLongLived(true)
                    .setIntent(intent)
                    .build()
            }
            if (shortcuts.isNotEmpty()) {
                ShortcutManagerCompat.setDynamicShortcuts(appContext, shortcuts)
            }
        }
    }

    fun setPeerManualAddr(deviceId: String, addr: String?): String? {
        val svc = service ?: return "Service is still starting"
        val cleaned = addr?.trim()?.takeIf { it.isNotEmpty() }
        return try {
            svc.setPeerManualAddr(deviceId, cleaned)
            toast(if (cleaned != null) "Manual IP saved" else "Manual IP cleared")
            null
        } catch (e: FfiException.Msg) {
            e.msg
        } catch (e: Exception) {
            e.message ?: "Failed to save manual IP"
        }
    }

    fun refreshNetworkInterfaces() {
        val svc = service ?: return
        val ifaces = runCatching { svc.listNetworkInterfaces() }.getOrDefault(emptyList())
        _state.update { it.copy(netInterfaces = ifaces) }
    }

    fun cycleAdvertiseIp() {
        val svc = service ?: run { toast("Starting…"); return }
        val ifaces = runCatching { svc.listNetworkInterfaces() }
            .getOrElse { _state.value.netInterfaces }
        val options: List<String?> = listOf<String?>(null) + ifaces.map { it.ip }
        val cur = _state.value.advertiseIp
        val curIdx = options.indexOfFirst { it == cur }.let { if (it < 0) 0 else it }
        val next = options[(curIdx + 1) % options.size]
        try {
            val qr = svc.setAdvertiseIp(next)
            val editor = prefs.edit()
            if (next == null) {
                editor.remove("advertise_ip")
            } else {
                editor.putString("advertise_ip", next)
            }
            editor.apply()
            _state.update { it.copy(advertiseIp = next, netInterfaces = ifaces, qr = qr) }
            val label = next?.let { ip ->
                val iface = ifaces.firstOrNull { it.ip == ip }
                when {
                    iface != null && iface.isVpn -> "$ip (VPN)"
                    iface != null -> "$ip (${iface.name})"
                    else -> ip
                }
            } ?: "Auto (LAN)"
            toast("QR / VPN interface: $label")
        } catch (e: FfiException.Msg) {
            toast("Failed to switch interface: ${e.msg}")
        } catch (e: Exception) {
            toast("Failed to switch interface: ${e.message}")
        }
    }

    fun clearHistory() {
        _state.update { it.copy(recentActivity = emptyList()) }
        persistHistoryAsync(emptyList())
    }

    fun cycleTheme() {
        val next = _state.value.themeMode.next()
        prefs.edit().putString("theme_mode", next.name).apply()
        _state.update { it.copy(themeMode = next) }
    }

    fun hasActiveTransfers(): Boolean = _state.value.transfers.any { it.finished == null }

    fun setAutoCheckUpdates(enabled: Boolean) {
        prefs.edit().putBoolean("auto_check_updates", enabled).apply()
        _state.update { it.copy(autoCheckUpdates = enabled) }
    }

    fun maybeAutoCheckForUpdates(currentVersion: String) {
        if (!autoCheckStarted.compareAndSet(false, true)) return
        updateScope.launch {
            runCatching { AppUpdater.cleanupOldApks(appContext.cacheDir, currentVersion) }
            if (!_state.value.autoCheckUpdates) return@launch
            val lastCheck = prefs.getLong("last_update_check_ms", 0L)
            val now = System.currentTimeMillis()
            if (now - lastCheck < AppUpdater.AUTO_CHECK_INTERVAL_MS) return@launch
            delay(2_000L)
            runCatching { AppUpdater.checkForUpdate(currentVersion) }.onSuccess { res ->
                prefs.edit().putLong("last_update_check_ms", System.currentTimeMillis()).apply()
                if (res is UpdateCheckResult.Available) {
                    _state.update {
                        if (it.updateState is UpdateUiState.Idle) {
                            it.copy(updateState = UpdateUiState.Available(res.info))
                        } else {
                            it
                        }
                    }
                }
            }
        }
    }

    fun checkForUpdatesManual(currentVersion: String) {
        val cur = _state.value.updateState
        if (cur is UpdateUiState.Checking || cur is UpdateUiState.Downloading) return
        _state.update { it.copy(updateState = UpdateUiState.Checking) }
        updateScope.launch {
            try {
                when (val res = AppUpdater.checkForUpdate(currentVersion)) {
                    is UpdateCheckResult.Available -> {
                        prefs.edit().putLong("last_update_check_ms", System.currentTimeMillis()).apply()
                        _state.update { it.copy(updateState = UpdateUiState.Available(res.info)) }
                    }
                    is UpdateCheckResult.UpToDate -> {
                        prefs.edit().putLong("last_update_check_ms", System.currentTimeMillis()).apply()
                        _state.update { it.copy(updateState = UpdateUiState.UpToDate(res.latestLabel)) }
                    }
                }
            } catch (e: Exception) {
                _state.update {
                    it.copy(
                        updateState = UpdateUiState.Error(
                            message = e.message ?: "Update check failed",
                            releaseUrl = AppUpdater.RELEASES_PAGE_URL,
                        ),
                    )
                }
            }
        }
    }

    fun downloadUpdate(info: ReleaseUpdateInfo, currentVersion: String) {
        if (hasActiveTransfers()) {
            toast("Wait for active transfers to finish before updating")
            return
        }
        if (_state.value.updateState is UpdateUiState.Downloading) return
        _state.update {
            it.copy(updateState = UpdateUiState.Downloading(info, 0L, info.assetSize))
        }
        updateScope.launch {
            try {
                val apkFile = AppUpdater.downloadAndVerifyApk(
                    cacheDir = appContext.cacheDir,
                    info = info,
                    currentVersion = currentVersion,
                ) { downloaded, total ->
                    _state.update {
                        if (it.updateState is UpdateUiState.Downloading) {
                            it.copy(
                                updateState = UpdateUiState.Downloading(
                                    info = info,
                                    downloadedBytes = downloaded,
                                    totalBytes = if (total > 0L) total else info.assetSize,
                                ),
                            )
                        } else {
                            it
                        }
                    }
                }
                _state.update {
                    it.copy(updateState = UpdateUiState.ReadyToInstall(info, apkFile.absolutePath))
                }
            } catch (e: Exception) {
                _state.update {
                    it.copy(
                        updateState = UpdateUiState.Error(
                            message = e.message ?: "Download failed",
                            releaseUrl = info.releaseUrl,
                        ),
                    )
                }
            }
        }
    }

    fun refreshTransferWakeLock(active: Boolean) {
        synchronized(lockSync) {
            try {
                val now = System.currentTimeMillis()
                if (active) {
                    if (!wakeLockHeld || !transferWakeLock.isHeld || now - lastWakeAcquireMs > 20 * 60 * 1000L) {
                        transferWakeLock.acquire(30 * 60 * 1000L)
                        lastWakeAcquireMs = now
                        wakeLockHeld = true
                    }
                    if (transferWifiLock?.isHeld != true) {
                        val wifi = appContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
                        @Suppress("DEPRECATION")
                        val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                            WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                        } else {
                            WifiManager.WIFI_MODE_FULL_HIGH_PERF
                        }
                        val lock = transferWifiLock ?: wifi.createWifiLock(mode, "aerodrop-transfer").also {
                            it.setReferenceCounted(false)
                            transferWifiLock = it
                        }
                        lock.acquire()
                    }
                } else {
                    if (wakeLockHeld || transferWakeLock.isHeld) {
                        transferWakeLock.release()
                        wakeLockHeld = false
                        lastWakeAcquireMs = 0L
                    }
                    if (transferWifiLock?.isHeld == true) {
                        transferWifiLock?.release()
                    }
                }
            } catch (_: Exception) {
            }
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
            pushIdleNotification(_state.value)
        }
    }

    fun refreshPairingQr() {
        val svc = service ?: return
        runCatching { svc.pairingQr() }.onSuccess { qr ->
            _state.update { it.copy(qr = qr) }
            pushIdleNotification(_state.value)
        }
    }

    fun refreshDevices() {
        val svc = service ?: run { toast("Starting…"); return }
        if (_state.value.refreshingPeers) return
        _state.update { it.copy(refreshingPeers = true) }
        runCatching { svc.refreshPeers() }.onFailure {
            _state.update { s -> s.copy(refreshingPeers = false) }
            toast("Refresh failed: ${it.message}")
        }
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
        val ip = (s.qr?.addr ?: s.listeningAddr)
            ?.substringBeforeLast(':')
            ?.takeIf { it != "0.0.0.0" && it != "127.0.0.1" }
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
            acquireMulticastLock()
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
                    synchronized(startLock) {
                        if (!startRequested) {
                            runCatching { svc.shutdown() }
                            releaseMulticastLock()
                            return@Thread
                        }
                        service = svc
                    }
                    val snapTrusted =
                        runCatching { svc.trusted() }.getOrDefault(emptyList<FfiTrustedInfo>())
                    val snapPeers =
                        runCatching { svc.peers() }.getOrDefault(emptyList<FfiPeerInfo>())
                    val savedAdvertiseIp = _state.value.advertiseIp
                    if (!savedAdvertiseIp.isNullOrBlank()) {
                        runCatching { svc.setAdvertiseIp(savedAdvertiseIp) }
                    }
                    runCatching { svc.setReceiveMode(_state.value.receiveMode.persisted()) }
                    val snapReceiveMode = runCatching { svc.receiveMode() }.getOrDefault(_state.value.receiveMode)
                    val snapIfaces =
                        runCatching { svc.listNetworkInterfaces() }.getOrDefault(emptyList())
                    val snapQr = runCatching { svc.pairingQr() }.getOrNull()
                    val snapAddr = runCatching { svc.localAddr() }.getOrNull()
                    val snapName = runCatching { svc.deviceName() }.getOrNull()
                    _state.update {
                        it.copy(
                            qr = snapQr,
                            netInterfaces = snapIfaces,
                            trusted = snapTrusted,
                            peers = snapPeers,
                            onlineIds = snapPeers.map { p -> p.deviceId }.toSet(),
                            receiveMode = snapReceiveMode,
                            listeningAddr = snapAddr,
                            deviceName = snapName ?: it.deviceName,
                        )
                    }
                    pushIdleNotification(_state.value)
                    syncDirectShareShortcuts(_state.value.trusted, _state.value.onlineIds)
                    AerodropTileService.requestUpdate(appContext)
                } catch (e: Exception) {
                    releaseMulticastLock()
                    synchronized(startLock) { startRequested = false }
                    toast("Failed to start aerodrop service: ${e.message}")
                }
            }.start()
        }
    }

    fun stopService() {
        val svc = synchronized(startLock) {
            val existing = service
            service = null
            startRequested = false
            existing
        }
        refreshTransferWakeLock(false)
        releaseMulticastLock()
        _state.update {
            it.copy(
                listeningAddr = null,
                peers = emptyList(),
                onlineIds = emptySet(),
                offer = null,
                webDrop = null,
                refreshingPeers = false,
            )
        }
        AerodropTileService.requestUpdate(appContext)
        if (svc != null) {
            Thread {
                runCatching { svc.shutdown() }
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

    private fun promoteNextOffer(s: UiState, nowMs: Long = System.currentTimeMillis()): UiState {
        val live = s.pendingOffers.filter { nowMs - it.receivedAtMs < 60_000L }
        return s.copy(
            offer = live.firstOrNull(),
            pendingOffers = live.drop(1),
        )
    }

    fun respondOffer(
        transferId: ULong,
        accept: Boolean,
        alwaysAutoAcceptDeviceId: String? = null,
        trustPeer: Boolean = false,
    ) {
        val prevActiveOfferId = _state.value.offer?.transferId
        val after = _state.updateAndGet { s ->
            val base = s.copy(
                textOffer = if (s.textOffer?.transferId == transferId) null else s.textOffer,
            )
            if (base.offer?.transferId == transferId) {
                promoteNextOffer(base)
            } else {
                base.copy(pendingOffers = base.pendingOffers.filterNot { it.transferId == transferId })
            }
        }
        val nextOffer = after.offer
        if (nextOffer != null && nextOffer.transferId != prevActiveOfferId) {
            TransferService.showOfferNotification(appContext, nextOffer)
        } else if (nextOffer == null && after.textOffer == null) {
            TransferService.dismissOffer(appContext)
        }
        val svc = service ?: run { toast("Starting…"); return }
        try {
            if (accept && trustPeer) {
                svc.respondOfferWithTrust(transferId, true, true)
            } else {
                if (accept && !alwaysAutoAcceptDeviceId.isNullOrEmpty()) {
                    runCatching { svc.setAutoAccept(alwaysAutoAcceptDeviceId, true) }
                }
                svc.respondOffer(transferId, accept)
            }
        } catch (e: Exception) {
            toast("Failed to respond: ${e.message}")
        }
    }

    fun dismissExpiredOffer(transferId: ULong) {
        val prevActiveOfferId = _state.value.offer?.transferId
        val after = _state.updateAndGet { s ->
            if (s.offer?.transferId == transferId) {
                promoteNextOffer(s)
            } else {
                s.copy(pendingOffers = s.pendingOffers.filterNot { it.transferId == transferId })
            }
        }
        val nextOffer = after.offer
        if (nextOffer != null && nextOffer.transferId != prevActiveOfferId) {
            TransferService.showOfferNotification(appContext, nextOffer)
        } else if (nextOffer == null && after.textOffer == null) {
            TransferService.dismissOffer(appContext)
        }
    }

    fun dismissExpiredTextOffer(transferId: ULong) {
        _state.update { s ->
            if (s.textOffer?.transferId == transferId) s.copy(textOffer = null) else s
        }
        TransferService.dismissOffer(appContext)
    }

    fun sendTextAsync(deviceId: String, text: String, onDone: ((Boolean) -> Unit)? = null) {
        val svc = service ?: run {
            toast("Starting…")
            onDone?.invoke(false)
            return
        }
        updateScope.launch {
            val ok = try {
                svc.sendText(deviceId, text)
                true
            } catch (e: Exception) {
                toast("Send text failed: ${e.message}")
                false
            }
            onDone?.let { cb -> mainHandler.post { cb(ok) } }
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

    fun sendUrisAsync(deviceId: String, uris: List<Uri>, onResult: ((Boolean) -> Unit)? = null) {
        Thread {
            val ok = sendUris(deviceId, uris)
            if (onResult != null) {
                mainHandler.post { onResult(ok) }
            }
        }.start()
    }

    private fun sanitizeSendDisplayName(raw: String): String {
        val leaf = raw.substringAfterLast('/').substringAfterLast('\\')
        val cleaned = leaf
            .map { ch -> if (ch.code < 32 || ch.code == 127 || ch in "<>:\"|?*") '_' else ch }
            .joinToString("")
            .trimEnd('.', ' ')
        return cleaned.ifBlank { "file" }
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
                val displayName = sanitizeSendDisplayName(name ?: uri.lastPathSegment ?: "file")
                val pfd = resolver.openFileDescriptor(uri, "r")
                    ?: throw IllegalArgumentException("cannot open $displayName")
                // vivo/Android 17 returns bogus pfd.statSize for MediaStore downloads URIs; SIZE column is authoritative.
                val statSize = pfd.statSize
                val size = when {
                    querySize != null && querySize >= 0L -> querySize
                    statSize >= 0L -> statSize
                    else -> {
                        pfd.close()
                        throw IllegalArgumentException("unavailable file size: $displayName")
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

    fun startWebDropAsync(
        uris: List<Uri> = emptyList(),
        allowUpload: Boolean = true,
        allowPreview: Boolean = false,
        oneTime: Boolean = false,
        pin: String? = null,
        idleTimeoutSecs: Long = 900L,
    ) {
        val svc = service ?: run { toast("Starting…"); return }
        updateScope.launch {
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
                    val displayName = sanitizeSendDisplayName(name ?: uri.lastPathSegment ?: "file")
                    val pfd = resolver.openFileDescriptor(uri, "r")
                        ?: throw IllegalArgumentException("cannot open $displayName")
                    val statSize = pfd.statSize
                    val size = when {
                        querySize != null && querySize >= 0L -> querySize
                        statSize >= 0L -> statSize
                        else -> {
                            pfd.close()
                            throw IllegalArgumentException("unavailable file size: $displayName")
                        }
                    }
                    val fd = pfd.detachFd()
                    detached.add(fd)
                    items.add(FfiSendItem(name = displayName, size = size.toULong(), fd = fd))
                }
                if (allowUpload && !hasActiveTransfers()) {
                    currentIncomingPeerName.set("Web Guest")
                }
                handedOff = true
                val info = svc.startWebDropWithOptions(
                    items,
                    FfiWebDropOptions(
                        allowUpload = allowUpload,
                        allowPreview = allowPreview,
                        oneTime = oneTime,
                        pin = pin,
                        idleTimeoutSecs = idleTimeoutSecs.coerceAtLeast(0L).toULong(),
                    ),
                )
                _state.update { it.copy(webDrop = info) }
            } catch (e: FfiException.Msg) {
                if (!handedOff) {
                    detached.forEach { fd ->
                        runCatching { ParcelFileDescriptor.adoptFd(fd).close() }
                    }
                }
                toast("Web Drop failed: ${e.msg}")
            } catch (e: Exception) {
                if (!handedOff) {
                    detached.forEach { fd ->
                        runCatching { ParcelFileDescriptor.adoptFd(fd).close() }
                    }
                }
                toast("Web Drop failed: ${e.message}")
            }
        }
    }

    fun webDropPushTextAsync(text: String, onDone: ((Boolean) -> Unit)? = null) {
        val svc = service ?: run { onDone?.invoke(false); return }
        updateScope.launch {
            val ok = try {
                svc.webDropPushText(text)
                toast("Sent note to Web Drop guests")
                true
            } catch (e: FfiException.Msg) {
                toast("Failed: ${e.msg}")
                false
            } catch (e: Exception) {
                toast("Failed: ${e.message}")
                false
            }
            onDone?.let { cb -> mainHandler.post { cb(ok) } }
        }
    }

    fun stopWebDrop() {
        val svc = service ?: return
        runCatching { svc.stopWebDrop() }
        _state.update { it.copy(webDrop = null) }
    }

    private fun toast(msg: String) {
        _state.update { it.copy(toast = msg, toastAt = System.currentTimeMillis()) }
    }

    fun showToast(msg: String) = toast(msg)

    // ---- FfiEventListener ----
    override fun onEvent(event: FfiEvent) {
        val now = System.currentTimeMillis()
        val committedMeta = if (
            event is FfiEvent.Finished &&
            event.ok &&
            event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
        ) {
            lastCommittedMeta.getAndSet(null)
        } else {
            null
        }
        val after = _state.updateAndGet { s ->
            when (event) {
                is FfiEvent.Peers -> s.copy(
                    peers = event.peers,
                    onlineIds = event.peers.map { it.deviceId }.toSet(),
                )
                is FfiEvent.PeersRefreshed -> {
                    if (s.refreshingPeers) {
                        val onlineCount = s.trusted.count { s.onlineIds.contains(it.deviceId) }
                        val trustedIds = s.trusted.map { it.deviceId }.toSet()
                        val nearbyCount = s.peers.count { !trustedIds.contains(it.deviceId) }
                        val msg = when {
                            s.trusted.isNotEmpty() && nearbyCount > 0 ->
                                "$onlineCount of ${s.trusted.size} paired online, $nearbyCount nearby"
                            s.trusted.isNotEmpty() ->
                                "$onlineCount of ${s.trusted.size} paired online"
                            nearbyCount > 0 ->
                                "$nearbyCount nearby on Wi-Fi"
                            else -> "Devices refreshed"
                        }
                        s.copy(refreshingPeers = false, toast = msg, toastAt = now)
                    } else {
                        s.copy(refreshingPeers = false)
                    }
                }
                is FfiEvent.Trusted -> s.copy(trusted = event.devices)
                is FfiEvent.PairingQr -> s.copy(qr = event.info)
                is FfiEvent.ReceiveModeChanged -> s.copy(
                    receiveMode = event.mode,
                    receiveModeExpiresAtSecs = event.expiresAtSecs?.toLong(),
                )
                is FfiEvent.DndChanged -> s.copy(dnd = event.enabled)
                is FfiEvent.Offer -> {
                    val incomingOffer = UiOffer(
                        event.transferId, event.fromDeviceId, event.fromName,
                        event.entries, event.totalBytes,
                        isPaired = event.isPaired,
                        verificationCode = event.verificationCode,
                        receivedAtMs = now,
                    )
                    if (s.offer == null) {
                        s.copy(offer = incomingOffer)
                    } else {
                        val live = s.pendingOffers.filter { now - it.receivedAtMs < 60_000L }
                        s.copy(pendingOffers = live + incomingOffer)
                    }
                }
                is FfiEvent.TransferStarted -> {
                    val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                    val targetLabel =
                        s.trusted.firstOrNull { it.deviceId == event.target }?.name
                            ?: s.peers.firstOrNull { it.deviceId == event.target }?.name
                            ?: event.target
                    val idx = s.transfers.indexOfFirst { it.id == event.transferId && it.incoming == incoming }
                    val row = if (idx >= 0) {
                        s.transfers[idx].copy(
                            files = event.files,
                            total = event.total,
                            verificationCode = event.verificationCode,
                        )
                    } else {
                        UiTransfer(
                            id = event.transferId,
                            incoming = incoming,
                            target = targetLabel,
                            files = event.files,
                            total = event.total,
                            verificationCode = event.verificationCode,
                            startedAtMs = now,
                        )
                    }
                    val list = if (idx >= 0) s.transfers.toMutableList().also { it[idx] = row }
                    else s.transfers + row
                    s.copy(transfers = list.takeLast(8))
                }
                is FfiEvent.Progress -> {
                    val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                    val targetLabel =
                        s.trusted.firstOrNull { it.deviceId == event.target }?.name
                            ?: s.peers.firstOrNull { it.deviceId == event.target }?.name
                            ?: event.target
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
                    s.copy(transfers = list.takeLast(8))
                }
                is FfiEvent.Finished -> {
                    val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                    val targetLabel =
                        s.trusted.firstOrNull { it.deviceId == event.target }?.name
                            ?: s.peers.firstOrNull { it.deviceId == event.target }?.name
                            ?: event.target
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
                        finished = Triple(event.ok, event.message, now),
                        avgMbps = avg,
                    )
                    val list = if (idx >= 0) s.transfers.toMutableList().also { it[idx] = done }
                    else s.transfers + done
                    val item = ActivityItem(
                        incoming = incoming,
                        target = targetLabel,
                        files = finalFiles,
                        size = finalBytes,
                        avgMbps = avg,
                        ok = event.ok,
                        cancelled = cancelled,
                        message = event.message,
                        uri = committedMeta?.first,
                        mime = committedMeta?.third ?: "*/*",
                    )
                    s.copy(
                        transfers = list.takeLast(8),
                        recentActivity = (listOf(item) + s.recentActivity).take(HistoryStore.MAX_ITEMS),
                    )
                }
                is FfiEvent.TextOffer -> s.copy(
                    textOffer = UiTextOffer(
                        transferId = event.transferId,
                        fromDeviceId = event.fromDeviceId,
                        fromName = event.fromName,
                        preview = event.preview,
                        byteLen = event.byteLen,
                        isPaired = event.isPaired,
                        verificationCode = event.verificationCode,
                        receivedAtMs = now,
                    ),
                )
                is FfiEvent.TextReceived -> {
                    val label = s.trusted.firstOrNull { it.deviceId == event.fromDeviceId }?.name
                        ?: s.peers.firstOrNull { it.deviceId == event.fromDeviceId }?.name
                        ?: event.fromName
                    val item = ActivityItem(
                        incoming = true,
                        target = label,
                        files = emptyList(),
                        size = event.text.toByteArray(Charsets.UTF_8).size.toULong(),
                        avgMbps = null,
                        ok = true,
                        cancelled = false,
                        message = "",
                        isText = true,
                        textContent = event.text,
                        timestampMs = now,
                    )
                    s.copy(
                        recentActivity = (listOf(item) + s.recentActivity).take(HistoryStore.MAX_ITEMS),
                        toast = "Text received from $label",
                        toastAt = now,
                    )
                }
                is FfiEvent.TextSent -> {
                    val label = s.trusted.firstOrNull { it.deviceId == event.target }?.name
                        ?: s.peers.firstOrNull { it.deviceId == event.target }?.name
                        ?: event.target
                    val item = ActivityItem(
                        incoming = false,
                        target = label,
                        files = emptyList(),
                        size = event.text.toByteArray(Charsets.UTF_8).size.toULong(),
                        avgMbps = null,
                        ok = event.ok,
                        cancelled = false,
                        message = event.message,
                        isText = true,
                        textContent = event.text,
                        timestampMs = now,
                    )
                    val msg = if (event.ok) "Sent text to $label" else "Send text failed: ${event.message}"
                    s.copy(
                        recentActivity = (listOf(item) + s.recentActivity).take(HistoryStore.MAX_ITEMS),
                        toast = msg,
                        toastAt = now,
                    )
                }
                is FfiEvent.Paired -> {
                    val trusted = s.trusted.filter { it.deviceId != event.device.deviceId } + event.device
                    s.copy(
                        trusted = trusted,
                        toast = "${event.device.name} paired",
                        toastAt = now,
                    )
                }
                is FfiEvent.WebDropStarted -> s.copy(webDrop = event.info)
                is FfiEvent.WebDropStopped -> {
                    when (event.reason) {
                        "expired" -> s.copy(
                            webDrop = null,
                            toast = "Guest Web Drop expired after idle timeout",
                            toastAt = now,
                        )
                        "burned" -> s.copy(
                            webDrop = null,
                            toast = "One-time Web Drop link burned after download",
                            toastAt = now,
                        )
                        else -> s.copy(webDrop = null)
                    }
                }
                is FfiEvent.WebDropActivity -> {
                    val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                    val peer = "Web Guest (${event.peerIp})"
                    val item = ActivityItem(
                        incoming = incoming,
                        target = peer,
                        files = listOf(event.name),
                        size = event.bytes,
                        avgMbps = null,
                        ok = true,
                        cancelled = false,
                        message = "",
                        isText = false,
                        textContent = null,
                        timestampMs = now,
                    )
                    val verb = if (incoming) "received from" else "downloaded by"
                    s.copy(
                        recentActivity = (listOf(item) + s.recentActivity).take(HistoryStore.MAX_ITEMS),
                        toast = "${event.name} $verb $peer",
                        toastAt = now,
                    )
                }
                is FfiEvent.Error -> s.copy(toast = event.message, toastAt = now)
            }
        }

        // Perform all side effects strictly after the CAS state update succeeds.
        when (event) {
            is FfiEvent.Peers,
            is FfiEvent.PeersRefreshed,
            is FfiEvent.Trusted,
            is FfiEvent.PairingQr,
            is FfiEvent.Paired,
            -> {
                pushIdleNotification(after)
                syncDirectShareShortcuts(after.trusted, after.onlineIds)
            }
            is FfiEvent.Offer -> {
                if (after.offer?.transferId == event.transferId) {
                    currentIncomingPeerName.set(event.fromName)
                    after.offer?.let { TransferService.showOfferNotification(appContext, it) }
                }
            }
            is FfiEvent.TextOffer -> {
                after.textOffer?.let { TransferService.showTextOfferNotification(appContext, it) }
            }
            is FfiEvent.TextReceived -> {
                persistHistoryAsync(after.recentActivity)
                val autoCopy = after.trusted.any { it.deviceId == event.fromDeviceId && it.autoCopyText }
                if (autoCopy && !looksLikeSecretText(event.text)) {
                    mainHandler.post {
                        runCatching {
                            val cm = appContext.getSystemService(Context.CLIPBOARD_SERVICE) as android.content.ClipboardManager
                            cm.setPrimaryClip(android.content.ClipData.newPlainText("aerodrop", event.text))
                            toast("Copied text from ${event.fromName}")
                        }
                    }
                }
                TransferService.showTextReceivedNotification(
                    appContext,
                    event.fromName,
                    event.text,
                    event.transferId.toLong(),
                )
            }
            is FfiEvent.TextSent -> {
                persistHistoryAsync(after.recentActivity)
            }
            is FfiEvent.TransferStarted -> {
                if (event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING) {
                    currentIncomingPeerName.set(event.target)
                }
                refreshTransferWakeLock(true)
            }
            is FfiEvent.Progress -> {
                refreshTransferWakeLock(true)
                val incoming = event.direction == uniffi.aerodrop_ffi.FfiDirection.INCOMING
                val updated = after.transfers.firstOrNull { it.id == event.transferId && it.incoming == incoming }
                if (updated != null && now - lastNotifUpdateMs >= 500L) {
                    lastNotifUpdateMs = now
                    val pct = (updated.fraction * 100f).toInt()
                    val title = "${if (incoming) "↓ Receiving from" else "↑ Sending to"} ${updated.target}"
                    val sub = "${fmtBytes(updated.bytes)} / ${fmtBytes(updated.total)}"
                    val spd = updated.speedMbps(now)
                    val etaPart = updated.etaSecs(now)?.let {
                        if (it >= 1.0) String.format(java.util.Locale.US, " · %.0fs left", it) else " · Finishing…"
                    } ?: ""
                    val detail = String.format(java.util.Locale.US, "%d%% · %.1f MB/s%s", pct, spd, etaPart)
                    TransferService.updateProgress(appContext, updated.id, title, sub, detail, pct)
                }
            }
            is FfiEvent.Finished -> {
                persistHistoryAsync(after.recentActivity)
                val stillActive = after.transfers.any { it.finished == null }
                refreshTransferWakeLock(stillActive)
                val item = after.recentActivity.firstOrNull()
                if (item != null) {
                    val summary = summarizeFiles(item.files)
                    if (event.ok && item.incoming) {
                        val avgStr = item.avgMbps?.let {
                            String.format(java.util.Locale.US, " · %.1f MB/s avg", it)
                        } ?: ""
                        TransferService.showFinishedNotification(
                            appContext,
                            ok = true,
                            title = "Received from ${item.target}",
                            content = "$summary · ${fmtBytes(item.size)}$avgStr",
                            openUri = item.uri,
                            mime = item.mime,
                        )
                    } else if (!event.ok && !item.cancelled) {
                        TransferService.showFinishedNotification(
                            appContext,
                            ok = false,
                            title = "Transfer failed · ${item.target}",
                            content = "$summary · ${event.message.ifBlank { "Transfer interrupted" }}",
                        )
                    }
                }
                if (!stillActive) {
                    pushIdleNotification(after)
                }
            }
            is FfiEvent.WebDropStarted -> {
                if (after.webDrop?.allowUpload == true && !hasActiveTransfers()) {
                    currentIncomingPeerName.set("Web Guest")
                }
            }
            is FfiEvent.WebDropStopped -> {}
            is FfiEvent.WebDropActivity -> {
                persistHistoryAsync(after.recentActivity)
            }
            is FfiEvent.ReceiveModeChanged -> {
                AerodropTileService.requestUpdate(appContext)
            }
            is FfiEvent.DndChanged -> {}
            is FfiEvent.Error -> {}
        }
    }

    // ---- FfiReceiveTarget (MediaStore on API 29+, direct Downloads file on API 26-28) ----
    override fun open(fileId: ULong, relPath: String, size: ULong): Int {
        val parts = try {
            sanitizeRelPath(relPath)
        } catch (e: IllegalArgumentException) {
            throw FfiException.Msg("invalid receive path: ${e.message}")
        }
        val filename = parts.last()
        val ext = filename.substringAfterLast('.', "").lowercase()
        val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)
            ?: "application/octet-stream"

        val organizeSub = buildReceiveSubpath(
            _state.value.organizeMode,
            currentIncomingPeerName.get(),
            todayYmdUtc(),
        )
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val subdirs = parts.dropLast(1)
            val relativePath = buildString {
                append("Download/aerodrop/")
                if (!organizeSub.isNullOrEmpty()) {
                    append(organizeSub)
                    append('/')
                }
                if (subdirs.isNotEmpty()) {
                    append(subdirs.joinToString("/"))
                    append('/')
                }
            }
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
        } else {
            val hasStorage = ContextCompat.checkSelfPermission(
                appContext,
                Manifest.permission.WRITE_EXTERNAL_STORAGE,
            ) == PackageManager.PERMISSION_GRANTED
            @Suppress("DEPRECATION")
            val baseDownloads = if (hasStorage) {
                Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
            } else {
                appContext.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: appContext.filesDir
            }
            val baseRoot = File(baseDownloads, "aerodrop")
            val root = if (!organizeSub.isNullOrEmpty()) File(baseRoot, organizeSub) else baseRoot
            val entry = synchronized(legacyOpenLock) {
                val reserved = openLegacyFiles.values.map { it.finalFile }.toSet()
                val finalFile = uniqueLegacyFile(root, parts, reserved)
                val parent = finalFile.parentFile ?: root
                if (!parent.exists() && !parent.mkdirs()) {
                    throw FfiException.Msg("cannot create download directory for $relPath")
                }
                val partFile = File(parent, "${finalFile.name}.aerodrop-part")
                val e = LegacyOpenEntry(partFile, finalFile, finalFile.name, mime)
                openLegacyFiles[fileId] = e
                e
            }
            val fd = try {
                val pfd = ParcelFileDescriptor.open(
                    entry.partFile,
                    ParcelFileDescriptor.MODE_READ_WRITE or
                        ParcelFileDescriptor.MODE_CREATE or
                        ParcelFileDescriptor.MODE_TRUNCATE,
                )
                pfd.detachFd()
            } catch (e: Exception) {
                openLegacyFiles.remove(fileId)
                runCatching { entry.partFile.delete() }
                throw FfiException.Msg("cannot open created file $relPath: ${e.message}")
            }
            return fd
        }
    }

    override fun commit(fileId: ULong) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val meta = openUris[fileId]
                ?: throw FfiException.Msg("unknown fileId $fileId")
            val values = ContentValues().apply {
                put(MediaStore.Downloads.IS_PENDING, 0)
            }
            val updated = appContext.contentResolver.update(meta.first, values, null, null)
            if (updated <= 0) {
                throw FfiException.Msg("MediaStore commit failed for $fileId")
            }
            lastCommittedMeta.set(meta)
            openUris.remove(fileId)
        } else {
            val entry = openLegacyFiles.remove(fileId)
                ?: throw FfiException.Msg("unknown fileId $fileId")
            if (!entry.partFile.renameTo(entry.finalFile)) {
                runCatching { entry.partFile.delete() }
                throw FfiException.Msg("rename failed for ${entry.finalFile.name}")
            }
            runCatching {
                MediaScannerConnection.scanFile(
                    appContext,
                    arrayOf(entry.finalFile.absolutePath),
                    arrayOf(entry.mime),
                    null,
                )
            }
        }
    }

    override fun abort(fileId: ULong) {
        openUris.remove(fileId)?.let { meta ->
            runCatching { appContext.contentResolver.delete(meta.first, null, null) }
        }
        openLegacyFiles.remove(fileId)?.let { entry ->
            runCatching { entry.partFile.delete() }
        }
    }
}

fun Context.toast(msg: String) {
    Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
}
