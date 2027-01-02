// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

package com.aerodrop.app

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.os.StatFs
import android.provider.Settings
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import kotlinx.coroutines.delay
import uniffi.aerodrop_ffi.FfiReceiveMode
import java.io.File
import java.util.Locale

class MainActivity : ComponentActivity() {
    override fun onStart() {
        super.onStart()
        val controller = (application as AerodropApp).controller
        controller.ensureStarted()
        if (!TransferService.isRunning) {
            TransferService.start(this)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val controller = (application as AerodropApp).controller
        controller.ensureStarted()
        TransferService.start(this)
        setContent {
            val state by controller.state.collectAsState()
            AerodropTheme(themeMode = state.themeMode) {
                val isDark = LocalAeroPalette.current.isDark
                SideEffect {
                    enableEdgeToEdge(
                        statusBarStyle = if (isDark) {
                            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT)
                        } else {
                            SystemBarStyle.light(
                                android.graphics.Color.TRANSPARENT,
                                android.graphics.Color.TRANSPARENT,
                            )
                        },
                        navigationBarStyle = if (isDark) {
                            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT)
                        } else {
                            SystemBarStyle.light(
                                android.graphics.Color.TRANSPARENT,
                                android.graphics.Color.TRANSPARENT,
                            )
                        },
                    )
                }
                MainScreen(controller)
            }
        }
    }
}

@Suppress("DEPRECATION")
fun appVersionName(context: Context): String =
    context.packageManager.getPackageInfo(context.packageName, 0).versionName ?: ""

