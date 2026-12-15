package io.github.benmprojects.owndesk

import android.app.Activity
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.os.Build
import android.widget.Toast
import java.io.File

// Installs OwnDesk's own updates the way an app store does: through a
// PackageInstaller session, rather than by opening the APK file in Android's
// installer.
//
// That matters on Android 13 and later. An app installed by opening a
// downloaded file is recorded as coming from a local file, and Android 15
// then blocks its "restricted settings", device admin among them (the Company
// lock's uninstall protection), with no way round it on Samsung's One UI 7.
// A session lets OwnDesk say where the update comes from: a store (its own
// signed releases), which isn't restricted. So after one update this way the
// restriction is gone, however OwnDesk was first installed.
//
// The first update through a session asks "Update OwnDesk?", because OwnDesk
// isn't yet the installer Android has on record for itself; after that
// (Android 12 and later) updates go through without asking.
object Updater {
  private const val ACTION = "io.github.benmprojects.owndesk.INSTALL_RESULT"

  fun install(activity: Activity, path: String) {
    val apk = File(path)
    val installer = activity.packageManager.packageInstaller
    val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL).apply {
      setAppPackageName(activity.packageName)
      setSize(apk.length())
      if (Build.VERSION.SDK_INT >= 31) setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED)
      if (Build.VERSION.SDK_INT >= 33) setPackageSource(PackageInstaller.PACKAGE_SOURCE_STORE)
    }
    val id = installer.createSession(params)
    try {
      installer.openSession(id).use { session ->
        session.openWrite("base.apk", 0, apk.length()).use { out ->
          apk.inputStream().use { it.copyTo(out) }
          session.fsync(out)
        }
        // Android fills in the result, so the intent must be mutable.
        val flags = PendingIntent.FLAG_UPDATE_CURRENT or (if (Build.VERSION.SDK_INT >= 31) PendingIntent.FLAG_MUTABLE else 0)
        val result = Intent(activity, InstallResult::class.java).setAction(ACTION).setPackage(activity.packageName)
        session.commit(PendingIntent.getBroadcast(activity, id, result, flags).intentSender)
      }
    } catch (e: Exception) {
      installer.abandonSession(id)
      throw e
    }
  }
}

// Android's answer to a session: show its confirmation if it wants one, or
// say why the update failed. (On success OwnDesk is replaced and restarted.)
class InstallResult : BroadcastReceiver() {
  override fun onReceive(context: Context, intent: Intent) {
    when (val status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)) {
      PackageInstaller.STATUS_PENDING_USER_ACTION -> {
        val confirm = if (Build.VERSION.SDK_INT >= 33) {
          intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
        } else {
          @Suppress("DEPRECATION") intent.getParcelableExtra<Intent>(Intent.EXTRA_INTENT)
        }
        confirm?.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)?.let(context::startActivity)
      }
      PackageInstaller.STATUS_SUCCESS -> Diag.log("update installed")
      else -> {
        val why = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE) ?: "status $status"
        Diag.log("update failed: $why")
        Toast.makeText(context, "OwnDesk couldn't install the update: $why", Toast.LENGTH_LONG).show()
      }
    }
  }
}
