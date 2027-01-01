package com.aerodrop.app

import android.Manifest
import android.app.Activity
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.Card
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val controller = (application as AerodropApp).controller
        controller.ensureStarted()
        TransferService.start(this)
        setContent {
            AerodropTheme {
                MainScreen(controller)
            }
        }
    }
}

@Composable
fun AerodropTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = lightColorScheme(
            primary = Color(0xFF2563EB),
            background = Color(0xFFF7F7FA),
            surface = Color.White,
        ),
        content = content,
    )
}

@Suppress("DEPRECATION")
fun appVersionName(context: android.content.Context): String =
    context.packageManager.getPackageInfo(context.packageName, 0).versionName ?: ""

fun fmtBytes(n: ULong): String {
    val units = arrayOf("B", "KB", "MB", "GB", "TB")
    var v = n.toDouble()
    var i = 0
    while (v >= 1024.0 && i < units.lastIndex) {
        v /= 1024.0
        i++
    }
    return if (i == 0) "$n B" else String.format("%.1f %s", v, units[i])
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun MainScreen(controller: AerodropController) {
    val state by controller.state.collectAsState()
    val context = LocalContext.current
    val activity = context as? Activity
    var pendingDevice by remember { mutableStateOf<String?>(null) }

    val pickFiles = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments(),
    ) { uris: List<Uri> ->
        val target = pendingDevice
        if (target != null && uris.isNotEmpty()) {
            controller.sendUris(target, uris)
        }
        pendingDevice = null
    }

    val notifPermission = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { }

    LaunchedEffect(Unit) {
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS)
            != PackageManager.PERMISSION_GRANTED
        ) {
            notifPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    LaunchedEffect(state.toastAt) {
        state.toast?.let { msg ->
            Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
        }
    }

    Scaffold(
        topBar = {
            TopAppBar(title = {
                Column {
                    Text("aerodrop", style = MaterialTheme.typography.titleLarge)
                    Text(
                        "${Build.MODEL ?: "Android phone"} · v${appVersionName(context)}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            })
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .padding(16.dp)
                .verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            controller.localAddr()?.let { addr ->
                Text("Listening on $addr", color = MaterialTheme.colorScheme.onSurfaceVariant)
            }

            Card(shape = RoundedCornerShape(16.dp), modifier = Modifier.fillMaxWidth()) {
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("Pair a PC", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.Bold)
                    Text(
                        "Scan the QR code shown on your PC. Both devices must be on the same Wi-Fi.",
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Button(onClick = {
                        if (activity == null) return@Button
                        val scanner = GmsBarcodeScanning.getClient(activity)
                        scanner.startScan()
                            .addOnSuccessListener { barcode: Barcode ->
                                barcode.rawValue?.let { controller.pairWithUri(it) }
                                    ?: context.toast("No data in QR code")
                            }
                            .addOnFailureListener { e ->
                                context.toast("Scan failed: ${e.message}")
                            }
                            .addOnCanceledListener {
                                context.toast("Scan cancelled")
                            }
                    }) {
                        Text("Scan QR code")
                    }
                }
            }

            Card(shape = RoundedCornerShape(16.dp), modifier = Modifier.fillMaxWidth()) {
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("Devices", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.Bold)
                    if (state.trusted.isEmpty()) {
                        Text(
                            "No paired devices yet. Scan a PC's QR code above to pair.",
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    state.trusted.forEach { dev ->
                        val online = state.onlineIds.contains(dev.deviceId)
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Canvas(Modifier.size(12.dp)) {
                                drawCircle(
                                    color = if (online) Color(0xFF22A055) else Color(0xFF9A9AA5),
                                    radius = size.minDimension / 2,
                                )
                            }
                            Spacer(Modifier.size(8.dp))
                            Column(Modifier.weight(1f)) {
                                Text(dev.name, fontWeight = FontWeight.Bold)
                                Text(
                                    if (online) "Online" else "Offline",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                                Row(verticalAlignment = Alignment.CenterVertically) {
                                    Checkbox(
                                        checked = dev.autoAccept,
                                        onCheckedChange = { controller.setAutoAccept(dev.deviceId, it) },
                                    )
                                    Text(
                                        "Auto-accept",
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            }
                            Button(onClick = {
                                pendingDevice = dev.deviceId
                                pickFiles.launch(arrayOf("*/*"))
                            }) {
                                Text("Send files")
                            }
                        }
                    }
                }
            }

            Card(shape = RoundedCornerShape(16.dp), modifier = Modifier.fillMaxWidth()) {
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("Transfers", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.Bold)
                    if (state.transfers.isEmpty()) {
                        Text(
                            "No transfers yet. Files you send or receive show up here.",
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    val now = System.currentTimeMillis()
                    state.transfers.forEach { t ->
                        Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Text(
                                    "${if (t.incoming) "Receiving from" else "Sending to"} ${t.target}",
                                    modifier = Modifier.weight(1f),
                                    fontWeight = FontWeight.Bold,
                                )
                                val fin = t.finished
                                when {
                                    fin == null -> Text(
                                        String.format("%.0f%% · %.1f MB/s", t.fraction * 100, t.speedMbps(now)),
                                    )
                                    fin.first -> Text("Done", color = Color(0xFF1E8C3C))
                                    else -> Text(
                                        "Failed: ${fin.second}",
                                        color = MaterialTheme.colorScheme.error,
                                    )
                                }
                            }
                            LinearProgressIndicator(
                                progress = { t.fraction },
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .height(8.dp)
                                    .clip(RoundedCornerShape(4.dp)),
                            )
                            Text(
                                "${fmtBytes(t.bytes)} / ${fmtBytes(t.total)}" +
                                    (t.avgMbps?.let {
                                        " · ${String.format(java.util.Locale.US, "%.1f", it)} MB/s avg"
                                    } ?: ""),
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                }
            }
        }
    }

    state.offer?.let { offer ->
        AlertDialog(
            onDismissRequest = { },
            title = { Text("Incoming transfer from ${offer.fromName}") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text("${offer.entries.size} item(s) · ${fmtBytes(offer.totalBytes)}")
                    offer.entries.take(8).forEach { e -> Text("· ${e.relPath}") }
                    if (offer.entries.size > 8) {
                        Text("+${offer.entries.size - 8} more")
                    }
                }
            },
            confirmButton = {
                Button(onClick = { controller.respondOffer(offer.transferId, true) }) {
                    Text("Accept")
                }
            },
            dismissButton = {
                TextButton(onClick = { controller.respondOffer(offer.transferId, false) }) {
                    Text("Decline")
                }
            },
        )
    }
}
