package io.github.benmprojects.owndesk

import android.app.KeyguardManager
import android.content.ComponentName
import android.content.Context
import android.os.PowerManager
import android.provider.Settings
import org.json.JSONObject

// The phone's state as a viewer needs it.
object PhoneState {
  fun accessibilityOn(context: Context): Boolean {
    if (OwnDeskAccessibility.instance != null) return true
    val enabled = Settings.Secure.getString(context.contentResolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES) ?: return false
    val me = ComponentName(context, OwnDeskAccessibility::class.java).flattenToString()
    return enabled.split(':').any { it.equals(me, ignoreCase = true) }
  }

  fun read(context: Context): JSONObject {
    val keyguard = context.getSystemService(KeyguardManager::class.java)
    val power = context.getSystemService(PowerManager::class.java)
    return JSONObject()
      .put("accessibility", OwnDeskAccessibility.instance != null)
      .put("accessibilityEnabled", accessibilityOn(context))
      .put("keepsAccessibility", KeepAccessibility.allowed(context))
      .put("mode", Streamer.mode())
      .put("locked", keyguard.isKeyguardLocked)
      .put("secure", keyguard.isDeviceSecure)
      .put("awake", power.isInteractive)
      .put("width", Streamer.width)
      .put("height", Streamer.height)
      .put("link", Bridge.connected())
      .put("blackout", OwnDeskAccessibility.instance?.blackoutShown() == true)
      .put("blackoutWanted", OwnDeskAccessibility.instance?.blackoutWanted == true)
      .put("frames", Diag.framesOut)
      .put("received", Bridge.received)
      .put("droppedOut", Bridge.droppedOut)
      .put("lastOp", Bridge.lastOp)
      .put("drawn", Diag.drawn)
      .put("diag", Diag.json())
      .put("linkError", Bridge.lastError ?: JSONObject.NULL)
  }
}
