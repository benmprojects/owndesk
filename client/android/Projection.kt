package io.github.benmprojects.owndesk

import android.app.Activity
import android.app.KeyguardManager
import android.content.Context
import android.content.Intent
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import org.json.JSONObject

// Smooth video: asks Android for screen sharing. The person allows it with
// Android's own "Start now" prompt, on the phone or (seeing the snapshot view)
// by tapping it from the viewer. Android ends it when the phone locks.
object Projection {
  fun request(context: Context) {
    if (Streamer.smoothAvailable()) { Bridge.sendState(); return }
    val intent = Intent(context, ProjectionActivity::class.java)
      .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION)
    try {
      context.startActivity(intent)
    } catch (e: Exception) {
      Bridge.sendJson(JSONObject().put("t", "notice").put("s", "The phone wouldn't show the screen-sharing prompt: ${e.message}"))
    }
  }
}

class ProjectionActivity : Activity() {
  private val main = Handler(Looper.getMainLooper())

  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    val manager = getSystemService(MediaProjectionManager::class.java)
    val ask = if (Build.VERSION.SDK_INT >= 34) {
      // The whole screen only: no "single app" choice to pick through.
      manager.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
    } else {
      manager.createScreenCaptureIntent()
    }
    @Suppress("DEPRECATION")
    startActivityForResult(ask, 1)
  }

  @Deprecated("Deprecated in Java")
  override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
    @Suppress("DEPRECATION")
    super.onActivityResult(requestCode, resultCode, data)
    if (resultCode != RESULT_OK || data == null) {
      Bridge.sendJson(JSONObject().put("t", "notice").put("s", "Screen sharing wasn't allowed on the phone, so the picture stays at about one a second."))
      finish()
      return
    }
    // Android requires a running screen-sharing service before handing over
    // the permission.
    HostService.forProjection(this, true)
    waitForService(data, resultCode, 0)
  }

  private fun waitForService(data: Intent, resultCode: Int, tries: Int) {
    if (!HostService.projectionReady && tries < 40) {
      main.postDelayed({ waitForService(data, resultCode, tries + 1) }, 50)
      return
    }
    try {
      val granted = getSystemService(MediaProjectionManager::class.java).getMediaProjection(resultCode, data)
      if (granted != null) Streamer.useProjection(this, granted)
    } catch (e: Exception) {
      Bridge.sendJson(JSONObject().put("t", "notice").put("s", "Smooth video couldn't start: ${e.message}"))
    }
    finish()
  }
}

// Wakes the screen and, if asked, brings up the lock screen's PIN entry
// (so the PIN pad on the viewer can press its keys).
class WakeActivity : Activity() {
  companion object {
    fun wake(context: Context, unlock: Boolean) {
      val intent = Intent(context, WakeActivity::class.java)
        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION)
        .putExtra("unlock", unlock)
      try { context.startActivity(intent) } catch (_: Exception) {}
    }
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    setShowWhenLocked(true)
    setTurnScreenOn(true)
    val keyguard = getSystemService(KeyguardManager::class.java)
    if (intent.getBooleanExtra("unlock", false) && keyguard.isKeyguardLocked) {
      keyguard.requestDismissKeyguard(this, object : KeyguardManager.KeyguardDismissCallback() {
        override fun onDismissSucceeded() { done() }
        override fun onDismissCancelled() { Diag.log("PIN entry: Android's request was cancelled"); done() }
        override fun onDismissError() { Diag.log("PIN entry: Android refused the request"); done() }
      })
    } else {
      Handler(Looper.getMainLooper()).postDelayed({ done() }, 400)
    }
  }

  private fun done() {
    Bridge.sendState()
    finish()
  }
}