fun fmtBytes(n: ULong): String {
    val units = arrayOf("B", "KB", "MB", "GB", "TB")
    var v = n.toDouble()
    var i = 0
    while (v >= 1024.0 && i < units.lastIndex) {
        v /= 1024.0
        i++
    }
    return if (i == 0) "$n B" else String.format(Locale.US, "%.1f %s", v, units[i])
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun MainScreen(controller: AerodropController) {
    val state by controller.state.collectAsState()
    val pal = LocalAeroPalette.current
    val context = LocalContext.current
    val activity = context as? Activity

    var pendingDevice by rememberSaveable { mutableStateOf<String?>(null) }
    var showPairSheet by remember { mutableStateOf(false) }
    var showWebDropSheet by remember { mutableStateOf(false) }
    var webDropAllowUpload by remember { mutableStateOf(true) }
    var webDropAllowPreview by remember { mutableStateOf(false) }
    var webDropOneTime by remember { mutableStateOf(false) }
    var webDropPinEnabled by remember { mutableStateOf(false) }
    var webDropPinCode by remember { mutableStateOf("") }
    var webDropIdleSecs by remember { mutableStateOf(900L) }
    var webDropNoteDraft by remember { mutableStateOf("") }
    var manualUri by remember { mutableStateOf("") }
    var showRenameDialog by remember { mutableStateOf(false) }
    var renameDraft by remember { mutableStateOf("") }
    var forgetCandidate by remember { mutableStateOf<Pair<String, String>?>(null) }
    var manualIpTarget by remember { mutableStateOf<Triple<String, String, String>?>(null) }
    var manualIpDraft by remember { mutableStateOf("") }
    var manualIpError by remember { mutableStateOf<String?>(null) }
    var textTarget by remember { mutableStateOf<Pair<String, String>?>(null) }
    var textDraft by remember { mutableStateOf("") }
    var showUpdateSheet by remember { mutableStateOf(false) }
    var showLegalSheet by remember { mutableStateOf(false) }
    var legalTab by remember { mutableStateOf(0) }
    var showUnknownSourcesDialog by remember { mutableStateOf(false) }
    var pendingInstallApkPath by rememberSaveable { mutableStateOf<String?>(null) }
    var lastAutoLaunchedApkPath by rememberSaveable { mutableStateOf<String?>(null) }
    val currentVersion = remember(context) { appVersionName(context) }

    val tryLaunchInstaller: (String) -> Unit = { apkPath ->
        when (val res = AppUpdater.launchApkInstaller(context, File(apkPath))) {
            InstallLaunchResult.Launched -> Unit
            InstallLaunchResult.NeedsUnknownSourcesPermission -> {
                pendingInstallApkPath = apkPath
                showUnknownSourcesDialog = true
            }
            is InstallLaunchResult.Failed -> context.toast(res.message)
        }
    }

    val unknownSourcesLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) {
        val apkPath = pendingInstallApkPath
        if (apkPath != null &&
            (Build.VERSION.SDK_INT < Build.VERSION_CODES.O || context.packageManager.canRequestPackageInstalls())
        ) {
            pendingInstallApkPath = null
            tryLaunchInstaller(apkPath)
        }
    }

    val pickFiles = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments(),
    ) { uris: List<Uri> ->
        val target = pendingDevice
        if (target != null && uris.isNotEmpty()) {
            controller.sendUrisAsync(target, uris)
        }
        pendingDevice = null
    }

    val pickWebDropFiles = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments(),
    ) { uris: List<Uri> ->
        if (uris.isNotEmpty()) {
            val pin = if (webDropPinEnabled) {
                webDropPinCode.takeIf { it.length == 4 }
                    ?: String.format(Locale.US, "%04d", java.security.SecureRandom().nextInt(10_000)).also {
                        webDropPinCode = it
                    }
            } else {
                null
            }
            controller.startWebDropAsync(
                uris = uris,
                allowUpload = webDropAllowUpload,
                allowPreview = webDropAllowPreview,
                oneTime = webDropOneTime,
                pin = pin,
                idleTimeoutSecs = webDropIdleSecs,
            )
        }
    }

    val notifPermission = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { }

    val storagePermission = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { }

    LaunchedEffect(Unit) {
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS)
            != PackageManager.PERMISSION_GRANTED
        ) {
            notifPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else if (Build.VERSION.SDK_INT <= Build.VERSION_CODES.P &&
            ContextCompat.checkSelfPermission(context, Manifest.permission.WRITE_EXTERNAL_STORAGE)
            != PackageManager.PERMISSION_GRANTED
        ) {
            storagePermission.launch(Manifest.permission.WRITE_EXTERNAL_STORAGE)
        }
    }

    LaunchedEffect(Unit) {
        controller.maybeAutoCheckForUpdates(currentVersion)
    }

    LaunchedEffect(state.updateState) {
        val ready = state.updateState as? UpdateUiState.ReadyToInstall ?: return@LaunchedEffect
        if (lastAutoLaunchedApkPath != ready.apkPath) {
            lastAutoLaunchedApkPath = ready.apkPath
            tryLaunchInstaller(ready.apkPath)
        }
    }

    LaunchedEffect(state.toastAt) {
        state.toast?.let { msg ->
            Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
        }
    }

    val qrScanLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        if (result.resultCode == Activity.RESULT_OK) {
            val raw = result.data?.getStringExtra(QrScanActivity.EXTRA_QR_VALUE)
            if (!raw.isNullOrBlank()) {
                showPairSheet = false
                controller.pairWithUri(raw)
            } else {
                context.toast("No data in QR code")
            }
        }
    }

    val cameraPermissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        if (granted) {
            qrScanLauncher.launch(Intent(context, QrScanActivity::class.java))
        } else {
            context.toast("Camera permission is needed to scan QR codes")
        }
    }

    val startQrScan = {
        if (ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA)
            == PackageManager.PERMISSION_GRANTED
        ) {
            qrScanLauncher.launch(Intent(context, QrScanActivity::class.java))
        } else {
            cameraPermissionLauncher.launch(Manifest.permission.CAMERA)
        }
    }

    val activeTransfers = state.transfers.filter { it.finished == null }
    val onlineCount = state.trusted.count { state.onlineIds.contains(it.deviceId) }
    val trustedIds = remember(state.trusted) { state.trusted.map { it.deviceId }.toSet() }
    val nearbyPeers = remember(state.peers, trustedIds) {
        state.peers.filterNot { trustedIds.contains(it.deviceId) }
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(pal.canvas)
            .statusBarsPadding()
            .navigationBarsPadding(),
    ) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 16.dp, vertical = 14.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            // Compact Brand Header
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                SlipstreamMark(modifier = Modifier.size(32.dp))
                Column(modifier = Modifier.weight(1f)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Text(
                            "aerodrop",
                            color = pal.textPrimary,
                            fontSize = 17.sp,
                            fontWeight = FontWeight.SemiBold,
                            maxLines = 1,
                            softWrap = false,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Surface(
                            color = if (state.updateState is UpdateUiState.Available) pal.accentSoft else pal.subtle,
                            shape = RoundedCornerShape(6.dp),
                            border = BorderStroke(
                                1.dp,
                                if (state.updateState is UpdateUiState.Available) pal.accent else pal.borderSubtle,
                            ),
                            modifier = Modifier
                                .clip(RoundedCornerShape(6.dp))
                                .clickable { showUpdateSheet = true },
                        ) {
                            Text(
                                "v$currentVersion",
                                color = if (state.updateState is UpdateUiState.Available) pal.cyan else pal.textMuted,
                                fontSize = 10.sp,
                                fontFamily = FontFamily.Monospace,
                                maxLines = 1,
                                softWrap = false,
                                modifier = Modifier.padding(horizontal = 5.dp, vertical = 1.dp),
                            )
                        }
                    }
                    Row(
                        modifier = Modifier
                            .clip(RoundedCornerShape(6.dp))
                            .clickable {
                                renameDraft = state.deviceName
                                showRenameDialog = true
                            }
                            .padding(vertical = 1.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(5.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(7.dp)
                                .clip(CircleShape)
                                .background(if (state.listeningAddr != null) pal.online else pal.warning),
                        )
                        val displayIp = (state.qr?.addr ?: state.listeningAddr)
                            ?.substringBeforeLast(':')
                            ?.takeIf { it != "0.0.0.0" && it != "127.0.0.1" }
                        Text(
                            text = "${state.deviceName} · ${displayIp ?: if (state.listeningAddr != null) "LAN" else "Starting…"}",
                            color = if (state.listeningAddr != null) pal.online else pal.textMuted,
                            fontSize = 11.sp,
                            fontFamily = FontFamily.Monospace,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        EditGlyph(color = pal.textMuted, modifier = Modifier.size(11.dp))
                    }
                }

                // Settings Gear Button (with dot when an update is ready)
                val hasUpdateNotice = state.updateState is UpdateUiState.Available ||
                    state.updateState is UpdateUiState.ReadyToInstall
                Box(
                    modifier = Modifier
                        .size(36.dp)
                        .clip(CircleShape)
                        .background(if (hasUpdateNotice) pal.accentSoft else pal.surface)
                        .border(
                            1.dp,
                            if (hasUpdateNotice) pal.accent else pal.borderStrong,
                            CircleShape,
                        )
                        .clickable { showUpdateSheet = true },
                    contentAlignment = Alignment.Center,
                ) {
                    SettingsGlyph(
                        color = if (hasUpdateNotice) pal.cyan else pal.textPrimary,
                        modifier = Modifier.size(18.dp),
                    )
                    if (hasUpdateNotice) {
                        Box(
                            modifier = Modifier
                                .align(Alignment.TopEnd)
                                .padding(top = 5.dp, end = 5.dp)
                                .size(7.dp)
                                .clip(CircleShape)
                                .background(pal.accent),
                        )
                    }
                }

                // Guest Web Drop Icon Button
                Box(
                    modifier = Modifier
                        .size(36.dp)
                        .clip(CircleShape)
                        .background(if (state.webDrop != null) pal.accentSoft else pal.surface)
                        .border(
                            1.dp,
                            if (state.webDrop != null) pal.accent else pal.borderSubtle,
                            CircleShape,
                        )
                        .clickable { showWebDropSheet = true },
                    contentAlignment = Alignment.Center,
                ) {
                    GlobeGlyph(
                        color = if (state.webDrop != null) pal.cyan else pal.textPrimary,
                        modifier = Modifier.size(17.dp),
                    )
                    if (state.webDrop != null) {
                        Box(
                            modifier = Modifier
                                .align(Alignment.TopEnd)
                                .padding(top = 5.dp, end = 5.dp)
                                .size(7.dp)
                                .clip(CircleShape)
                                .background(pal.online),
                        )
                    }
                }

                // Pair Pill CTA
                Button(
                    onClick = {
                        controller.refreshPairingQr()
                        showPairSheet = true
                    },
                    shape = CircleShape,
                    colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                    modifier = Modifier.height(36.dp),
                ) {
                    QrGlyph(color = Color.White, modifier = Modifier.size(14.dp))
                    Spacer(Modifier.width(5.dp))
                    Text(
                        "Pair",
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Medium,
                        maxLines = 1,
                        softWrap = false,
                    )
                }
            }

            // Non-intrusive update banner when an update is available, downloading, or ready.
            AnimatedVisibility(
                visible = state.updateState is UpdateUiState.Available ||
                    state.updateState is UpdateUiState.Downloading ||
                    state.updateState is UpdateUiState.ReadyToInstall,
                enter = expandVertically() + fadeIn(),
                exit = shrinkVertically() + fadeOut(),
            ) {
                Surface(
                    shape = RoundedCornerShape(16.dp),
                    color = pal.accentSoft,
                    border = BorderStroke(1.dp, pal.accent.copy(alpha = 0.65f)),
                    modifier = Modifier
                        .fillMaxWidth()
                        .clickable { showUpdateSheet = true },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            when (val upd = state.updateState) {
                                is UpdateUiState.Available -> {
                                    Text(
                                        "Update available: v${upd.info.versionLabel}",
                                        color = pal.textPrimary,
                                        fontSize = 13.sp,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                    Text(
                                        "Tap to review notes and install (${fmtBytes(upd.info.assetSize.coerceAtLeast(0L).toULong())})",
                                        color = pal.textSecondary,
                                        fontSize = 11.sp,
                                    )
                                }
                                is UpdateUiState.Downloading -> {
                                    val frac = if (upd.totalBytes > 0L) {
                                        (upd.downloadedBytes.toFloat() / upd.totalBytes.toFloat()).coerceIn(0f, 1f)
                                    } else {
                                        0f
                                    }
                                    Text(
                                        "Downloading v${upd.info.versionLabel} (${(frac * 100f).toInt()}%)",
                                        color = pal.textPrimary,
                                        fontSize = 13.sp,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                    Spacer(Modifier.height(4.dp))
                                    LinearProgressIndicator(
                                        progress = { frac },
                                        modifier = Modifier.fillMaxWidth().height(4.dp).clip(CircleShape),
                                        color = pal.accent,
                                        trackColor = pal.track,
                                    )
                                }
                                is UpdateUiState.ReadyToInstall -> {
                                    Text(
                                        "v${upd.info.versionLabel} verified and ready",
                                        color = pal.textPrimary,
                                        fontSize = 13.sp,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                    Text(
                                        "Tap Install to open the Android package installer.",
                                        color = pal.textSecondary,
                                        fontSize = 11.sp,
                                    )
                                }
                                else -> Unit
                            }
                        }
                        when (val upd = state.updateState) {
                            is UpdateUiState.Available -> {
                                Button(
                                    onClick = { showUpdateSheet = true },
                                    shape = CircleShape,
                                    colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                ) {
                                    Text("Review", fontSize = 12.sp)
                                }
                            }
                            is UpdateUiState.ReadyToInstall -> {
                                Button(
                                    onClick = { tryLaunchInstaller(upd.apkPath) },
                                    enabled = activeTransfers.isEmpty(),
                                    shape = CircleShape,
                                    colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                ) {
                                    Text("Install", fontSize = 12.sp)
                                }
                            }
                            else -> Unit
                        }
                    }
                }
            }

            // Active Transfer Spotlight (slides in smoothly with spring progress + sparkline)
            AnimatedVisibility(
                visible = activeTransfers.isNotEmpty(),
                enter = expandVertically(spring(dampingRatio = 0.85f, stiffness = 280f)) + fadeIn(),
                exit = shrinkVertically() + fadeOut(),
            ) {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    activeTransfers.forEach { t ->
                        ActiveTransferCard(
                            t = t,
                            pal = pal,
                            onCancel = { controller.cancelTransfer(t.id) },
                        )
                    }
                }
            }

            // Devices Section
            val readyCount = onlineCount + nearbyPeers.size
            val visColor = when (state.receiveMode) {
                FfiReceiveMode.EVERYONE -> pal.online
                FfiReceiveMode.EVERYONE_TEN_MIN -> pal.warning
                FfiReceiveMode.PAIRED_ONLY -> pal.textMuted
            }
            val visBg = when (state.receiveMode) {
                FfiReceiveMode.EVERYONE -> pal.onlineSoft
                FfiReceiveMode.EVERYONE_TEN_MIN -> pal.subtle
                FfiReceiveMode.PAIRED_ONLY -> pal.subtle
            }
            Row(
                modifier = Modifier.fillMaxWidth().padding(horizontal = 2.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text(
                        "DEVICES",
                        color = pal.textMuted,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold,
                        letterSpacing = 0.8.sp,
                        maxLines = 1,
                        softWrap = false,
                    )
                    Text(
                        "$readyCount ready",
                        color = if (readyCount > 0) pal.online else pal.textMuted,
                        fontSize = 11.sp,
                        fontFamily = FontFamily.Monospace,
                        maxLines = 1,
                        softWrap = false,
                    )
                }
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Surface(
                        shape = CircleShape,
                        color = visBg,
                        border = BorderStroke(1.dp, pal.borderSubtle),
                        modifier = Modifier
                            .clip(CircleShape)
                            .clickable { controller.cycleReceiveMode() },
                    ) {
                        Text(
                            state.receiveMode.label(),
                            color = visColor,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.Medium,
                            maxLines = 1,
                            softWrap = false,
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                        )
                    }
                    Surface(
                        shape = CircleShape,
                        color = pal.surface,
                        border = BorderStroke(1.dp, pal.borderSubtle),
                        modifier = Modifier
                            .clip(CircleShape)
                            .clickable(enabled = !state.refreshingPeers) {
                                controller.refreshDevices()
                            },
                    ) {
                        Row(
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(5.dp),
                        ) {
                            RefreshGlyph(
                                color = if (state.refreshingPeers) pal.accent else pal.textSecondary,
                                modifier = Modifier.size(12.dp),
                            )
                            Text(
                                if (state.refreshingPeers) "Checking…" else "Refresh",
                                color = if (state.refreshingPeers) pal.accent else pal.textSecondary,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.Medium,
                                maxLines = 1,
                                softWrap = false,
                            )
                        }
                    }
                }
            }

            if (state.trusted.isEmpty() && nearbyPeers.isEmpty()) {
                Surface(
                    shape = RoundedCornerShape(20.dp),
                    color = pal.surface,
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(
                        modifier = Modifier.padding(24.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        QrGlyph(color = pal.accent, modifier = Modifier.size(34.dp))
                        Text(
                            "No devices found yet",
                            color = pal.textPrimary,
                            fontSize = 16.sp,
                            fontWeight = FontWeight.SemiBold,
                        )
                        Text(
                            "Open aerodrop on your PC on the same Wi-Fi to send instantly, or scan its QR code to pair permanently.",
                            color = pal.textMuted,
                            fontSize = 13.sp,
                        )
                        Spacer(Modifier.height(4.dp))
                        Button(
                            onClick = { startQrScan() },
                            shape = CircleShape,
                            colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                        ) {
                            Text("Scan PC QR code")
                        }
                    }
                }
            } else {
                state.trusted.forEach { dev ->
                    val online = state.onlineIds.contains(dev.deviceId)
                    Surface(
                        shape = RoundedCornerShape(20.dp),
                        color = pal.surface,
                        border = BorderStroke(1.dp, pal.borderSubtle),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(14.dp),
                            verticalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(12.dp),
                            ) {
                                Box(modifier = Modifier.size(42.dp)) {
                                    Box(
                                        modifier = Modifier
                                            .fillMaxSize()
                                            .clip(RoundedCornerShape(13.dp))
                                            .background(pal.subtle)
                                            .border(1.dp, pal.borderSubtle, RoundedCornerShape(13.dp)),
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        LaptopGlyph(
                                            color = if (online) pal.accent else pal.textMuted,
                                            modifier = Modifier.size(20.dp),
                                        )
                                    }
                                    Box(
                                        modifier = Modifier
                                            .size(12.dp)
                                            .align(Alignment.BottomEnd)
                                            .clip(CircleShape)
                                            .background(pal.surface)
                                            .padding(2.dp)
                                            .clip(CircleShape)
                                            .background(if (online) pal.online else pal.textMuted),
                                    )
                                }
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(
                                        dev.name,
                                        color = pal.textPrimary,
                                        fontSize = 15.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Text(
                                        when {
                                            online -> "Online · 24 streams"
                                            !dev.manualAddr.isNullOrBlank() -> "Manual · ${dev.manualAddr}"
                                            !dev.lastAddr.isNullOrBlank() -> "Offline · last IP ready"
                                            else -> "Offline"
                                        },
                                        color = if (online) pal.online else pal.warning,
                                        fontSize = 11.sp,
                                        fontFamily = FontFamily.Monospace,
                                    )
                                }
                                OutlinedButton(
                                    onClick = {
                                        textDraft = ""
                                        textTarget = dev.deviceId to dev.name
                                    },
                                    shape = CircleShape,
                                    border = BorderStroke(1.dp, pal.borderSubtle),
                                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
                                    modifier = Modifier.height(36.dp),
                                ) {
                                    Text("Text", color = pal.textPrimary, fontSize = 12.sp, fontWeight = FontWeight.Medium)
                                }
                                Button(
                                    onClick = {
                                        pendingDevice = dev.deviceId
                                        pickFiles.launch(arrayOf("*/*"))
                                    },
                                    shape = CircleShape,
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = if (online) pal.accent else pal.subtle,
                                        contentColor = if (online) Color.White else pal.textPrimary,
                                    ),
                                    contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
                                    modifier = Modifier.height(36.dp),
                                ) {
                                    Text("Send", fontSize = 13.sp, fontWeight = FontWeight.Medium)
                                }
                            }

                            Box(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .height(1.dp)
                                    .background(pal.borderSubtle),
                            )

                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Row(
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                ) {
                                    Switch(
                                        checked = dev.autoAccept,
                                        onCheckedChange = { controller.setAutoAccept(dev.deviceId, it) },
                                        colors = SwitchDefaults.colors(
                                            checkedThumbColor = Color.White,
                                            checkedTrackColor = pal.accent,
                                            uncheckedTrackColor = pal.track,
                                        ),
                                    )
                                    Text(
                                        "Auto-accept",
                                        color = pal.textSecondary,
                                        fontSize = 12.sp,
                                    )
                                }
                                Row(
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(2.dp),
                                ) {
                                    TextButton(
                                        onClick = {
                                            val current = dev.manualAddr ?: ""
                                            manualIpDraft = current
                                            manualIpError = null
                                            manualIpTarget = Triple(dev.deviceId, dev.name, current)
                                        },
                                        contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp),
                                    ) {
                                        Text(
                                            "Options",
                                            color = if (!dev.manualAddr.isNullOrBlank() || dev.autoCopyText) pal.cyan else pal.textSecondary,
                                            fontSize = 12.sp,
                                            fontWeight = FontWeight.Medium,
                                        )
                                    }
                                    TextButton(
                                        onClick = { forgetCandidate = dev.deviceId to dev.name },
                                        contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp),
                                    ) {
                                        Text("Forget", color = pal.danger, fontSize = 12.sp, fontWeight = FontWeight.Medium)
                                    }
                                }
                            }
                        }
                    }
                }

                if (nearbyPeers.isNotEmpty()) {
                    Text(
                        "NEARBY ON WI-FI",
                        color = pal.textMuted,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold,
                        letterSpacing = 0.8.sp,
                        modifier = Modifier.padding(start = 2.dp, top = if (state.trusted.isNotEmpty()) 6.dp else 0.dp),
                    )
                    nearbyPeers.forEach { peer ->
                        Surface(
                            shape = RoundedCornerShape(20.dp),
                            color = pal.surface,
                            border = BorderStroke(1.dp, pal.borderSubtle),
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Row(
                                modifier = Modifier.padding(14.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(12.dp),
                            ) {
                                Box(modifier = Modifier.size(42.dp)) {
                                    Box(
                                        modifier = Modifier
                                            .fillMaxSize()
                                            .clip(RoundedCornerShape(13.dp))
                                            .background(pal.subtle)
                                            .border(1.dp, pal.borderSubtle, RoundedCornerShape(13.dp)),
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        LaptopGlyph(
                                            color = pal.accent,
                                            modifier = Modifier.size(20.dp),
                                        )
                                    }
                                    Box(
                                        modifier = Modifier
                                            .size(12.dp)
                                            .align(Alignment.BottomEnd)
                                            .clip(CircleShape)
                                            .background(pal.surface)
                                            .padding(2.dp)
                                            .clip(CircleShape)
                                            .background(pal.online),
                                    )
                                }
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(
                                        peer.name,
                                        color = pal.textPrimary,
                                        fontSize = 15.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Text(
                                        "Nearby · no pairing needed",
                                        color = pal.online,
                                        fontSize = 11.sp,
                                        fontFamily = FontFamily.Monospace,
                                    )
                                }
                                OutlinedButton(
                                    onClick = {
                                        textDraft = ""
                                        textTarget = peer.deviceId to peer.name
                                    },
                                    shape = CircleShape,
                                    border = BorderStroke(1.dp, pal.borderSubtle),
                                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
                                    modifier = Modifier.height(36.dp),
                                ) {
                                    Text("Text", color = pal.textPrimary, fontSize = 12.sp, fontWeight = FontWeight.Medium)
                                }
                                Button(
                                    onClick = {
                                        pendingDevice = peer.deviceId
                                        pickFiles.launch(arrayOf("*/*"))
                                    },
                                    shape = CircleShape,
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = pal.accent,
                                        contentColor = Color.White,
                                    ),
                                    contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
                                    modifier = Modifier.height(36.dp),
                                ) {
                                    Text("Send", fontSize = 13.sp, fontWeight = FontWeight.Medium)
                                }
                            }
                        }
                    }
                }
            }

            // Unified Recent Activity (persisted file and text transfers)
            if (state.recentActivity.isNotEmpty()) {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(start = 2.dp, end = 2.dp, top = 4.dp),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        "RECENT ACTIVITY",
                        color = pal.textMuted,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold,
                        letterSpacing = 0.8.sp,
                    )
                    Text(
                        "Clear",
                        color = pal.textMuted,
                        fontSize = 11.sp,
                        modifier = Modifier
                            .clip(RoundedCornerShape(6.dp))
                            .clickable { controller.clearHistory() }
                            .padding(horizontal = 6.dp, vertical = 2.dp),
                    )
                }
                Surface(
                    shape = RoundedCornerShape(20.dp),
                    color = pal.surface,
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column {
                        state.recentActivity.take(30).forEachIndexed { idx, item ->
                            if (idx > 0) {
                                Box(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .height(1.dp)
                                        .background(pal.borderSubtle),
                                )
                            }
                            val arrow = if (item.incoming) "↓" else "↑"
                            val chipBg = when {
                                item.ok -> pal.onlineSoft
                                item.cancelled -> pal.warningSoft
                                else -> pal.dangerSoft
                            }
                            val chipFg = when {
                                item.ok -> pal.online
                                item.cancelled -> pal.warning
                                else -> pal.danger
                            }
                            val chipText = when {
                                item.ok && item.isText -> "Text"
                                item.ok -> "Verified"
                                item.cancelled -> "Cancelled"
                                else -> "Failed"
                            }
                            val avgStr = if (item.ok && !item.isText) {
                                item.avgMbps?.let {
                                    String.format(Locale.US, " · %.1f MB/s avg", it)
                                } ?: ""
                            } else {
                                ""
                            }
                            val title = if (item.isText) {
                                item.textContent?.replace(Regex("[\\r\\n]+"), " ")?.take(72) ?: "Text"
                            } else {
                                summarizeFiles(item.files)
                            }
                            val sub = when {
                                item.isText && item.ok -> "$arrow ${item.target} · Text · ${fmtBytes(item.size)}"
                                item.ok -> "$arrow ${item.target} · ${fmtBytes(item.size)}$avgStr${if (item.uri != null) " · Tap to open" else ""}"
                                item.cancelled -> "$arrow ${item.target} · ${fmtBytes(item.size)} before cancel"
                                else -> "$arrow ${item.target} · ${item.message.ifBlank { "Error" }}"
                            }
                            val detectedUrl = if (item.isText) item.textContent?.let(::extractFirstHttpUrl) else null
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clickable(enabled = !item.isText && item.ok && item.uri != null) {
                                        controller.openDownloaded(context, item)
                                    }
                                    .padding(horizontal = 14.dp, vertical = 12.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(
                                        title,
                                        color = pal.textPrimary,
                                        fontSize = 13.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Text(
                                        sub,
                                        color = if (item.ok) pal.textMuted else if (item.cancelled) pal.warning else pal.danger,
                                        fontSize = 11.sp,
                                        fontFamily = FontFamily.Monospace,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                if (item.isText && item.textContent != null) {
                                    Text(
                                        "Copy",
                                        color = pal.accent,
                                        fontSize = 11.sp,
                                        fontWeight = FontWeight.Medium,
                                        modifier = Modifier
                                            .clip(CircleShape)
                                            .clickable {
                                                val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                                cm.setPrimaryClip(ClipData.newPlainText("aerodrop text", item.textContent))
                                                context.toast("Copied text")
                                            }
                                            .padding(horizontal = 6.dp, vertical = 4.dp),
                                    )
                                    if (detectedUrl != null) {
                                        Text(
                                            "Open",
                                            color = pal.cyan,
                                            fontSize = 11.sp,
                                            fontWeight = FontWeight.Medium,
                                            modifier = Modifier
                                                .clip(CircleShape)
                                                .clickable { openExternalHttpUrl(context, detectedUrl) }
                                                .padding(horizontal = 6.dp, vertical = 4.dp),
                                        )
                                    }
                                }
                                Surface(
                                    color = chipBg,
                                    shape = CircleShape,
                                ) {
                                    Text(
                                        chipText,
                                        color = chipFg,
                                        fontSize = 11.sp,
                                        fontWeight = FontWeight.Medium,
                                        modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp),
                                    )
                                }
                            }
                        }
                    }
                }
            }

            Spacer(Modifier.height(12.dp))
        }
    }

    // Guest Web Drop Bottom Sheet
    if (showWebDropSheet) {
        val wd = state.webDrop
        ModalBottomSheet(
            onDismissRequest = { showWebDropSheet = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = pal.elevated,
            contentColor = pal.textPrimary,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp)
                    .padding(bottom = 28.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text(
                    "Guest Web Drop",
                    fontSize = 18.sp,
                    fontWeight = FontWeight.SemiBold,
                    color = pal.textPrimary,
                )
                if (wd == null) {
                    Text(
                        "Share files or receive uploads from any browser on your Wi-Fi without installing aerodrop.",
                        fontSize = 13.sp,
                        color = pal.textSecondary,
                    )
                    val timeoutLabel = when (webDropIdleSecs) {
                        300L -> "5 min"
                        900L -> "15 min"
                        3600L -> "1 hour"
                        else -> "No timeout"
                    }
                    Surface(
                        color = pal.subtle,
                        shape = RoundedCornerShape(14.dp),
                        border = BorderStroke(1.dp, pal.borderSubtle),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(modifier = Modifier.padding(horizontal = 14.dp, vertical = 6.dp)) {
                            Row(
                                modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Text("Allow guest uploads & text", fontSize = 13.sp, fontWeight = FontWeight.Medium, color = pal.textPrimary, modifier = Modifier.weight(1f))
                                Switch(
                                    checked = webDropAllowUpload,
                                    onCheckedChange = { webDropAllowUpload = it },
                                    colors = SwitchDefaults.colors(checkedThumbColor = Color.White, checkedTrackColor = pal.accent, uncheckedTrackColor = pal.track),
                                )
                            }
                            Row(
                                modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Text("Media preview & streaming", fontSize = 13.sp, fontWeight = FontWeight.Medium, color = pal.textPrimary, modifier = Modifier.weight(1f))
                                Switch(
                                    checked = webDropAllowPreview,
                                    onCheckedChange = { webDropAllowPreview = it },
                                    colors = SwitchDefaults.colors(checkedThumbColor = Color.White, checkedTrackColor = pal.accent, uncheckedTrackColor = pal.track),
                                )
                            }
                            Row(
                                modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Text("One-time burn after download", fontSize = 13.sp, fontWeight = FontWeight.Medium, color = pal.textPrimary, modifier = Modifier.weight(1f))
                                Switch(
                                    checked = webDropOneTime,
                                    onCheckedChange = { webDropOneTime = it },
                                    colors = SwitchDefaults.colors(checkedThumbColor = Color.White, checkedTrackColor = pal.accent, uncheckedTrackColor = pal.track),
                                )
                            }
                            Row(
                                modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Text("Require 4-digit PIN", fontSize = 13.sp, fontWeight = FontWeight.Medium, color = pal.textPrimary, modifier = Modifier.weight(1f))
                                Switch(
                                    checked = webDropPinEnabled,
                                    onCheckedChange = {
                                        webDropPinEnabled = it
                                        if (it && webDropPinCode.length != 4) {
                                            webDropPinCode = String.format(Locale.US, "%04d", java.security.SecureRandom().nextInt(10_000))
                                        }
                                    },
                                    colors = SwitchDefaults.colors(checkedThumbColor = Color.White, checkedTrackColor = pal.accent, uncheckedTrackColor = pal.track),
                                )
                            }
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clip(RoundedCornerShape(8.dp))
                                    .clickable {
                                        webDropIdleSecs = when (webDropIdleSecs) {
                                            300L -> 900L
                                            900L -> 3600L
                                            3600L -> 0L
                                            else -> 300L
                                        }
                                    }
                                    .padding(vertical = 10.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Text("Idle timeout", fontSize = 13.sp, fontWeight = FontWeight.Medium, color = pal.textPrimary)
                                Surface(color = pal.accentSoft, shape = CircleShape) {
                                    Text(timeoutLabel, color = pal.cyan, fontSize = 11.sp, fontWeight = FontWeight.Medium, modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp))
                                }
                            }
                        }
                    }
                    Button(
                        onClick = { pickWebDropFiles.launch(arrayOf("*/*")) },
                        shape = CircleShape,
                        colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text("Pick files & start")
                    }
                    OutlinedButton(
                        onClick = {
                            val pin = if (webDropPinEnabled) {
                                webDropPinCode.takeIf { it.length == 4 }
                                    ?: String.format(Locale.US, "%04d", java.security.SecureRandom().nextInt(10_000)).also {
                                        webDropPinCode = it
                                    }
                            } else {
                                null
                            }
                            controller.startWebDropAsync(
                                uris = emptyList(),
                                allowUpload = webDropAllowUpload,
                                allowPreview = webDropAllowPreview,
                                oneTime = webDropOneTime,
                                pin = pin,
                                idleTimeoutSecs = webDropIdleSecs,
                            )
                        },
                        shape = CircleShape,
                        border = BorderStroke(1.dp, pal.borderSubtle),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text("Receive-only (start now)", color = pal.textPrimary)
                    }
                } else {
                    val qrW = wd.qrWidth.toInt()
                    val mods = wd.qrModules
                    if (qrW > 0 && mods.size >= qrW * qrW) {
                        Box(
                            modifier = Modifier.fillMaxWidth(),
                            contentAlignment = Alignment.Center,
                        ) {
                            Surface(
                                color = Color.White,
                                shape = RoundedCornerShape(16.dp),
                            ) {
                                Canvas(
                                    modifier = Modifier
                                        .padding(14.dp)
                                        .size(188.dp),
                                ) {
                                    val cellW = size.width / qrW.toFloat()
                                    val cellH = size.height / qrW.toFloat()
                                    for (y in 0 until qrW) {
                                        for (x in 0 until qrW) {
                                            if (mods[y * qrW + x].toInt() != 0) {
                                                drawRect(
                                                    color = Color.Black,
                                                    topLeft = Offset(x * cellW, y * cellH),
                                                    size = Size(cellW + 0.5f, cellH + 0.5f),
                                                )
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Surface(
                        color = pal.subtle,
                        shape = RoundedCornerShape(12.dp),
                        border = BorderStroke(1.dp, pal.borderSubtle),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(12.dp),
                            verticalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            Text(
                                wd.url,
                                fontSize = 12.sp,
                                fontFamily = FontFamily.Monospace,
                                color = pal.textPrimary,
                            )
                            if (!wd.pin.isNullOrBlank()) {
                                Surface(
                                    color = pal.accentSoft,
                                    shape = CircleShape,
                                ) {
                                    Text(
                                        "Session PIN: ${wd.pin}",
                                        color = pal.cyan,
                                        fontSize = 12.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        fontFamily = FontFamily.Monospace,
                                        modifier = Modifier.padding(horizontal = 10.dp, vertical = 3.dp),
                                    )
                                }
                            }
                            val timeoutTxt = when (wd.idleTimeoutSecs.toLong()) {
                                0L -> "No timeout"
                                300L -> "5 min idle timeout"
                                3600L -> "1 hour idle timeout"
                                else -> "15 min idle timeout"
                            }
                            Text(
                                if (wd.filesCount > 0u) {
                                    "${wd.filesCount} file(s) · ${fmtBytes(wd.totalBytes)} · ${if (wd.oneTime) "One-time link" else timeoutTxt}"
                                } else {
                                    "Receive-only · $timeoutTxt"
                                },
                                fontSize = 11.sp,
                                color = pal.textMuted,
                            )
                        }
                    }
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        OutlinedTextField(
                            value = webDropNoteDraft,
                            onValueChange = { webDropNoteDraft = it },
                            placeholder = { Text("Push note or link to guests…", fontSize = 12.sp) },
                            singleLine = true,
                            modifier = Modifier.weight(1f),
                        )
                        Button(
                            onClick = {
                                val note = webDropNoteDraft
                                if (note.isNotBlank()) {
                                    controller.webDropPushTextAsync(note) { ok ->
                                        if (ok) webDropNoteDraft = ""
                                    }
                                }
                            },
                            enabled = webDropNoteDraft.isNotBlank(),
                            shape = CircleShape,
                            colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                            contentPadding = PaddingValues(horizontal = 14.dp, vertical = 8.dp),
                        ) {
                            Text("Push", fontSize = 12.sp)
                        }
                    }
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        OutlinedButton(
                            onClick = {
                                val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                cm.setPrimaryClip(ClipData.newPlainText("Guest Web Drop", wd.url))
                                context.toast("Copied link")
                            },
                            shape = CircleShape,
                            border = BorderStroke(1.dp, pal.borderSubtle),
                            modifier = Modifier.weight(1f),
                        ) {
                            Text("Copy link", color = pal.textPrimary, fontSize = 12.sp)
                        }
                        OutlinedButton(
                            onClick = {
                                val share = Intent(Intent.ACTION_SEND).apply {
                                    type = "text/plain"
                                    putExtra(Intent.EXTRA_TEXT, wd.url)
                                }
                                context.startActivity(Intent.createChooser(share, "Share Guest Web Drop link"))
                            },
                            shape = CircleShape,
                            border = BorderStroke(1.dp, pal.borderSubtle),
                            modifier = Modifier.weight(1f),
                        ) {
                            Text("Share link", color = pal.textPrimary, fontSize = 12.sp)
                        }
                    }
                    Button(
                        onClick = {
                            controller.stopWebDrop()
                            showWebDropSheet = false
                        },
                        shape = CircleShape,
                        colors = ButtonDefaults.buttonColors(containerColor = pal.danger, contentColor = Color.White),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text("Stop sharing")
                    }
                }
            }
        }
    }

    // Pair Bottom Sheet
    if (showPairSheet) {
        ModalBottomSheet(
            onDismissRequest = { showPairSheet = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = pal.elevated,
            contentColor = pal.textPrimary,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 20.dp)
                    .padding(bottom = 28.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text("Pair a device", fontSize = 18.sp, fontWeight = FontWeight.SemiBold, color = pal.textPrimary)
                Text(
                    "Scan the QR code shown inside aerodrop on your PC. Both devices must be on the same Wi-Fi network.",
                    fontSize = 13.sp,
                    color = pal.textMuted,
                )
                Button(
                    onClick = { startQrScan() },
                    modifier = Modifier.fillMaxWidth().height(46.dp),
                    shape = CircleShape,
                    colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                ) {
                    QrGlyph(color = Color.White, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(8.dp))
                    Text("Scan PC QR code", fontWeight = FontWeight.Medium)
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    OutlinedTextField(
                        value = manualUri,
                        onValueChange = { manualUri = it },
                        singleLine = true,
                        placeholder = { Text("aerodrop://...", fontSize = 12.sp) },
                        modifier = Modifier.weight(1f),
                    )
                    Button(
                        onClick = {
                            val trimmed = manualUri.trim()
                            if (trimmed.isNotEmpty()) {
                                controller.pairWithUri(trimmed)
                                manualUri = ""
                                showPairSheet = false
                            }
                        },
                        enabled = manualUri.trim().startsWith("aerodrop://"),
                        shape = CircleShape,
                        colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 10.dp),
                    ) {
                        Text("Pair", fontSize = 13.sp, fontWeight = FontWeight.Medium)
                    }
                }
                state.qr?.let { qr ->
                    Surface(
                        color = pal.subtle,
                        shape = RoundedCornerShape(14.dp),
                        border = BorderStroke(1.dp, pal.borderSubtle),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Row(
                            modifier = Modifier.padding(12.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text("This phone's pairing link", fontSize = 11.sp, color = pal.textMuted)
                                Text(qr.addr, fontSize = 12.sp, fontFamily = FontFamily.Monospace, color = pal.textPrimary)
                            }
                            TextButton(onClick = {
                                val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                cm.setPrimaryClip(ClipData.newPlainText("aerodrop pairing", qr.uri))
                                context.toast("Copied pairing URI")
                            }) {
                                Text("Copy URI", color = pal.accent)
                            }
                        }
                    }
                }
            }
        }
    }

    // Software Updates Bottom Sheet
    if (showUpdateSheet) {
        LaunchedEffect(showUpdateSheet) {
            controller.refreshNetworkInterfaces()
        }
        val upd = state.updateState
        val advertiseLabel = state.advertiseIp?.let { ip ->
            val iface = state.netInterfaces.firstOrNull { it.ip == ip }
            when {
                iface != null && iface.isVpn -> "$ip (VPN)"
                iface != null -> "$ip (${iface.name})"
                else -> ip
            }
        } ?: "Auto (LAN)"
        val isBusy = upd is UpdateUiState.Checking || upd is UpdateUiState.Downloading
        val releaseUrl = when (upd) {
            is UpdateUiState.Available -> upd.info.releaseUrl
            is UpdateUiState.Downloading -> upd.info.releaseUrl
            is UpdateUiState.ReadyToInstall -> upd.info.releaseUrl
            is UpdateUiState.Error -> upd.releaseUrl
            else -> AppUpdater.RELEASES_PAGE_URL
        }
        ModalBottomSheet(
            onDismissRequest = { if (upd !is UpdateUiState.Downloading) showUpdateSheet = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = pal.elevated,
            contentColor = pal.textPrimary,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp)
                    .padding(bottom = 28.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text(
                    "Settings",
                    fontSize = 18.sp,
                    fontWeight = FontWeight.SemiBold,
                    color = pal.textPrimary,
                )
                Text(
                    "Current version: v$currentVersion",
                    fontSize = 12.sp,
                    fontFamily = FontFamily.Monospace,
                    color = pal.textMuted,
                )

                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .clickable { controller.cycleTheme() },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Row(
                            modifier = Modifier.weight(1f).padding(end = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            ThemeGlyph(
                                mode = state.themeMode,
                                color = pal.textPrimary,
                                modifier = Modifier.size(18.dp),
                            )
                            Column {
                                Text(
                                    "Appearance",
                                    fontSize = 13.sp,
                                    fontWeight = FontWeight.Medium,
                                    color = pal.textPrimary,
                                )
                                Text(
                                    "Tap to cycle Auto, Dark, or Light.",
                                    fontSize = 11.sp,
                                    color = pal.textMuted,
                                )
                            }
                        }
                        Surface(
                            color = pal.accentSoft,
                            shape = CircleShape,
                        ) {
                            Text(
                                state.themeMode.label(),
                                color = pal.cyan,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.Medium,
                                maxLines = 1,
                                softWrap = false,
                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                            )
                        }
                    }
                }

                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .clickable { controller.toggleDnd() },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f).padding(end = 10.dp)) {
                            Text(
                                "Do Not Disturb",
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                                color = pal.textPrimary,
                            )
                            Text(
                                "Mute incoming file and text offers without stopping service.",
                                fontSize = 11.sp,
                                color = pal.textMuted,
                            )
                        }
                        Surface(
                            color = if (state.dnd) pal.onlineSoft else pal.track,
                            shape = CircleShape,
                        ) {
                            Text(
                                if (state.dnd) "On" else "Off",
                                color = if (state.dnd) pal.online else pal.textMuted,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.Medium,
                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                            )
                        }
                    }
                }

                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .clickable { controller.cycleReceiveMode() },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f).padding(end = 10.dp)) {
                            Text(
                                "Nearby visibility",
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                                color = pal.textPrimary,
                            )
                            Text(
                                "Tap to cycle Everyone, 10 min, or Paired only. Unpaired transfers always ask first.",
                                fontSize = 11.sp,
                                color = pal.textMuted,
                            )
                        }
                        Surface(
                            color = pal.accentSoft,
                            shape = CircleShape,
                        ) {
                            Text(
                                state.receiveMode.label(),
                                color = pal.cyan,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.Medium,
                                maxLines = 1,
                                softWrap = false,
                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                            )
                        }
                    }
                }

                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .clickable { controller.cycleOrganizeMode() },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f).padding(end = 10.dp)) {
                            Text(
                                "Organize downloads",
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                                color = pal.textPrimary,
                            )
                            Text(
                                "Tap to cycle Flat, By device, or By date.",
                                fontSize = 11.sp,
                                color = pal.textMuted,
                            )
                        }
                        Surface(
                            color = pal.accentSoft,
                            shape = CircleShape,
                        ) {
                            Text(
                                state.organizeMode.label(),
                                color = pal.cyan,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.Medium,
                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                            )
                        }
                    }
                }

                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .clickable { controller.cycleAdvertiseIp() },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f).padding(end = 10.dp)) {
                            Text(
                                "Network interface (QR / VPN)",
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                                color = pal.textPrimary,
                            )
                            Text(
                                "Tap to cycle Auto (LAN), Wi-Fi, or VPN (Tailscale/WireGuard).",
                                fontSize = 11.sp,
                                color = pal.textMuted,
                            )
                        }
                        Surface(
                            color = pal.accentSoft,
                            shape = CircleShape,
                        ) {
                            Text(
                                advertiseLabel,
                                color = pal.cyan,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.Medium,
                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                            )
                        }
                    }
                }

                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f).padding(end = 10.dp)) {
                            Text(
                                "Auto-check for updates",
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                                color = pal.textPrimary,
                            )
                            Text(
                                "Turn off for strictly LAN-only use.",
                                fontSize = 11.sp,
                                color = pal.textMuted,
                            )
                        }
                        Switch(
                            checked = state.autoCheckUpdates,
                            onCheckedChange = { controller.setAutoCheckUpdates(it) },
                            colors = SwitchDefaults.colors(
                                checkedThumbColor = Color.White,
                                checkedTrackColor = pal.accent,
                                uncheckedTrackColor = pal.track,
                            ),
                        )
                    }
                }

                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .clickable {
                            showUpdateSheet = false
                            showLegalSheet = true
                        },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f).padding(end = 10.dp)) {
                            Text(
                                "Licenses & copyright",
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                                color = pal.textPrimary,
                            )
                            Text(
                                "Copyright (C) 2026-2027 Jeremy Aliparo. View GPLv3 and third-party notices.",
                                fontSize = 11.sp,
                                color = pal.textMuted,
                            )
                        }
                        Surface(
                            color = pal.accentSoft,
                            shape = CircleShape,
                        ) {
                            Text(
                                "GPLv3",
                                color = pal.cyan,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.Medium,
                                maxLines = 1,
                                softWrap = false,
                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                            )
                        }
                    }
                }

                when (upd) {
                    UpdateUiState.Idle -> {
                        Text(
                            "Checks GitHub Releases over HTTPS and verifies SHA-256 checksums before installing.",
                            fontSize = 12.sp,
                            color = pal.textSecondary,
                        )
                    }
                    UpdateUiState.Checking -> {
                        Text(
                            "Checking GitHub Releases…",
                            fontSize = 12.sp,
                            color = pal.textSecondary,
                        )
                    }
                    is UpdateUiState.UpToDate -> {
                        Text(
                            "You are up to date (latest: v${upd.latestVersion}).",
                            fontSize = 12.sp,
                            color = pal.online,
                        )
                    }
                    is UpdateUiState.Available -> {
                        Surface(
                            color = pal.subtle,
                            shape = RoundedCornerShape(14.dp),
                            border = BorderStroke(1.dp, pal.borderSubtle),
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Column(
                                modifier = Modifier.padding(12.dp),
                                verticalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Text(
                                    "v${upd.info.versionLabel} · ${upd.info.assetName} (${fmtBytes(upd.info.assetSize.coerceAtLeast(0L).toULong())})",
                                    fontSize = 12.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    color = pal.cyan,
                                )
                                Text(
                                    upd.info.notes.ifBlank { "No release notes provided." },
                                    fontSize = 12.sp,
                                    color = pal.textSecondary,
                                    maxLines = 8,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                        if (activeTransfers.isNotEmpty()) {
                            Text(
                                "Wait for active transfers to finish before installing.",
                                fontSize = 11.sp,
                                color = pal.warning,
                            )
                        }
                    }
                    is UpdateUiState.Downloading -> {
                        val frac = if (upd.totalBytes > 0L) {
                            (upd.downloadedBytes.toFloat() / upd.totalBytes.toFloat()).coerceIn(0f, 1f)
                        } else {
                            0f
                        }
                        Text(
                            "Downloading v${upd.info.versionLabel}… ${fmtBytes(upd.downloadedBytes.coerceAtLeast(0L).toULong())} / ${fmtBytes(upd.totalBytes.coerceAtLeast(0L).toULong())} (${(frac * 100f).toInt()}%)",
                            fontSize = 12.sp,
                            fontFamily = FontFamily.Monospace,
                            color = pal.textPrimary,
                        )
                        LinearProgressIndicator(
                            progress = { frac },
                            modifier = Modifier.fillMaxWidth().height(6.dp).clip(CircleShape),
                            color = pal.accent,
                            trackColor = pal.track,
                        )
                    }
                    is UpdateUiState.ReadyToInstall -> {
                        Text(
                            "Verified v${upd.info.versionLabel} APK is ready to install.",
                            fontSize = 12.sp,
                            color = pal.online,
                        )
                        if (activeTransfers.isNotEmpty()) {
                            Text(
                                "Wait for active transfers to finish before installing.",
                                fontSize = 11.sp,
                                color = pal.warning,
                            )
                        }
                    }
                    is UpdateUiState.Error -> {
                        Text(
                            upd.message,
                            fontSize = 12.sp,
                            color = pal.danger,
                        )
                    }
                }

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    OutlinedButton(
                        onClick = { openGitHubReleasePage(context, releaseUrl) },
                        modifier = Modifier.weight(1f).height(44.dp),
                        shape = CircleShape,
                        border = BorderStroke(1.dp, pal.borderStrong),
                    ) {
                        Text("Releases", color = pal.textPrimary)
                    }
                    when (upd) {
                        is UpdateUiState.Available -> {
                            Button(
                                onClick = { controller.downloadUpdate(upd.info, currentVersion) },
                                enabled = activeTransfers.isEmpty(),
                                modifier = Modifier.weight(1f).height(44.dp),
                                shape = CircleShape,
                                colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                            ) {
                                Text("Download & Install", fontWeight = FontWeight.Medium, maxLines = 1)
                            }
                        }
                        is UpdateUiState.ReadyToInstall -> {
                            Button(
                                onClick = { tryLaunchInstaller(upd.apkPath) },
                                enabled = activeTransfers.isEmpty(),
                                modifier = Modifier.weight(1f).height(44.dp),
                                shape = CircleShape,
                                colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                            ) {
                                Text("Install APK", fontWeight = FontWeight.Medium)
                            }
                        }
                        else -> {
                            Button(
                                onClick = { controller.checkForUpdatesManual(currentVersion) },
                                enabled = !isBusy,
                                modifier = Modifier.weight(1f).height(44.dp),
                                shape = CircleShape,
                                colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                            ) {
                                Text(if (isBusy) "Checking…" else "Check now", fontWeight = FontWeight.Medium)
                            }
                        }
                    }
                }
            }
        }
    }

    // Licenses & Copyright ModalBottomSheet (reads bundled legal/ APK assets)
    if (showLegalSheet) {
        val legalText = remember(legalTab, context) {
            runCatching {
                if (legalTab == 0) {
                    val notice = context.assets.open("legal/NOTICE").bufferedReader().use { it.readText() }
                    val gpl = context.assets.open("legal/LICENSE").bufferedReader().use { it.readText() }
                    "$notice\n\n$gpl"
                } else {
                    context.assets.open("legal/THIRD_PARTY_LICENSES.txt").bufferedReader().use { it.readText() }
                }
            }.getOrElse {
                "Copyright (C) 2026-2027 Jeremy Aliparo\nLicensed under GPL-3.0-or-later.\n\nSee LICENSE, NOTICE, and THIRD_PARTY_LICENSES.txt in the source repository."
            }
        }
        ModalBottomSheet(
            onDismissRequest = { showLegalSheet = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = pal.elevated,
            contentColor = pal.textPrimary,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 20.dp)
                    .padding(bottom = 28.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text(
                    "Licenses & copyright",
                    fontSize = 18.sp,
                    fontWeight = FontWeight.SemiBold,
                    color = pal.textPrimary,
                )
                Text(
                    "Copyright (C) 2026-2027 Jeremy Aliparo · GPL-3.0-or-later",
                    fontSize = 11.sp,
                    fontFamily = FontFamily.Monospace,
                    color = pal.textMuted,
                )
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Surface(
                        shape = CircleShape,
                        color = if (legalTab == 0) pal.accentSoft else pal.subtle,
                        border = BorderStroke(1.dp, if (legalTab == 0) pal.accent else pal.borderSubtle),
                        modifier = Modifier
                            .clip(CircleShape)
                            .clickable { legalTab = 0 },
                    ) {
                        Text(
                            "Notice & GPLv3",
                            color = if (legalTab == 0) pal.cyan else pal.textSecondary,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.Medium,
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                        )
                    }
                    Surface(
                        shape = CircleShape,
                        color = if (legalTab == 1) pal.accentSoft else pal.subtle,
                        border = BorderStroke(1.dp, if (legalTab == 1) pal.accent else pal.borderSubtle),
                        modifier = Modifier
                            .clip(CircleShape)
                            .clickable { legalTab = 1 },
                    ) {
                        Text(
                            "Third-Party Licenses",
                            color = if (legalTab == 1) pal.cyan else pal.textSecondary,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.Medium,
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                        )
                    }
                }
                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(340.dp),
                ) {
                    Column(
                        modifier = Modifier
                            .fillMaxSize()
                            .verticalScroll(rememberScrollState())
                            .padding(12.dp),
                    ) {
                        Text(
                            legalText.take(24000),
                            fontSize = 10.sp,
                            fontFamily = FontFamily.Monospace,
                            color = pal.textSecondary,
                        )
                        if (legalText.length > 24000) {
                            Spacer(Modifier.height(8.dp))
                            Text(
                                "Truncated in preview. Full notices are bundled in assets/legal/THIRD_PARTY_LICENSES.txt.",
                                fontSize = 10.sp,
                                color = pal.textMuted,
                            )
                        }
                    }
                }
                Button(
                    onClick = { showLegalSheet = false },
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    shape = CircleShape,
                    colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                ) {
                    Text("Close", fontWeight = FontWeight.Medium)
                }
            }
        }
    }

    // Install Unknown Apps Permission Dialog (Android 8+)
    if (showUnknownSourcesDialog) {
        AlertDialog(
            onDismissRequest = { showUnknownSourcesDialog = false },
            containerColor = pal.elevated,
            titleContentColor = pal.textPrimary,
            textContentColor = pal.textSecondary,
            title = { Text("Allow app installs") },
            text = {
                Text(
                    "To install verified updates directly, allow aerodrop to install unknown apps in Android settings.",
                )
            },
            confirmButton = {
                Button(
                    onClick = {
                        showUnknownSourcesDialog = false
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                            val intent = Intent(
                                Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                                Uri.parse("package:${context.packageName}"),
                            )
                            runCatching { unknownSourcesLauncher.launch(intent) }
                                .onFailure { context.toast("Could not open install settings") }
                        }
                    },
                    shape = CircleShape,
                    colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                ) {
                    Text("Open settings")
                }
            },
            dismissButton = {
                TextButton(onClick = { showUnknownSourcesDialog = false }) {
                    Text("Cancel", color = pal.textMuted)
                }
            },
        )
    }

    // Rename Own Device Dialog
    if (showRenameDialog) {
        val trimmedLen = renameDraft.trim().length
        AlertDialog(
            onDismissRequest = { showRenameDialog = false },
            containerColor = pal.elevated,
            titleContentColor = pal.textPrimary,
            textContentColor = pal.textSecondary,
            title = { Text("Rename this device") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        "Updates immediately on LAN and syncs to paired devices.",
                        fontSize = 12.sp,
                        color = pal.textMuted,
                    )
                    OutlinedTextField(
                        value = renameDraft,
                        onValueChange = { if (it.length <= 48) renameDraft = it },
                        singleLine = true,
                        label = { Text("Device name") },
                        supportingText = { Text("${renameDraft.length} / 48") },
                        modifier = Modifier.fillMaxWidth(),
                    )
                    TextButton(
                        onClick = { renameDraft = Build.MODEL ?: "Android phone" },
                        contentPadding = PaddingValues(0.dp),
                    ) {
                        Text("Reset to ${Build.MODEL ?: "default"}", color = pal.accent, fontSize = 12.sp)
                    }
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        if (controller.setDeviceName(renameDraft)) {
                            showRenameDialog = false
                        }
                    },
                    enabled = trimmedLen > 0,
                    shape = CircleShape,
                    colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                ) {
                    Text("Save")
                }
            },
            dismissButton = {
                TextButton(onClick = { showRenameDialog = false }) {
                    Text("Cancel", color = pal.textMuted)
                }
            },
        )
    }

    // Forget Device Confirmation Dialog
    forgetCandidate?.let { (devId, devName) ->
        AlertDialog(
            onDismissRequest = { forgetCandidate = null },
            containerColor = pal.elevated,
            titleContentColor = pal.textPrimary,
            textContentColor = pal.textSecondary,
            title = { Text("Forget $devName?") },
            text = { Text("You'll need to scan a QR code again before transferring files with $devName.") },
            confirmButton = {
                Button(
                    onClick = {
                        controller.removeTrusted(devId)
                        forgetCandidate = null
                    },
                    colors = ButtonDefaults.buttonColors(containerColor = pal.danger, contentColor = Color.White),
                    shape = CircleShape,
                ) {
                    Text("Forget")
                }
            },
            dismissButton = {
                TextButton(onClick = { forgetCandidate = null }) {
                    Text("Cancel", color = pal.textMuted)
                }
            },
        )
    }

    // Device Options Dialog (Manual IP + Auto-copy received text)
    manualIpTarget?.let { (devId, devName, _) ->
        val trustedDev = state.trusted.firstOrNull { it.deviceId == devId }
        val autoCopyOn = trustedDev?.autoCopyText == true
        AlertDialog(
            onDismissRequest = {
                manualIpTarget = null
                manualIpError = null
            },
            containerColor = pal.elevated,
            titleContentColor = pal.textPrimary,
            textContentColor = pal.textSecondary,
            title = { Text("Options for $devName") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Text(
                        "Tailscale, WireGuard, or cross-subnet IP (port defaults to 47820).",
                        fontSize = 12.sp,
                        color = pal.textMuted,
                    )
                    OutlinedTextField(
                        value = manualIpDraft,
                        onValueChange = {
                            manualIpDraft = it
                            manualIpError = null
                        },
                        singleLine = true,
                        isError = manualIpError != null,
                        placeholder = { Text("100.64.0.5 or 192.168.1.42:47820") },
                        modifier = Modifier.fillMaxWidth(),
                    )
                    manualIpError?.let { err ->
                        Text(err, color = pal.danger, fontSize = 12.sp)
                    }
                    Surface(
                        color = pal.subtle,
                        shape = RoundedCornerShape(12.dp),
                        border = BorderStroke(1.dp, pal.borderSubtle),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Row(
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Column(modifier = Modifier.weight(1f).padding(end = 8.dp)) {
                                Text(
                                    "Auto-copy received text",
                                    fontSize = 12.sp,
                                    fontWeight = FontWeight.Medium,
                                    color = pal.textPrimary,
                                )
                                Text(
                                    "Skips private keys and sensitive secrets.",
                                    fontSize = 11.sp,
                                    color = pal.textMuted,
                                )
                            }
                            Switch(
                                checked = autoCopyOn,
                                onCheckedChange = { controller.setPeerAutoCopyText(devId, it) },
                                colors = SwitchDefaults.colors(
                                    checkedThumbColor = Color.White,
                                    checkedTrackColor = pal.accent,
                                    uncheckedTrackColor = pal.track,
                                ),
                            )
                        }
                    }
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        val err = controller.setPeerManualAddr(devId, manualIpDraft)
                        if (err == null) {
                            manualIpTarget = null
                            manualIpError = null
                        } else {
                            manualIpError = err
                        }
                    },
                    shape = CircleShape,
                    colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                ) {
                    Text("Save")
                }
            },
            dismissButton = {
                Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                    TextButton(onClick = {
                        val err = controller.setPeerManualAddr(devId, null)
                        if (err == null) {
                            manualIpTarget = null
                            manualIpError = null
                        } else {
                            manualIpError = err
                        }
                    }) {
                        Text("Clear", color = pal.textSecondary)
                    }
                    TextButton(onClick = {
                        manualIpTarget = null
                        manualIpError = null
                    }) {
                        Text("Cancel", color = pal.textMuted)
                    }
                }
            },
        )
    }

    // Send Text or Link Dialog
    textTarget?.let { (devId, devName) ->
        AlertDialog(
            onDismissRequest = { textTarget = null },
            containerColor = pal.elevated,
            titleContentColor = pal.textPrimary,
            textContentColor = pal.textSecondary,
            title = { Text("Send text to $devName") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedTextField(
                        value = textDraft,
                        onValueChange = { textDraft = it },
                        placeholder = { Text("Paste a link or type a note…") },
                        minLines = 3,
                        maxLines = 6,
                        modifier = Modifier.fillMaxWidth(),
                    )
                    TextButton(
                        onClick = {
                            val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                            val clip = cm.primaryClip?.getItemAt(0)?.coerceToText(context)?.toString()
                            if (!clip.isNullOrBlank()) {
                                textDraft = clip
                            } else {
                                context.toast("Clipboard is empty")
                            }
                        },
                        contentPadding = PaddingValues(0.dp),
                    ) {
                        Text("Paste from clipboard", color = pal.accent, fontSize = 12.sp)
                    }
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        val payload = textDraft
                        textTarget = null
                        textDraft = ""
                        controller.sendTextAsync(devId, payload)
                    },
                    enabled = textDraft.isNotBlank(),
                    shape = CircleShape,
                    colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                ) {
                    Text("Send")
                }
            },
            dismissButton = {
                TextButton(onClick = { textTarget = null }) {
                    Text("Cancel", color = pal.textMuted)
                }
            },
        )
    }

    // Incoming Text Offer ModalBottomSheet with 60 s countdown ring
    state.textOffer?.let { offer ->
        var nowMs by remember(offer.transferId) { mutableLongStateOf(System.currentTimeMillis()) }
        var alwaysAuto by remember(offer.transferId) { mutableStateOf(false) }

        LaunchedEffect(offer.transferId) {
            while (true) {
                nowMs = System.currentTimeMillis()
                val elapsed = ((nowMs - offer.receivedAtMs) / 1000L).coerceAtLeast(0L)
                if (elapsed >= 60L) {
                    controller.dismissExpiredTextOffer(offer.transferId)
                    break
                }
                delay(250L)
            }
        }

        val remSecs = (60L - ((nowMs - offer.receivedAtMs) / 1000L)).coerceIn(0L, 60L)
        ModalBottomSheet(
            onDismissRequest = { controller.respondOffer(offer.transferId, false) },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = pal.elevated,
            contentColor = pal.textPrimary,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 20.dp)
                    .padding(bottom = 28.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        modifier = Modifier.weight(1f),
                    ) {
                        Text(
                            "Text from ${offer.fromName}",
                            fontSize = 17.sp,
                            fontWeight = FontWeight.SemiBold,
                            color = pal.textPrimary,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        if (!offer.isPaired) {
                            Surface(
                                color = pal.accentSoft,
                                shape = CircleShape,
                            ) {
                                Text(
                                    "Nearby",
                                    color = pal.warning,
                                    fontSize = 10.sp,
                                    fontWeight = FontWeight.Medium,
                                    modifier = Modifier.padding(horizontal = 8.dp, vertical = 2.dp),
                                )
                            }
                        }
                    }
                    Text(
                        if (!offer.isPaired && offer.verificationCode != null) {
                            "Code ${offer.verificationCode} · ${fmtBytes(offer.byteLen)} · ${remSecs}s"
                        } else {
                            "${fmtBytes(offer.byteLen)} · ${remSecs}s"
                        },
                        fontSize = 11.sp,
                        fontFamily = FontFamily.Monospace,
                        color = pal.textMuted,
                    )
                }
                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(
                        offer.preview,
                        fontSize = 13.sp,
                        color = pal.textPrimary,
                        maxLines = 6,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.padding(12.dp),
                    )
                }
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Switch(
                        checked = alwaysAuto,
                        onCheckedChange = { alwaysAuto = it },
                        colors = SwitchDefaults.colors(
                            checkedThumbColor = Color.White,
                            checkedTrackColor = pal.accent,
                            uncheckedTrackColor = pal.track,
                        ),
                    )
                    Text(
                        if (offer.isPaired) {
                            "Always auto-accept from ${offer.fromName}"
                        } else {
                            "Trust & pair ${offer.fromName}"
                        },
                        fontSize = 12.sp,
                        color = pal.textSecondary,
                    )
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    OutlinedButton(
                        onClick = { controller.respondOffer(offer.transferId, false) },
                        modifier = Modifier.weight(1f).height(44.dp),
                        shape = CircleShape,
                        border = BorderStroke(1.dp, pal.borderStrong),
                    ) {
                        Text("Decline", color = pal.textPrimary)
                    }
                    Button(
                        onClick = {
                            controller.respondOffer(
                                offer.transferId,
                                true,
                                alwaysAutoAcceptDeviceId = if (offer.isPaired && alwaysAuto) offer.fromDeviceId else null,
                                trustPeer = !offer.isPaired && alwaysAuto,
                            )
                        },
                        modifier = Modifier.weight(1f).height(44.dp),
                        shape = CircleShape,
                        colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                    ) {
                        Text("Accept", fontWeight = FontWeight.Medium)
                    }
                }
            }
        }
    }

    // Incoming Offer ModalBottomSheet with live 60 s countdown ring
    state.offer?.let { offer ->
        var nowMs by remember(offer.transferId) { mutableLongStateOf(System.currentTimeMillis()) }
        var alwaysAuto by remember(offer.transferId) { mutableStateOf(false) }

        LaunchedEffect(offer.transferId) {
            while (true) {
                nowMs = System.currentTimeMillis()
                val elapsed = ((nowMs - offer.receivedAtMs) / 1000L).coerceAtLeast(0L)
                if (elapsed >= 60L) {
                    controller.dismissExpiredOffer(offer.transferId)
                    break
                }
                delay(250L)
            }
        }

        val remSecs = (60L - ((nowMs - offer.receivedAtMs) / 1000L)).coerceIn(0L, 60L)
        val remFrac = (1f - (nowMs - offer.receivedAtMs).toFloat() / 60_000f).coerceIn(0f, 1f)
        val ringColor = if (remSecs <= 15L) pal.warning else pal.accent

        ModalBottomSheet(
            onDismissRequest = { controller.respondOffer(offer.transferId, false) },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = pal.elevated,
            contentColor = pal.textPrimary,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 20.dp)
                    .padding(bottom = 28.dp),
                verticalArrangement = Arrangement.spacedBy(14.dp),
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Box(modifier = Modifier.size(48.dp), contentAlignment = Alignment.Center) {
                        Canvas(modifier = Modifier.fillMaxSize()) {
                            drawCircle(
                                color = pal.track,
                                style = Stroke(width = 4.dp.toPx()),
                            )
                            drawArc(
                                color = ringColor,
                                startAngle = -90f,
                                sweepAngle = 360f * remFrac,
                                useCenter = false,
                                style = Stroke(width = 4.dp.toPx(), cap = StrokeCap.Round),
                            )
                        }
                        Text(
                            "${remSecs}s",
                            fontSize = 11.sp,
                            fontWeight = FontWeight.SemiBold,
                            fontFamily = FontFamily.Monospace,
                            color = pal.textPrimary,
                        )
                    }
                    Column(modifier = Modifier.weight(1f)) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Text(
                                "Incoming from ${offer.fromName}",
                                fontSize = 16.sp,
                                fontWeight = FontWeight.SemiBold,
                                color = pal.textPrimary,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                                modifier = Modifier.weight(1f, fill = false),
                            )
                            if (!offer.isPaired) {
                                Surface(
                                    color = pal.accentSoft,
                                    shape = CircleShape,
                                ) {
                                    Text(
                                        "Nearby",
                                        color = pal.warning,
                                        fontSize = 10.sp,
                                        fontWeight = FontWeight.Medium,
                                        modifier = Modifier.padding(horizontal = 8.dp, vertical = 2.dp),
                                    )
                                }
                            }
                            if (state.pendingOffers.isNotEmpty()) {
                                Surface(
                                    color = pal.accentSoft,
                                    shape = CircleShape,
                                ) {
                                    Text(
                                        "+${state.pendingOffers.size} waiting",
                                        color = pal.cyan,
                                        fontSize = 10.sp,
                                        fontWeight = FontWeight.Medium,
                                        modifier = Modifier.padding(horizontal = 8.dp, vertical = 2.dp),
                                    )
                                }
                            }
                        }
                        Text(
                            if (!offer.isPaired && offer.verificationCode != null) {
                                "${offer.entries.size} item(s) · ${fmtBytes(offer.totalBytes)} · Code ${offer.verificationCode}"
                            } else {
                                "${offer.entries.size} item(s) · ${fmtBytes(offer.totalBytes)}"
                            },
                            fontSize = 12.sp,
                            fontFamily = FontFamily.Monospace,
                            color = pal.textMuted,
                        )
                    }
                }

                Surface(
                    color = pal.subtle,
                    shape = RoundedCornerShape(14.dp),
                    border = BorderStroke(1.dp, pal.borderSubtle),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(
                        modifier = Modifier.padding(12.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        offer.entries.take(6).forEach { e ->
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Text(
                                    e.relPath,
                                    fontSize = 12.sp,
                                    color = pal.textPrimary,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                    modifier = Modifier.weight(1f),
                                )
                                if (!e.isDir) {
                                    Text(
                                        fmtBytes(e.size),
                                        fontSize = 11.sp,
                                        fontFamily = FontFamily.Monospace,
                                        color = pal.textMuted,
                                    )
                                }
                            }
                        }
                        if (offer.entries.size > 6) {
                            Text(
                                "+ ${offer.entries.size - 6} more item(s)",
                                fontSize = 11.sp,
                                color = pal.textMuted,
                            )
                        }
                    }
                }

                val freeBytes = remember(offer.transferId) {
                    runCatching {
                        StatFs(Environment.getExternalStorageDirectory().path).availableBytes
                    }.getOrNull()
                }
                val hasExec = remember(offer.transferId) {
                    offer.entries.any { !it.isDir && isExecutableOrScript(it.relPath) }
                }
                if (freeBytes != null) {
                    val lowSpace = offer.totalBytes > freeBytes.coerceAtLeast(0L).toULong()
                    Surface(
                        color = pal.subtle,
                        shape = RoundedCornerShape(10.dp),
                        border = BorderStroke(1.dp, if (lowSpace) pal.danger else pal.borderSubtle),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(
                            if (lowSpace) {
                                "Low storage: ${fmtBytes(freeBytes.coerceAtLeast(0L).toULong())} free (${fmtBytes(offer.totalBytes)} incoming)"
                            } else {
                                "Storage available: ${fmtBytes(freeBytes.coerceAtLeast(0L).toULong())} free"
                            },
                            fontSize = 11.sp,
                            color = if (lowSpace) pal.danger else pal.textMuted,
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 7.dp),
                        )
                    }
                }
                if (hasExec) {
                    Surface(
                        color = pal.subtle,
                        shape = RoundedCornerShape(10.dp),
                        border = BorderStroke(1.dp, pal.warning),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(
                            "Contains executable, script, or APK file(s). Only accept from trusted senders.",
                            fontSize = 11.sp,
                            fontWeight = FontWeight.Medium,
                            color = pal.warning,
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 7.dp),
                        )
                    }
                }

                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Switch(
                        checked = alwaysAuto,
                        onCheckedChange = { alwaysAuto = it },
                        colors = SwitchDefaults.colors(
                            checkedThumbColor = Color.White,
                            checkedTrackColor = pal.accent,
                            uncheckedTrackColor = pal.track,
                        ),
                    )
                    Text(
                        if (offer.isPaired) {
                            "Always auto-accept from ${offer.fromName}"
                        } else {
                            "Trust & pair ${offer.fromName}"
                        },
                        fontSize = 12.sp,
                        color = pal.textSecondary,
                    )
                }

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    OutlinedButton(
                        onClick = { controller.respondOffer(offer.transferId, false) },
                        modifier = Modifier.weight(1f).height(44.dp),
                        shape = CircleShape,
                        border = BorderStroke(1.dp, pal.borderStrong),
                    ) {
                        Text("Decline", color = pal.textPrimary)
                    }
                    Button(
                        onClick = {
                            controller.respondOffer(
                                offer.transferId,
                                true,
                                alwaysAutoAcceptDeviceId = if (offer.isPaired && alwaysAuto) offer.fromDeviceId else null,
                                trustPeer = !offer.isPaired && alwaysAuto,
                            )
                        },
                        modifier = Modifier.weight(1f).height(44.dp),
                        shape = CircleShape,
                        colors = ButtonDefaults.buttonColors(containerColor = pal.accent, contentColor = Color.White),
                    ) {
                        Text("Accept", fontWeight = FontWeight.Medium)
                    }
                }
            }
        }
    }
}

