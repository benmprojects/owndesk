package io.github.benmprojects.owndesk

import android.os.SystemClock
import android.util.Log
import org.json.JSONArray

// A short log of what the phone host's picture side did, sent to the viewer
// with the phone's state so problems can be seen from the other device.
object Diag {
  private val lines = ArrayDeque<String>()
  @Volatile var framesOut = 0L
  @Volatile var drawn = 0L

  fun log(message: String) {
    synchronized(lines) {
      lines.addLast("${SystemClock.uptimeMillis() / 1000}s $message")
      while (lines.size > 15) lines.removeFirst()
    }
    Log.i("OwnDeskDiag", message)
  }

  fun json(): JSONArray = synchronized(lines) { JSONArray(lines.toList()) }
}
