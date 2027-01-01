package io.cdus.app.ui.screens

import android.content.Intent
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.clickable
import androidx.compose.foundation.border
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Security
import androidx.compose.material.icons.filled.Warning
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import android.os.Build
import android.content.Context
import androidx.core.content.ContextCompat
import io.cdus.app.BuildConfig
import io.cdus.app.service.SyncService
import android.content.SharedPreferences
import io.cdus.app.utils.Logger
import io.cdus.app.utils.Updater
import android.net.Uri
import android.provider.Settings
import android.widget.Toast
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

@Composable
fun SettingsScreen() {
    val context = LocalContext.current
    val coroutineScope = rememberCoroutineScope()
    val sharedPref = remember { context.getSharedPreferences("cdus_settings", Context.MODE_PRIVATE) }
    
    var isSyncEnabled by remember { 
        mutableStateOf(sharedPref.getBoolean("clipboard_sync", false)) 
    }

    var isTelemetryOptIn by remember {
        mutableStateOf(sharedPref.getBoolean("telemetry_opt_in", false))
    }

    var isLocalDeviceRevoked by remember {
        mutableStateOf(false)
    }

    DisposableEffect(context) {
        val listener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
            if (key == "clipboard_sync") {
                isSyncEnabled = sharedPref.getBoolean("clipboard_sync", false)
            } else if (key == "telemetry_opt_in") {
                isTelemetryOptIn = sharedPref.getBoolean("telemetry_opt_in", false)
            }
        }
        sharedPref.registerOnSharedPreferenceChangeListener(listener)
        onDispose {
            sharedPref.unregisterOnSharedPreferenceChangeListener(listener)
        }
    }
    var deviceName by remember { mutableStateOf(Build.MODEL) }
    var clipboardLimit by remember { 
        mutableFloatStateOf(sharedPref.getInt("history_limit", 50).toFloat()) 
    }
    var developerModeEnabled by remember { 
        mutableStateOf(sharedPref.getBoolean("developer_mode", false)) 
    }
    var tapCount by remember { mutableIntStateOf(0) }

    LaunchedEffect(Unit) {
        withContext(Dispatchers.IO) {
            val syncVal = uniffi.cdus_ffi.getSetting("sync_enabled")?.toBooleanStrictOrNull()
            if (syncVal != null) {
                isSyncEnabled = syncVal
                sharedPref.edit().putBoolean("clipboard_sync", syncVal).apply()
            }
            val limitVal = uniffi.cdus_ffi.getSetting("clipboard_limit")?.toFloatOrNull()
            if (limitVal != null) {
                clipboardLimit = limitVal
                sharedPref.edit().putInt("history_limit", limitVal.toInt()).apply()
            }
            val telemVal = uniffi.cdus_ffi.getSetting("telemetry_opt_in")?.toBooleanStrictOrNull()
                ?: uniffi.cdus_ffi.getTelemetryOptIn()
            isTelemetryOptIn = telemVal
            sharedPref.edit().putBoolean("telemetry_opt_in", telemVal).apply()

            isLocalDeviceRevoked = uniffi.cdus_ffi.isLocalDeviceRevoked()
        }
    }

    val powerManager = remember { context.getSystemService(Context.POWER_SERVICE) as android.os.PowerManager }
    var isIgnoringBatteryOptimizations by remember {
        mutableStateOf(
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                powerManager.isIgnoringBatteryOptimizations(context.packageName)
            } else {
                true
            }
        )
    }

    var isNotificationSyncEnabled by remember {
        mutableStateOf(sharedPref.getBoolean("notification_sync_enabled", false))
    }
    var hasNotificationPermission by remember {
        mutableStateOf(isNotificationServiceEnabled(context))
    }
    var showAppFilterDialog by remember { mutableStateOf(false) }
    val appsList = remember {
        val pm = context.packageManager
        val mainIntent = Intent(Intent.ACTION_MAIN, null).apply { addCategory(Intent.CATEGORY_LAUNCHER) }
        pm.queryIntentActivities(mainIntent, 0).map { resolveInfo ->
            val packageName = resolveInfo.activityInfo.packageName
            val appName = resolveInfo.loadLabel(pm).toString()
            appName to packageName
        }.distinctBy { it.second }.sortedBy { it.first }
    }

    val lifecycleOwner = androidx.lifecycle.compose.LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = androidx.lifecycle.LifecycleEventObserver { _, event ->
            if (event == androidx.lifecycle.Lifecycle.Event.ON_RESUME) {
                isIgnoringBatteryOptimizations = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                    powerManager.isIgnoringBatteryOptimizations(context.packageName)
                } else {
                    true
                }
                hasNotificationPermission = isNotificationServiceEnabled(context)
                coroutineScope.launch(Dispatchers.IO) {
                    isLocalDeviceRevoked = uniffi.cdus_ffi.isLocalDeviceRevoked()
                }
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .padding(16.dp)
            .verticalScroll(rememberScrollState())
    ) {
        Column(modifier = Modifier.padding(bottom = 20.dp)) {
            Text(
                text = "Settings",
                style = MaterialTheme.typography.headlineMedium,
                color = MaterialTheme.colorScheme.onBackground
            )
            Text(
                text = "Sync rules, battery policy, security, and notifications",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
        }

        // Device Security & Trust Card
        Card(
            modifier = Modifier
                .fillMaxWidth()
                .border(
                    1.dp,
                    if (isLocalDeviceRevoked) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.outlineVariant,
                    RoundedCornerShape(14.dp)
                ),
            shape = RoundedCornerShape(14.dp),
            colors = CardDefaults.cardColors(
                containerColor = if (isLocalDeviceRevoked) {
                    MaterialTheme.colorScheme.errorContainer.copy(alpha = 0.25f)
                } else {
                    MaterialTheme.colorScheme.surface
                }
            )
        ) {
            Column(modifier = Modifier.padding(16.dp)) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp)
                ) {
                    Icon(
                        imageVector = if (isLocalDeviceRevoked) Icons.Default.Warning else Icons.Default.Security,
                        contentDescription = null,
                        tint = if (isLocalDeviceRevoked) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.primary,
                        modifier = Modifier.size(24.dp)
                    )
                    Text(
                        text = if (isLocalDeviceRevoked) "Remote Lockout Active" else "Device Security & Trust",
                        style = MaterialTheme.typography.titleMedium,
                        color = if (isLocalDeviceRevoked) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface
                    )
                }
                Spacer(modifier = Modifier.height(8.dp))
                Text(
                    text = if (isLocalDeviceRevoked) {
                        "REMOTE LOCKOUT ACTIVE: This device has been remotely revoked by an authorized peer. All session keys and paired devices have been wiped. To use it again, clear this app's data or reinstall the app, then pair it as a new device. This also erases its notes and history."
                    } else {
                        "Mesh Status: Active & Authorized. Cryptographic keys are intact and enrolled in your trusted personal device mesh."
                    },
                    style = MaterialTheme.typography.bodySmall,
                    color = if (isLocalDeviceRevoked) MaterialTheme.colorScheme.onErrorContainer else MaterialTheme.colorScheme.onSurfaceVariant
                )
            }
        }

        Spacer(modifier = Modifier.height(16.dp))

        Card(
            modifier = Modifier
                .fillMaxWidth()
                .border(1.dp, MaterialTheme.colorScheme.outlineVariant, RoundedCornerShape(14.dp)),
            shape = RoundedCornerShape(14.dp),
            colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface)
        ) {
            Column(modifier = Modifier.padding(16.dp)) {
                Text(text = "General & Sync", style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.onSurface)
                Spacer(modifier = Modifier.height(16.dp))

                OutlinedTextField(
                    value = deviceName,
                    onValueChange = { deviceName = it },
                    label = { Text("Device Name") },
                    modifier = Modifier.fillMaxWidth(),
                    enabled = false // For now, we use Build.MODEL
                )

                Spacer(modifier = Modifier.height(16.dp))

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween
                ) {
                    Column {
                        Text(text = "Clipboard Sync", style = MaterialTheme.typography.bodyLarge)
                        Text(text = "Sync clipboard across mesh devices", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.secondary)
                    }
                    Switch(
                        checked = isSyncEnabled,
                        onCheckedChange = { enabled ->
                            isSyncEnabled = enabled
                            sharedPref.edit().putBoolean("clipboard_sync", enabled).apply()
                            coroutineScope.launch(Dispatchers.IO) {
                                uniffi.cdus_ffi.updateSetting("sync_enabled", if (enabled) "true" else "false")
                            }
                        }
                    )
                }

                Spacer(modifier = Modifier.height(24.dp))

                Text(text = "Clipboard History Limit: ${clipboardLimit.toInt()}", style = MaterialTheme.typography.bodyLarge)
                Slider(
                    value = clipboardLimit,
                    onValueChange = { 
                        clipboardLimit = it
                        sharedPref.edit().putInt("history_limit", it.toInt()).apply()
                    },
                    onValueChangeFinished = {
                        coroutineScope.launch(Dispatchers.IO) {
                            uniffi.cdus_ffi.updateSetting("clipboard_limit", clipboardLimit.toInt().toString())
                        }
                    },
                    valueRange = 10f..200f
                )

                Spacer(modifier = Modifier.height(16.dp))

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween
                ) {
                    Column(modifier = Modifier.weight(1f).padding(end = 16.dp)) {
                        Text(text = "Anonymous Telemetry", style = MaterialTheme.typography.bodyLarge)
                        Text(
                            text = "Share crash reports and anonymous performance metrics to help improve CDUS",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant
                        )
                    }
                    Switch(
                        checked = isTelemetryOptIn,
                        onCheckedChange = { enabled ->
                            isTelemetryOptIn = enabled
                            sharedPref.edit().putBoolean("telemetry_opt_in", enabled).apply()
                            coroutineScope.launch(Dispatchers.IO) {
                                uniffi.cdus_ffi.setTelemetryOptIn(enabled)
                                uniffi.cdus_ffi.updateSetting("telemetry_opt_in", if (enabled) "true" else "false")
                            }
                        }
                    )
                }
            }
        }

        Spacer(modifier = Modifier.height(16.dp))

        Card(
            modifier = Modifier
                .fillMaxWidth()
                .border(1.dp, MaterialTheme.colorScheme.outlineVariant, RoundedCornerShape(14.dp)),
            shape = RoundedCornerShape(14.dp),
            colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface)
        ) {
            Column(modifier = Modifier.padding(16.dp)) {
                Text(text = "Background Performance", style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.onSurface)
                Spacer(modifier = Modifier.height(8.dp))
                
                Text(
                    text = "Android limits background network and synchronization tasks (Doze mode) to save power. Exempting CDUS from battery optimization ensures instant clipboard sync and file transfer when the screen is off.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
                
                Spacer(modifier = Modifier.height(16.dp))

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween
                ) {
                    Column(modifier = Modifier.weight(1f).padding(end = 16.dp)) {
                        Text(text = "Run in Background", style = MaterialTheme.typography.bodyLarge, color = MaterialTheme.colorScheme.onSurface)
                        Text(
                            text = if (isIgnoringBatteryOptimizations) "Exempted from battery restrictions" else "Subject to battery optimization",
                            style = MaterialTheme.typography.bodySmall,
                            color = if (isIgnoringBatteryOptimizations) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant
                        )
                    }
                    Switch(
                        checked = isIgnoringBatteryOptimizations,
                        onCheckedChange = { enabled ->
                            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                                try {
                                    if (enabled) {
                                        val intent = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS).apply {
                                            data = Uri.parse("package:${context.packageName}")
                                        }
                                        context.startActivity(intent)
                                    } else {
                                        val intent = Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)
                                        context.startActivity(intent)
                                        Toast.makeText(
                                            context,
                                            "Please find CDUS and select 'Optimize' to enable battery restrictions.",
                                            Toast.LENGTH_LONG
                                        ).show()
                                    }
                                } catch (e: Exception) {
                                    Logger.e("Failed to request battery status change: ${e.message}")
                                }
                            }
                        }
                    )
                }
            }
        }

        Spacer(modifier = Modifier.height(16.dp))

        Card(
            modifier = Modifier
                .fillMaxWidth()
                .border(1.dp, MaterialTheme.colorScheme.outlineVariant, RoundedCornerShape(14.dp)),
            shape = RoundedCornerShape(14.dp),
            colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface)
        ) {
            Column(modifier = Modifier.padding(16.dp)) {
                Text(text = "Notification Sync", style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.onSurface)
                Spacer(modifier = Modifier.height(8.dp))
                
                Text(
                    text = "Mirror notifications from your phone to your desktop and synchronize their dismissal status bidirectionally.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
                
                Spacer(modifier = Modifier.height(16.dp))

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween
                ) {
                    Column(modifier = Modifier.weight(1f).padding(end = 16.dp)) {
                        Text(text = "Sync Notifications", style = MaterialTheme.typography.bodyLarge)
                        Text(
                            text = if (!hasNotificationPermission) "Notification permission required" else if (isNotificationSyncEnabled) "Enabled" else "Disabled",
                            style = MaterialTheme.typography.bodySmall,
                            color = if (hasNotificationPermission && isNotificationSyncEnabled) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.secondary
                        )
                    }
                    Switch(
                        checked = isNotificationSyncEnabled,
                        onCheckedChange = { enabled ->
                            if (enabled && !hasNotificationPermission) {
                                try {
                                    val intent = Intent("android.settings.ACTION_NOTIFICATION_LISTENER_SETTINGS")
                                    context.startActivity(intent)
                                } catch (e: Exception) {
                                    Logger.e("Failed to open notification listener settings: ${e.message}")
                                }
                            } else {
                                isNotificationSyncEnabled = enabled
                                sharedPref.edit().putBoolean("notification_sync_enabled", enabled).apply()
                            }
                        }
                    )
                }

                if (hasNotificationPermission && isNotificationSyncEnabled) {
                    Spacer(modifier = Modifier.height(16.dp))
                    Button(
                        onClick = { showAppFilterDialog = true },
                        modifier = Modifier.fillMaxWidth()
                    ) {
                        Text("Configure Synced Apps")
                    }
                }
            }
        }

        Spacer(modifier = Modifier.height(16.dp))

        Card(
            modifier = Modifier
                .fillMaxWidth()
                .border(1.dp, MaterialTheme.colorScheme.outlineVariant, RoundedCornerShape(14.dp)),
            shape = RoundedCornerShape(14.dp),
            colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface)
        ) {
            Column(modifier = Modifier.padding(16.dp)) {
                var updateStatus by remember { mutableStateOf("Installed: version ${BuildConfig.VERSION_NAME}") }
                Text(text = "App Update", style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.onSurface)
                Spacer(modifier = Modifier.height(8.dp))
                Text(
                    text = updateStatus,
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
                Spacer(modifier = Modifier.height(16.dp))
                Button(
                    onClick = {
                        updateStatus = "Checking for updates..."
                        coroutineScope.launch(Dispatchers.IO) {
                            updateStatus = try {
                                if (Updater.check()) "A new version is available." else "CDUS is up to date."
                            } catch (e: Exception) {
                                Logger.w("Could not check for updates: ${e.message}")
                                "Could not check for updates. Are you online?"
                            }
                        }
                    },
                    modifier = Modifier.fillMaxWidth()
                ) {
                    Text("Check for Updates")
                }
            }
        }

        if (showAppFilterDialog) {
            AlertDialog(
                onDismissRequest = { showAppFilterDialog = false },
                title = { Text("Select Synced Apps") },
                text = {
                    Box(modifier = Modifier.heightIn(max = 400.dp)) {
                        androidx.compose.foundation.lazy.LazyColumn {
                            items(appsList.size) { index ->
                                val (appName, pkgName) = appsList[index]
                                var isAppEnabled by remember(pkgName) {
                                    mutableStateOf(sharedPref.getBoolean("notify_app_$pkgName", true))
                                }
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .clickable {
                                            val newValue = !isAppEnabled
                                            isAppEnabled = newValue
                                            sharedPref.edit().putBoolean("notify_app_$pkgName", newValue).apply()
                                        }
                                        .padding(vertical = 8.dp),
                                    verticalAlignment = Alignment.CenterVertically
                                ) {
                                    Checkbox(
                                        checked = isAppEnabled,
                                        onCheckedChange = { newValue ->
                                            isAppEnabled = newValue
                                            sharedPref.edit().putBoolean("notify_app_$pkgName", newValue).apply()
                                        }
                                    )
                                    Spacer(modifier = Modifier.width(8.dp))
                                    Text(text = appName, style = MaterialTheme.typography.bodyLarge)
                                }
                            }
                        }
                    }
                },
                confirmButton = {
                    TextButton(onClick = { showAppFilterDialog = false }) {
                        Text("Close")
                    }
                }
            )
        }

        if (developerModeEnabled) {
            Spacer(modifier = Modifier.height(24.dp))
            Text(text = "Developer Options", style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.primary)
            Spacer(modifier = Modifier.height(8.dp))
            Card(
                modifier = Modifier
                    .fillMaxWidth()
                    .border(1.dp, MaterialTheme.colorScheme.primary.copy(alpha = 0.4f), RoundedCornerShape(14.dp)),
                shape = RoundedCornerShape(14.dp),
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceVariant)
            ) {
                Column(modifier = Modifier.padding(16.dp)) {
                    Text(text = "Network Benchmark", style = MaterialTheme.typography.labelLarge)
                    Text(
                        text = "The 1GB synthetic benchmark can be triggered from the Devices screen for any online peer.",
                        style = MaterialTheme.typography.bodySmall
                    )
                    Spacer(modifier = Modifier.height(8.dp))
                    Button(
                        onClick = { 
                            developerModeEnabled = false
                            sharedPref.edit().putBoolean("developer_mode", false).apply()
                        },
                        colors = ButtonDefaults.buttonColors(containerColor = MaterialTheme.colorScheme.error)
                    ) {
                        Text("Disable Developer Mode")
                    }
                }
            }
        }

        Spacer(modifier = Modifier.weight(1f))
        
        Box(
            modifier = Modifier.fillMaxWidth().padding(vertical = 16.dp),
            contentAlignment = Alignment.Center
        ) {
            Text(
                text = "Version 0.1.0-alpha",
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.outline,
                modifier = Modifier.clickable {
                    tapCount++
                    if (tapCount >= 7 && !developerModeEnabled) {
                        developerModeEnabled = true
                        sharedPref.edit().putBoolean("developer_mode", true).apply()
                        tapCount = 0
                        // Could add a Toast here
                    }
                }
            )
        }
    }
}

private fun isNotificationServiceEnabled(context: Context): Boolean {
    val pkgName = context.packageName
    val flat = Settings.Secure.getString(context.contentResolver, "enabled_notification_listeners")
    if (!flat.isNullOrEmpty()) {
        val names = flat.split(":")
        for (name in names) {
            val cn = android.content.ComponentName.unflattenFromString(name)
            if (cn != null && cn.packageName == pkgName) {
                return true
            }
        }
    }
    return false
}

