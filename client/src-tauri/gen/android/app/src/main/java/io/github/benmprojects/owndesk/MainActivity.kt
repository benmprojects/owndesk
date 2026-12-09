package io.github.benmprojects.owndesk

import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.view.View
import android.graphics.Color
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    // The pages are always dark: light status-bar icons, even in light mode.
    enableEdgeToEdge(
      statusBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
      navigationBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
    )
    super.onCreate(savedInstanceState)
    keepClearOfSystemBars()
    askForLocalNetwork()
  }

  // Android 15 and later draw apps edge to edge, under the status bar and the
  // navigation bar. Pad the app's view so the pages sit between them, and
  // above the on-screen keyboard when it is open.
  private fun keepClearOfSystemBars() {
    val content = findViewById<View>(android.R.id.content)
    content.setBackgroundColor(0xFF111417.toInt()) // the pages' background
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
      val keyboard = insets.getInsets(WindowInsetsCompat.Type.ime())
      view.setPadding(bars.left, bars.top, bars.right, maxOf(bars.bottom, keyboard.bottom))
      WindowInsetsCompat.CONSUMED
    }
  }

  // Android 17 (API 37) refuses connections to devices on the local network,
  // the PC included, until the person allows "Nearby devices". Ask once at
  // start; if they say no, connecting reports how to allow it in Settings.
  private fun askForLocalNetwork() {
    if (Build.VERSION.SDK_INT < 37) return
    if (checkSelfPermission(LOCAL_NETWORK) == PackageManager.PERMISSION_GRANTED) return
    requestPermissions(arrayOf(LOCAL_NETWORK), 4711)
  }

  private companion object {
    const val LOCAL_NETWORK = "android.permission.ACCESS_LOCAL_NETWORK"
  }
}
