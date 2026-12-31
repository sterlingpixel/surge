package dev.surge.app

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        startForegroundService(Intent(this, SurgeService::class.java))
        SurgeEngine.ensureStarted(this)

        val sharedUris = extractSharedUris(intent)
        setContent {
            MaterialTheme(colorScheme = darkColorScheme()) {
                Surface(modifier = Modifier.fillMaxSize()) {
                    SurgeHomeScreen(initialShared = sharedUris)
                }
            }
        }
    }

    private fun extractSharedUris(intent: Intent?): List<Uri> {
        if (intent == null) return emptyList()
        return when (intent.action) {
            Intent.ACTION_SEND -> listOfNotNull(parcelableUri(intent, Intent.EXTRA_STREAM))
            Intent.ACTION_SEND_MULTIPLE -> parcelableUriList(intent, Intent.EXTRA_STREAM)
            else -> emptyList()
        }
    }

    private fun parcelableUri(intent: Intent, key: String): Uri? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(key, Uri::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableExtra(key)
        }

    private fun parcelableUriList(intent: Intent, key: String): List<Uri> =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableArrayListExtra(key, Uri::class.java).orEmpty()
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableArrayListExtra<Uri>(key).orEmpty()
        }
}

@Composable
private fun SurgeHomeScreen(initialShared: List<Uri>) {
    val context = androidx.compose.ui.platform.LocalContext.current
    val name by SurgeEngine.deviceName.collectAsState()
    val id by SurgeEngine.deviceId.collectAsState()
    val peers by SurgeEngine.peers.collectAsState()
    val transfers by SurgeEngine.transfers.collectAsState()
    val offer by SurgeEngine.pendingOffer.collectAsState()

    var selectedTarget by remember { mutableStateOf<String?>(null) }
    var manualAddress by remember { mutableStateOf("") }
    var pendingShare by remember { mutableStateOf(initialShared) }

    val pickFilesLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments(),
    ) { uris ->
        val t = selectedTarget ?: return@rememberLauncherForActivityResult
        if (uris.isNotEmpty()) SurgeEngine.sendUris(context, t, uris)
    }

    val pickVideoLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocument(),
    ) { uri ->
        val t = selectedTarget ?: return@rememberLauncherForActivityResult
        if (uri != null) SurgeEngine.castMediaUri(context, t, uri)
    }

    val projectionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { res ->
        val t = selectedTarget ?: return@rememberLauncherForActivityResult
        if (res.resultCode == Activity.RESULT_OK && res.data != null) {
            context.startForegroundService(
                Intent(context, ScreenCaptureService::class.java).apply {
                    putExtra(ScreenCaptureService.EXTRA_TARGET, t)
                    putExtra(ScreenCaptureService.EXTRA_RESULT_CODE, res.resultCode)
                    putExtra(ScreenCaptureService.EXTRA_RESULT_DATA, res.data)
                },
            )
        }
    }

    // If launched from Android's system Share Sheet, send as soon as user taps a peer.
    LaunchedEffect(selectedTarget, pendingShare) {
        val t = selectedTarget
        if (t != null && pendingShare.isNotEmpty()) {
            SurgeEngine.sendUris(context, t, pendingShare)
            pendingShare = emptyList()
        }
    }

    Column(modifier = Modifier.fillMaxSize().padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.fillMaxWidth()) {
            Text("Surge", style = MaterialTheme.typography.headlineSmall, fontWeight = FontWeight.Bold)
            Spacer(Modifier.weight(1f))
            Text(
                "$name · ${id.take(8)}",
                style = MaterialTheme.typography.bodySmall,
                fontFamily = FontFamily.Monospace,
            )
        }

        if (RemoteInputAccessibilityService.instance == null) {
            AssistChip(
                onClick = {
                    context.startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
                },
                label = { Text("Enable remote control during screen casts") },
            )
        }

        Text("Nearby devices (${peers.size})", style = MaterialTheme.typography.labelLarge)
        LazyColumn(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            items(peers, key = { it.id }) { peer ->
                val selected = selectedTarget == peer.name || selectedTarget == peer.id
                Card(
                    modifier = Modifier.fillMaxWidth().clickable { selectedTarget = peer.name },
                    colors = CardDefaults.cardColors(
                        containerColor = if (selected) MaterialTheme.colorScheme.primaryContainer
                        else MaterialTheme.colorScheme.surfaceVariant,
                    ),
                ) {
                    Row(modifier = Modifier.padding(14.dp), verticalAlignment = Alignment.CenterVertically) {
                        Column(Modifier.weight(1f)) {
                            Text(peer.name, fontWeight = FontWeight.SemiBold)
                            Text(
                                "${peer.platform} · ${peer.addrs.firstOrNull().orEmpty()}",
                                style = MaterialTheme.typography.bodySmall,
                            )
                        }
                        if (peer.trusted) {
                            Badge { Text("Paired") }
                        }
                    }
                }
            }
        }

        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            OutlinedTextField(
                value = manualAddress,
                onValueChange = { manualAddress = it },
                placeholder = { Text("192.168.1.20:47800") },
                singleLine = true,
                modifier = Modifier.weight(1f),
            )
            OutlinedButton(
                enabled = manualAddress.isNotBlank(),
                onClick = { selectedTarget = manualAddress.trim() },
            ) { Text("Use") }
        }

        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.fillMaxWidth()) {
            Button(
                enabled = selectedTarget != null,
                onClick = { pickFilesLauncher.launch(arrayOf("*/*")) },
                modifier = Modifier.weight(1f),
            ) { Text("Send files") }

            FilledTonalButton(
                enabled = selectedTarget != null,
                onClick = { pickVideoLauncher.launch(arrayOf("video/*", "audio/*")) },
                modifier = Modifier.weight(1f),
            ) { Text("Cast media") }

            FilledTonalButton(
                enabled = selectedTarget != null,
                onClick = {
                    val mpm = context.getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
                    projectionLauncher.launch(mpm.createScreenCaptureIntent())
                },
                modifier = Modifier.weight(1f),
            ) { Text("Cast phone") }
        }

        if (transfers.isNotEmpty()) {
            Text("Activity", style = MaterialTheme.typography.labelLarge)
            transfers.values.sortedByDescending { it.id }.take(3).forEach { item ->
                Card(modifier = Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Row {
                            Text("${item.direction.uppercase()} · ${item.peer}", fontWeight = FontWeight.Medium)
                            Spacer(Modifier.weight(1f))
                            item.mbps?.let { Text("%.1f MB/s".format(it)) }
                        }
                        item.pairingCode?.let { code ->
                            Text("Verify code on receiver: $code", fontFamily = FontFamily.Monospace)
                        }
                        val frac = if (item.totalBytes > 0) item.doneBytes.toFloat() / item.totalBytes else 0f
                        LinearProgressIndicator(progress = { frac.coerceIn(0f, 1f) }, modifier = Modifier.fillMaxWidth())
                    }
                }
            }
        }
    }

    offer?.let { inc ->
        AlertDialog(
            onDismissRequest = { SurgeEngine.respond(inc.request, false) },
            title = { Text("Incoming files") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("${inc.fromName} wants to send ${inc.files} file(s) (${formatBytes(inc.totalBytes)}).")
                    if (!inc.trusted) {
                        Text("Check that both screens show:")
                        Text(
                            inc.pairingCode.chunked(3).joinToString(" "),
                            style = MaterialTheme.typography.headlineMedium,
                            fontFamily = FontFamily.Monospace,
                        )
                    }
                }
            },
            confirmButton = {
                Button(onClick = { SurgeEngine.respond(inc.request, true) }) {
                    Text(if (inc.trusted) "Accept" else "Accept & pair")
                }
            },
            dismissButton = {
                TextButton(onClick = { SurgeEngine.respond(inc.request, false) }) { Text("Decline") }
            },
        )
    }
}

private fun formatBytes(bytes: Long): String {
    if (bytes < 1024) return "$bytes B"
    val kb = bytes / 1024.0
    if (kb < 1024) return "%.1f KB".format(kb)
    val mb = kb / 1024.0
    if (mb < 1024) return "%.1f MB".format(mb)
    return "%.2f GB".format(mb / 1024.0)
}
