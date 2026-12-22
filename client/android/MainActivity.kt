package io.github.benmprojects.owndesk

import android.app.Activity
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.os.Build
import android.os.Bundle
import android.view.View
import android.graphics.Color
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    alive = true
    // See-through bars; their icons follow the phone's light or dark mode
    // until the page says otherwise (paintBars, called from the page).
    enableEdgeToEdge(
      statusBarStyle = SystemBarStyle.auto(Color.TRANSPARENT, Color.TRANSPARENT),
      navigationBarStyle = SystemBarStyle.auto(Color.TRANSPARENT, Color.TRANSPARENT),
    )
    super.onCreate(savedInstanceState)
    keepClearOfSystemBars()
    val night = (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES
    paintBars(this, night)
    askForLocalNetwork()
    KeepAccessibility.restore(this, "OwnDesk opened")
    // Started by the Accessibility service to bring the phone host back after
    // a restart: start up (the host comes back on in the Rust setup), then get
    // out of the way.
    if (intent?.getBooleanExtra("background", false) == true) moveTaskToBack(true)
  }

  override fun onDestroy() {
    alive = false
    super.onDestroy()
  }

  // Android 15 and later draw apps edge to edge, under the status bar and the
  // navigation bar. Pad the app's view so the pages sit between them, and
  // above the on-screen keyboard when it is open.
  private fun keepClearOfSystemBars() {
    val content = findViewById<View>(android.R.id.content)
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

  companion object {
    // True while the app (and with it the phone host) is running.
    @Volatile var alive = false

    private const val LOCAL_NETWORK = "android.permission.ACCESS_LOCAL_NETWORK"

    // The pages' background colours (light and dark), shown behind the bars.
    private const val LIGHT_BACKGROUND = 0xFFF3F5F8.toInt()
    private const val DARK_BACKGROUND = 0xFF0E1116.toInt()

    // Light pages get dark bar icons on the light background, and dark pages
    // (or a stream) light icons on the dark one. Call on the UI thread.
    fun paintBars(activity: Activity, dark: Boolean) {
      val window = activity.window
      activity.findViewById<View>(android.R.id.content)
        .setBackgroundColor(if (dark) DARK_BACKGROUND else LIGHT_BACKGROUND)
      window.decorView.setBackgroundColor(if (dark) DARK_BACKGROUND else LIGHT_BACKGROUND)
      // No grey scrim behind 3-button navigation: the page colour shows through.
      if (Build.VERSION.SDK_INT >= 29) window.isNavigationBarContrastEnforced = false
      WindowCompat.getInsetsController(window, window.decorView).apply {
        isAppearanceLightStatusBars = !dark
        isAppearanceLightNavigationBars = !dark
      }
    }
  }
}
