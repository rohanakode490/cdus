package io.cdus.app.ui.components

import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.platform.LocalContext
import io.cdus.app.utils.Updater

@Composable
fun UpdateDialog(update: Updater.Update) {
    val context = LocalContext.current
    val downloading = Updater.downloading
    AlertDialog(
        onDismissRequest = { if (!downloading) Updater.available = null },
        title = { Text("Update available") },
        text = {
            Text(
                Updater.error
                    ?: if (downloading) "Downloading ${update.version}. Keep CDUS open."
                    else "CDUS ${update.version} is available. Android will ask you to confirm it."
            )
        },
        confirmButton = {
            TextButton(onClick = { Updater.install(context, update) }, enabled = !downloading) { Text("Update") }
        },
        dismissButton = {
            TextButton(onClick = { Updater.available = null }, enabled = !downloading) { Text("Later") }
        }
    )
}
