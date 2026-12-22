package io.github.benmprojects.owndesk

import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.provider.Settings
import java.io.File

// Android switches an app's Accessibility service off whenever the app is
// force-stopped, which Samsung's battery care does to apps it thinks use too
// much, and some phones do the same when the app is updated. Then paired
// devices can't see or touch the phone until someone turns it on again in
// Settings.
//
// Given WRITE_SECURE_SETTINGS, which only a computer can grant, once:
//   adb shell pm grant io.github.benmprojects.owndesk android.permission.WRITE_SECURE_SETTINGS
// OwnDesk puts its own service back while "This phone" is on (or the phone is
// company-locked). It touches no other app's entry. To keep the service off,
// turn "This phone" off in OwnDesk.
object KeepAccessibility {
  private const val PERMISSION = "android.permission.WRITE_SECURE_SETTINGS"

  // Whether OwnDesk may turn its service back on by itself.
  fun allowed(context: Context): Boolean =
    context.checkSelfPermission(PERMISSION) == PackageManager.PERMISSION_GRANTED

  private fun hostOn(context: Context): Boolean =
    File(context.dataDir, "host/enabled").exists() || OwnDeskAdmin.locked(context)

  // Turns the service back on if it should be and isn't. `why` is for the log.
  fun restore(context: Context, why: String) {
    try {
      if (!hostOn(context) || !allowed(context) || PhoneState.accessibilityOn(context)) return
      val resolver = context.contentResolver
      val me = ComponentName(context, OwnDeskAccessibility::class.java).flattenToString()
      val others = (Settings.Secure.getString(resolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES) ?: "")
        .split(':')
        .filter { it.isNotBlank() && !it.equals(me, ignoreCase = true) }
      Settings.Secure.putString(resolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES, (others + me).joinToString(":"))
      Settings.Secure.putInt(resolver, Settings.Secure.ACCESSIBILITY_ENABLED, 1)
      Diag.log("Accessibility was off: turned back on ($why)")
    } catch (e: Exception) {
      Diag.log("Accessibility was off and couldn't be turned back on: ${e.message}")
    }
  }
}

// After an update of OwnDesk and after the phone restarts: put the service
// back (once it is running again, it brings the phone host back too).
class KeepAccessibilityReceiver : BroadcastReceiver() {
  override fun onReceive(context: Context, intent: Intent) {
    when (intent.action) {
      Intent.ACTION_MY_PACKAGE_REPLACED -> KeepAccessibility.restore(context, "after an update")
      Intent.ACTION_BOOT_COMPLETED -> KeepAccessibility.restore(context, "after a restart")
    }
  }
}
