package io.github.benmprojects.owndesk

import android.app.admin.DeviceAdminReceiver
import android.app.admin.DevicePolicyManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent

// The company lock's device admin. It asks for no policies at all: being an
// active device admin is enough for Android to refuse to uninstall OwnDesk
// until the admin is switched off (Settings > Security > Device admin apps).
// That is a step someone with the phone can still take, so switching it off
// leaves a mark the app records in its log when it next runs.
class OwnDeskAdmin : DeviceAdminReceiver() {
  companion object {
    fun component(context: Context) = ComponentName(context, OwnDeskAdmin::class.java)

    fun active(context: Context): Boolean =
      context.getSystemService(DevicePolicyManager::class.java).isAdminActive(component(context))

    fun locked(context: Context) = java.io.File(context.dataDir, "host/locked").exists()

    // Android's own prompt to make OwnDesk a device admin. It must be started
    // from OwnDesk's own window, in its task: Android (and Samsung's
    // SecDeviceAdminAdd) closes the prompt straight away if it is asked to
    // start as a new task ("Cannot start ADD_DEVICE_ADMIN as a new task"), so
    // that no app can open it out of sight behind something else.
    fun ask(activity: android.app.Activity) {
      if (active(activity)) return
      activity.startActivity(
        Intent(DevicePolicyManager.ACTION_ADD_DEVICE_ADMIN)
          .putExtra(DevicePolicyManager.EXTRA_DEVICE_ADMIN, component(activity))
          .putExtra(
            DevicePolicyManager.EXTRA_ADD_EXPLANATION,
            "Your IT team has locked OwnDesk on this phone for remote support. This keeps it from being uninstalled by accident.",
          ),
      )
    }

    fun release(context: Context) {
      if (active(context)) context.getSystemService(DevicePolicyManager::class.java).removeActiveAdmin(component(context))
    }
  }

  // Shown by Android when someone starts to switch the admin off.
  override fun onDisableRequested(context: Context, intent: Intent): CharSequence =
    if (locked(context)) "OwnDesk is locked by your IT team for remote support. Ask them before switching this off." else ""

  override fun onDisabled(context: Context, intent: Intent) {
    if (locked(context)) {
      try { java.io.File(context.dataDir, "host/admin-off").writeText(System.currentTimeMillis().toString()) } catch (_: Exception) {}
    }
  }
}