private fun openExternalHttpUrl(context: Context, url: String) {
    val lower = url.lowercase(Locale.US)
    if (!(lower.startsWith("https://") || lower.startsWith("http://"))) return
    runCatching {
        context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
    }.onFailure {
        context.toast("Could not open link")
    }
}

private fun openGitHubReleasePage(context: Context, url: String) {
    if (!url.startsWith("https://github.com/")) return
    runCatching {
        context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
    }.onFailure {
        context.toast("Could not open browser")
    }
}

@Composable
private fun ActiveTransferCard(
    t: UiTransfer,
    pal: AeroPalette,
    onCancel: () -> Unit,
) {
    var now by remember(t.id) { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(t.id) {
        while (true) {
            delay(1000L)
            now = System.currentTimeMillis()
        }
    }
    val animatedFrac by animateFloatAsState(
        targetValue = t.fraction,
        animationSpec = spring(dampingRatio = 0.85f, stiffness = Spring.StiffnessLow),
        label = "transfer-progress",
    )
    val speed = t.speedMbps(now)
    val etaLabel = t.etaSecs(now)?.let {
        if (it >= 1.0) String.format(Locale.US, "%.0fs left", it) else "Finishing…"
    } ?: "Calculating…"

    Surface(
        shape = RoundedCornerShape(20.dp),
        color = pal.surface,
        border = BorderStroke(1.dp, pal.borderStrong),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        "${if (t.incoming) "↓ Receiving from " else "↑ Sending to "}${t.target}",
                        color = pal.textPrimary,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (!t.incoming && t.verificationCode != null && t.bytes == 0uL) {
                        Text(
                            "Waiting for accept · Code ${t.verificationCode}",
                            color = pal.warning,
                            fontSize = 11.sp,
                            fontFamily = FontFamily.Monospace,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    } else if (t.files.isNotEmpty()) {
                        Text(
                            summarizeFiles(t.files),
                            color = pal.textMuted,
                            fontSize = 11.sp,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                Text(
                    String.format(Locale.US, "%.1f MB/s", speed),
                    color = pal.cyan,
                    fontSize = 13.sp,
                    fontWeight = FontWeight.SemiBold,
                    fontFamily = FontFamily.Monospace,
                )
            }

            // Smooth spring-interpolated cobalt -> cyan progress bar
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(8.dp)
                    .clip(CircleShape)
                    .background(pal.track),
            ) {
                Box(
                    modifier = Modifier
                        .fillMaxWidth(animatedFrac.coerceIn(0f, 1f))
                        .height(8.dp)
                        .clip(CircleShape)
                        .background(Brush.horizontalGradient(listOf(pal.accent, pal.cyan))),
                )
            }

            SparklineCanvas(
                samples = t.sparkSamples,
                lineColor = pal.cyan,
                fillColor = pal.cyan.copy(alpha = 0.25f),
                modifier = Modifier
                    .fillMaxWidth()
                    .height(40.dp)
                    .clip(RoundedCornerShape(10.dp))
                    .background(pal.canvas),
            )

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column {
                    Text(
                        "${fmtBytes(t.bytes)} / ${fmtBytes(t.total)} (${(t.fraction * 100).toInt()}%)",
                        color = pal.textMuted,
                        fontSize = 11.sp,
                        fontFamily = FontFamily.Monospace,
                    )
                    Text(
                        etaLabel,
                        color = pal.textMuted,
                        fontSize = 11.sp,
                        fontFamily = FontFamily.Monospace,
                    )
                }
                Surface(
                    shape = CircleShape,
                    color = pal.dangerSoft,
                    modifier = Modifier.clickable { onCancel() },
                ) {
                    Text(
                        "Cancel",
                        color = pal.danger,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Medium,
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                    )
                }
            }
        }
    }
}
