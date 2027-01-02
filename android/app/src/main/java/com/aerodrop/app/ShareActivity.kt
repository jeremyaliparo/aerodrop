package com.aerodrop.app

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.OpenableColumns
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.pm.ShortcutManagerCompat
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext

class ShareActivity : ComponentActivity() {
    @OptIn(ExperimentalMaterial3Api::class)
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val controller = (application as AerodropApp).controller
        controller.ensureStarted()
        TransferService.start(this)

        val uris = extractUris(intent)
        val sharedText = if (uris.isEmpty() && intent.action == Intent.ACTION_SEND) {
            intent.getStringExtra(Intent.EXTRA_TEXT)?.takeIf { it.isNotBlank() }
        } else {
            null
        }
        if (uris.isEmpty() && sharedText == null) {
            toast("Nothing to share")
            finish()
            return
        }

        val shortcutId = intent.getStringExtra(ShortcutManagerCompat.EXTRA_SHORTCUT_ID)
        val directTargetId = shortcutId
            ?.takeIf { it.startsWith("device_") }
            ?.removePrefix("device_")
            ?.takeIf { it.isNotBlank() }

        setContent {
            val state by controller.state.collectAsState()
            AerodropTheme(themeMode = state.themeMode) {
                val pal = LocalAeroPalette.current
                var sentToName by remember { mutableStateOf<String?>(null) }
                var sending by remember { mutableStateOf(false) }
                var directDispatched by remember { mutableStateOf(false) }
                var totalSize by remember { mutableStateOf(0uL) }

                LaunchedEffect(directTargetId, state.listeningAddr) {
                    if (directTargetId != null && !directDispatched && state.listeningAddr != null) {
                        directDispatched = true
                        sending = true
                        val targetName = state.trusted.firstOrNull { it.deviceId == directTargetId }?.name ?: "device"
                        if (sharedText != null) {
                            controller.sendTextAsync(directTargetId, sharedText) { ok ->
                                if (ok) {
                                    sentToName = targetName
                                } else {
                                    finish()
                                }
                            }
                        } else {
                            controller.sendUrisAsync(directTargetId, uris) { ok ->
                                if (ok) {
                                    sentToName = targetName
                                } else {
                                    finish()
                                }
                            }
                        }
                    }
                }

                LaunchedEffect(uris, sharedText) {
                    if (uris.isNotEmpty()) {
                        totalSize = withContext(Dispatchers.IO) { computeTotalSize(uris) }
                    } else if (sharedText != null) {
                        totalSize = sharedText.toByteArray(Charsets.UTF_8).size.toULong()
                    }
                }

                LaunchedEffect(sentToName) {
                    if (sentToName != null) {
                        delay(700L)
                        finish()
                    }
                }

                ModalBottomSheet(
                    onDismissRequest = { finish() },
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
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            SlipstreamMark(modifier = Modifier.size(34.dp))
                            Column(modifier = Modifier.weight(1f)) {
                                Text(
                                    "Send with aerodrop",
                                    fontSize = 17.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    color = pal.textPrimary,
                                )
                                val subtitle = if (sharedText != null) {
                                    "Text · ${fmtBytes(totalSize)} ready"
                                } else {
                                    val sizePart = if (totalSize > 0uL) " · ${fmtBytes(totalSize)}" else ""
                                    "${uris.size} item(s)$sizePart ready"
                                }
                                Text(
                                    subtitle,
                                    fontSize = 12.sp,
                                    fontFamily = FontFamily.Monospace,
                                    color = pal.textMuted,
                                )
                            }
                            Surface(
                                shape = CircleShape,
                                color = pal.subtle,
                                border = BorderStroke(1.dp, pal.borderSubtle),
                                modifier = Modifier
                                    .clip(CircleShape)
                                    .clickable(enabled = !state.refreshingPeers) {
                                        controller.refreshDevices()
                                    },
                            ) {
                                Row(
                                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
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
                                    )
                                }
                            }
                        }

                        if (sharedText != null) {
                            Surface(
                                color = pal.subtle,
                                shape = RoundedCornerShape(12.dp),
                                border = BorderStroke(1.dp, pal.borderSubtle),
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Text(
                                    sharedText.take(200),
                                    color = pal.textSecondary,
                                    fontSize = 12.sp,
                                    maxLines = 3,
                                    overflow = TextOverflow.Ellipsis,
                                    modifier = Modifier.padding(12.dp),
                                )
                            }
                        }

                        val trustedIds = remember(state.trusted) {
                            state.trusted.map { it.deviceId }.toSet()
                        }
                        val nearbyPeers = remember(state.peers, trustedIds) {
                            state.peers.filterNot { trustedIds.contains(it.deviceId) }
                        }

                        if (sentToName != null) {
                            Surface(
                                color = pal.onlineSoft,
                                shape = RoundedCornerShape(16.dp),
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                val label = if (sharedText != null) {
                                    "✓ Sending text to $sentToName"
                                } else {
                                    "✓ Sending ${uris.size} item(s) to $sentToName in background"
                                }
                                Text(
                                    label,
                                    color = pal.online,
                                    fontSize = 13.sp,
                                    fontWeight = FontWeight.Medium,
                                    modifier = Modifier.padding(16.dp),
                                )
                            }
                        } else if (state.trusted.isEmpty() && nearbyPeers.isEmpty()) {
                            Text(
                                "No devices found yet. Open aerodrop on your PC on the same Wi-Fi, then tap Refresh.",
                                fontSize = 13.sp,
                                color = pal.textMuted,
                                modifier = Modifier.padding(vertical = 8.dp),
                            )
                        } else {
                            // Sort online paired devices first, then show nearby unpaired Wi-Fi peers.
                            val sorted = state.trusted.sortedByDescending { state.onlineIds.contains(it.deviceId) }
                            sorted.forEach { dev ->
                                val online = state.onlineIds.contains(dev.deviceId)
                                Surface(
                                    shape = RoundedCornerShape(16.dp),
                                    color = pal.subtle,
                                    border = BorderStroke(1.dp, if (online) pal.borderStrong else pal.borderSubtle),
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .clickable(enabled = !sending) {
                                            sending = true
                                            if (sharedText != null) {
                                                controller.sendTextAsync(dev.deviceId, sharedText) { ok ->
                                                    if (ok) {
                                                        sentToName = dev.name
                                                    } else {
                                                        finish()
                                                    }
                                                }
                                            } else {
                                                controller.sendUrisAsync(dev.deviceId, uris) { ok ->
                                                    if (ok) {
                                                        sentToName = dev.name
                                                    } else {
                                                        finish()
                                                    }
                                                }
                                            }
                                        },
                                ) {
                                    Row(
                                        modifier = Modifier.padding(14.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                                    ) {
                                        Box(modifier = Modifier.size(38.dp)) {
                                            Box(
                                                modifier = Modifier
                                                    .size(38.dp)
                                                    .clip(RoundedCornerShape(11.dp))
                                                    .background(pal.accentSoft),
                                                contentAlignment = Alignment.Center,
                                            ) {
                                                LaptopGlyph(
                                                    color = if (online) pal.accent else pal.textMuted,
                                                    modifier = Modifier.size(18.dp),
                                                )
                                            }
                                            Box(
                                                modifier = Modifier
                                                    .size(11.dp)
                                                    .align(Alignment.BottomEnd)
                                                    .clip(CircleShape)
                                                    .background(pal.subtle)
                                                    .padding(2.dp)
                                                    .clip(CircleShape)
                                                    .background(if (online) pal.online else pal.textMuted),
                                            )
                                        }
                                        Column(modifier = Modifier.weight(1f)) {
                                            Text(
                                                dev.name,
                                                fontSize = 14.sp,
                                                fontWeight = FontWeight.SemiBold,
                                                color = pal.textPrimary,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                            Text(
                                                if (online) "Online · tap to send" else (dev.lastAddr ?: "Offline"),
                                                fontSize = 11.sp,
                                                fontFamily = FontFamily.Monospace,
                                                color = if (online) pal.online else pal.textMuted,
                                            )
                                        }
                                        Text(
                                            "Send →",
                                            color = pal.accent,
                                            fontSize = 13.sp,
                                            fontWeight = FontWeight.Medium,
                                        )
                                    }
                                }
                            }
                            if (nearbyPeers.isNotEmpty()) {
                                Text(
                                    "NEARBY ON WI-FI",
                                    color = pal.textMuted,
                                    fontSize = 10.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    letterSpacing = 0.8.sp,
                                    modifier = Modifier.padding(top = if (sorted.isNotEmpty()) 4.dp else 0.dp),
                                )
                                nearbyPeers.forEach { peer ->
                                    Surface(
                                        shape = RoundedCornerShape(16.dp),
                                        color = pal.subtle,
                                        border = BorderStroke(1.dp, pal.borderStrong),
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .clickable(enabled = !sending) {
                                                sending = true
                                                if (sharedText != null) {
                                                    controller.sendTextAsync(peer.deviceId, sharedText) { ok ->
                                                        if (ok) {
                                                            sentToName = peer.name
                                                        } else {
                                                            finish()
                                                        }
                                                    }
                                                } else {
                                                    controller.sendUrisAsync(peer.deviceId, uris) { ok ->
                                                        if (ok) {
                                                            sentToName = peer.name
                                                        } else {
                                                            finish()
                                                        }
                                                    }
                                                }
                                            },
                                    ) {
                                        Row(
                                            modifier = Modifier.padding(14.dp),
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                                        ) {
                                            Box(modifier = Modifier.size(38.dp)) {
                                                Box(
                                                    modifier = Modifier
                                                        .size(38.dp)
                                                        .clip(RoundedCornerShape(11.dp))
                                                        .background(pal.accentSoft),
                                                    contentAlignment = Alignment.Center,
                                                ) {
                                                    LaptopGlyph(
                                                        color = pal.accent,
                                                        modifier = Modifier.size(18.dp),
                                                    )
                                                }
                                                Box(
                                                    modifier = Modifier
                                                        .size(11.dp)
                                                        .align(Alignment.BottomEnd)
                                                        .clip(CircleShape)
                                                        .background(pal.subtle)
                                                        .padding(2.dp)
                                                        .clip(CircleShape)
                                                        .background(pal.online),
                                                )
                                            }
                                            Column(modifier = Modifier.weight(1f)) {
                                                Text(
                                                    peer.name,
                                                    fontSize = 14.sp,
                                                    fontWeight = FontWeight.SemiBold,
                                                    color = pal.textPrimary,
                                                    maxLines = 1,
                                                    overflow = TextOverflow.Ellipsis,
                                                )
                                                Text(
                                                    "Nearby · no pairing needed",
                                                    fontSize = 11.sp,
                                                    fontFamily = FontFamily.Monospace,
                                                    color = pal.online,
                                                )
                                            }
                                            Text(
                                                "Send →",
                                                color = pal.accent,
                                                fontSize = 13.sp,
                                                fontWeight = FontWeight.Medium,
                                            )
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    private fun computeTotalSize(uris: List<Uri>): ULong {
        var total = 0uL
        for (uri in uris) {
            runCatching {
                contentResolver.query(uri, arrayOf(OpenableColumns.SIZE), null, null, null)?.use { c ->
                    if (c.moveToFirst()) {
                        val idx = c.getColumnIndex(OpenableColumns.SIZE)
                        if (idx >= 0 && !c.isNull(idx)) {
                            val sz = c.getLong(idx)
                            if (sz > 0) total += sz.toULong()
                        }
                    }
                }
            }
        }
        return total
    }

    @Suppress("DEPRECATION")
    private fun extractUris(intent: Intent?): List<Uri> {
        if (intent == null) return emptyList()
        val out = mutableListOf<Uri>()
        when (intent.action) {
            Intent.ACTION_SEND -> {
                (intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM))?.let { out.add(it) }
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)?.let { out.addAll(it) }
            }
        }
        if (out.isEmpty()) {
            intent.clipData?.let { clip ->
                for (i in 0 until clip.itemCount) {
                    clip.getItemAt(i).uri?.let { out.add(it) }
                }
            }
        }
        return out
    }
}
