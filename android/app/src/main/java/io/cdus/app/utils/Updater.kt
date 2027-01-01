package io.cdus.app.utils

import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.os.Build
import android.widget.Toast
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import io.cdus.app.BuildConfig
import java.net.HttpURLConnection
import java.net.URL
import kotlin.concurrent.thread
import org.json.JSONObject

/** Updates the app from the GitHub releases. Android only installs an APK with the same signature. */
object Updater {
    class Update(val version: String, val url: String)

    private const val LATEST = "https://api.github.com/repos/rohanakode490/cdus/releases/latest"

    /** The update to offer to the user, if any. */
    var available by mutableStateOf<Update?>(null)
    var downloading by mutableStateOf(false)
        private set
    var error by mutableStateOf<String?>(null)
        private set

    fun isNewer(version: String, current: String): Boolean {
        fun numbers(v: String) = v.removePrefix("v").substringBefore('-').split('.').map { it.toIntOrNull() ?: 0 }
        val (new, old) = numbers(version) to numbers(current)
        for (i in 0 until maxOf(new.size, old.size)) {
            val difference = new.getOrElse(i) { 0 } - old.getOrElse(i) { 0 }
            if (difference != 0) return difference > 0
        }
        return false
    }

    /** Offers a newer release. Returns whether there is one. Blocks, and throws when offline. */
    fun check(): Boolean {
        val release = JSONObject(open(LATEST).inputStream.bufferedReader().use { it.readText() })
        val version = release.getString("tag_name")
        val assets = release.getJSONArray("assets")
        // The APK is uploaded some minutes after the release appears.
        val url = (0 until assets.length()).map { assets.getJSONObject(it) }
            .firstOrNull { it.getString("name") == "cdus-android.apk" }
            ?.getString("browser_download_url")
        if (url == null || !isNewer(version, BuildConfig.VERSION_NAME)) return false
        error = null
        available = Update(version, url)
        return true
    }

    /** Downloads the update. Android then asks the user to confirm it. */
    fun install(context: Context, update: Update) {
        if (downloading) return
        downloading = true
        error = null
        val app = context.applicationContext
        thread {
            try {
                download(app, update)
                available = null
            } catch (e: Exception) {
                Logger.e("Update failed: ${e.message}")
                error = "The update could not be downloaded: ${e.message}"
            }
            downloading = false
        }
    }

    private fun download(context: Context, update: Update) {
        val installer = context.packageManager.packageInstaller
        val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL)
        params.setAppPackageName(context.packageName)
        val id = installer.createSession(params)
        try {
            installer.openSession(id).use { session ->
                open(update.url).inputStream.use { input ->
                    session.openWrite("cdus.apk", 0, -1).use { output ->
                        input.copyTo(output)
                        session.fsync(output)
                    }
                }
                // The installer adds its answer to the intent.
                val mutable = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) PendingIntent.FLAG_MUTABLE else 0
                val result = Intent(context, UpdateReceiver::class.java)
                val flags = PendingIntent.FLAG_UPDATE_CURRENT or mutable
                session.commit(PendingIntent.getBroadcast(context, id, result, flags).intentSender)
            }
        } catch (e: Exception) {
            installer.abandonSession(id)
            throw e
        }
    }

    private fun open(url: String) = (URL(url).openConnection() as HttpURLConnection).apply {
        connectTimeout = 15_000
        readTimeout = 30_000
    }
}

/** Hears from Android's installer. */
class UpdateReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        when (intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                // shortcut: Android ignores this when the app is no longer open. The app offers
                // the update again the next day; a notification would do it at once.
                @Suppress("DEPRECATION")
                val question = intent.getParcelableExtra<Intent>(Intent.EXTRA_INTENT) ?: return
                context.startActivity(question.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
            }
            PackageInstaller.STATUS_SUCCESS, PackageInstaller.STATUS_FAILURE_ABORTED -> {}
            else -> {
                val reason = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)
                Logger.e("Update not installed: $reason")
                Toast.makeText(context, "Update not installed: $reason", Toast.LENGTH_LONG).show()
            }
        }
    }
}
