package io.github.benmprojects.owndesk

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.graphics.Bitmap
import android.graphics.Path
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Display
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import org.json.JSONObject
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min

// OwnDesk's Accessibility service: the phone host's eyes and hands. Takes
// screenshots for the snapshot view, and turns the viewer's mouse, keys and
// buttons into taps, swipes, typing and Back/Home/Recents. It does nothing
// unless a paired device has a session open (the Rust side decides).
class OwnDeskAccessibility : AccessibilityService() {
  companion object {
    @Volatile var instance: OwnDeskAccessibility? = null
      private set
  }

  sealed class Shot {
    class Picture(val bitmap: Bitmap) : Shot()
    // Windows from the bottom up, each with where it sits on screen.
    class Layers(val layers: List<Pair<android.graphics.Rect, Bitmap>>) : Shot()
    object Secure : Shot()
    object Failed : Shot()
  }

  private val executor = Executors.newSingleThreadExecutor()
  private val main = Handler(Looper.getMainLooper())

  override fun onServiceConnected() {
    instance = this
    Bridge.sendState()
    // Android starts this service again after a restart (or if it ended the
    // app): bring the phone host back if it was on, without anyone opening
    // OwnDesk. The app opens in the background and goes straight back.
    main.postDelayed({
      val on = java.io.File(dataDir, "host/enabled").exists()
      if (on && !MainActivity.alive) {
        try {
          startActivity(
            android.content.Intent(this, MainActivity::class.java)
              .addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK or android.content.Intent.FLAG_ACTIVITY_NO_ANIMATION)
              .putExtra("background", true)
          )
        } catch (_: Exception) {}
      }
    }, 3000)
  }

  override fun onUnbind(intent: android.content.Intent?): Boolean {
    instance = null
    Bridge.sendState()
    return super.onUnbind(intent)
  }

  override fun onDestroy() {
    instance = null
    super.onDestroy()
  }

  override fun onInterrupt() {}

  private var lastState = 0L
  override fun onAccessibilityEvent(event: AccessibilityEvent?) {
    // The lock screen coming and going shows up as window changes.
    val now = SystemClock.uptimeMillis()
    if (now - lastState > 400) {
      lastState = now
      main.postDelayed({ Bridge.sendState() }, 300)
    }
  }

  // ── the picture ───────────────────────────────────────────────────────────

  fun screenshot(): Shot {
    val latch = CountDownLatch(1)
    var result: Shot = Shot.Failed
    try {
      takeScreenshot(Display.DEFAULT_DISPLAY, executor, object : TakeScreenshotCallback {
        override fun onSuccess(screenshot: ScreenshotResult) {
          val buffer = screenshot.hardwareBuffer
          val bitmap = Bitmap.wrapHardwareBuffer(buffer, screenshot.colorSpace)
          buffer.close()
          result = if (bitmap != null) Shot.Picture(bitmap) else Shot.Failed
          latch.countDown()
        }

        override fun onFailure(errorCode: Int) {
          result = if (errorCode == ERROR_TAKE_SCREENSHOT_SECURE_WINDOW) Shot.Secure else Shot.Failed
          latch.countDown()
        }
      })
      latch.await(3, TimeUnit.SECONDS)
    } catch (_: Exception) {}
    return result
  }

  // ── black-screen mode ─────────────────────────────────────────────────────
  // While a paired device controls the phone, its own screen can be covered
  // in black at the lowest brightness, so nobody nearby sees what is being
  // done. The viewer still gets a picture: Android lets this service take a
  // screenshot of each window underneath (about one a second in all).
  //
  // Anyone holding the phone can end it: pressing the power button twice
  // (screen off, then on) shows the screen again, and the black screen says so.

  @Volatile var blackoutWanted = false
    private set
  private var blackView: android.view.View? = null
  @Volatile private var blackShown = false
  // When this service last woke the screen for the viewer (Wake, Unlock).
  @Volatile var remoteWake = 0L

  fun blackoutShown() = blackShown

  fun setBlackout(on: Boolean) {
    main.post {
      blackoutWanted = on
      applyBlackout()
    }
  }

  // The screen turned on or off (Bridge's receiver). Off: uncover. On: cover
  // again if the viewer woke it; if someone at the phone did, leave it shown.
  fun screenChanged(on: Boolean) {
    main.post {
      if (on && blackoutWanted && SystemClock.uptimeMillis() - remoteWake > 8000) blackoutWanted = false
      applyBlackout()
    }
  }

  private fun applyBlackout() {
    val power = getSystemService(android.os.PowerManager::class.java)
    val show = blackoutWanted && Streamer.running() && power.isInteractive
    val manager = getSystemService(WindowManager::class.java)
    if (show && blackView == null) {
      val view = android.widget.FrameLayout(this).apply {
        setBackgroundColor(android.graphics.Color.BLACK)
        addView(
          android.widget.TextView(context).apply {
            text = "OwnDesk: a paired device is controlling this phone with the screen blacked out.\nPress the power button twice to see the screen."
            setTextColor(android.graphics.Color.rgb(70, 76, 84))
            textSize = 13f
            gravity = android.view.Gravity.CENTER
            setPadding(48, 0, 48, 220)
          },
          android.widget.FrameLayout.LayoutParams(
            android.widget.FrameLayout.LayoutParams.MATCH_PARENT,
            android.widget.FrameLayout.LayoutParams.WRAP_CONTENT,
            android.view.Gravity.BOTTOM,
          ),
        )
      }
      val params = WindowManager.LayoutParams(
        WindowManager.LayoutParams.MATCH_PARENT,
        WindowManager.LayoutParams.MATCH_PARENT,
        WindowManager.LayoutParams.TYPE_ACCESSIBILITY_OVERLAY,
        // Not touchable: the viewer's taps (and a hand on the phone) go to
        // the apps underneath.
        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
          WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN or WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS,
        android.graphics.PixelFormat.OPAQUE,
      ).apply {
        layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
        screenBrightness = 0f // as dim as the screen goes
        val bounds = manager.maximumWindowMetrics.bounds
        width = bounds.width()
        height = bounds.height()
        gravity = android.view.Gravity.TOP or android.view.Gravity.START
      }
      try {
        manager.addView(view, params)
        blackView = view
        blackShown = true
        Diag.log("black screen on")
      } catch (e: Exception) {
        blackoutWanted = false
        Diag.log("black screen failed: ${e.message}")
        Bridge.sendJson(JSONObject().put("t", "notice").put("s", "The phone couldn't black out its screen: ${e.message}"))
      }
    } else if (!show && blackView != null) {
      try { manager.removeView(blackView) } catch (_: Exception) {}
      blackView = null
      blackShown = false
      synchronized(shots) { shots.values.forEach { it.second.recycle() }; shots.clear() }
      Diag.log("black screen off")
    }
    Streamer.sourceChanged()
    Bridge.sendState()
  }

  // The latest screenshot of each window, by window id.
  private val shots = HashMap<Int, Pair<android.graphics.Rect, Bitmap>>()

  // Screenshots of the windows under the black overlay: apps, the keyboard,
  // and large system windows such as the notification shade. Android limits
  // how often screenshots may be taken, so up to three windows a round, and a
  // window whose turn fails keeps its last picture.
  fun screenshotWindows(): Shot {
    if (android.os.Build.VERSION.SDK_INT < 34) return Shot.Failed
    val screen = getSystemService(WindowManager::class.java).maximumWindowMetrics.bounds
    val area = screen.width().toLong() * screen.height()
    val wanted = try {
      windows.filter { w ->
        val b = android.graphics.Rect().also { w.getBoundsInScreen(it) }
        when (w.type) {
          android.view.accessibility.AccessibilityWindowInfo.TYPE_APPLICATION,
          android.view.accessibility.AccessibilityWindowInfo.TYPE_INPUT_METHOD -> true
          android.view.accessibility.AccessibilityWindowInfo.TYPE_SYSTEM -> b.width().toLong() * b.height() > area / 4
          else -> false
        }
      }.take(3).reversed() // bottom first
    } catch (_: Exception) { emptyList() }
    if (wanted.isEmpty()) return Shot.Failed
    var secure = false
    for ((n, window) in wanted.withIndex()) {
      if (n > 0) SystemClock.sleep(340)
      val bounds = android.graphics.Rect().also { window.getBoundsInScreen(it) }
      val latch = CountDownLatch(1)
      try {
        takeScreenshotOfWindow(window.id, executor, object : TakeScreenshotCallback {
          override fun onSuccess(screenshot: ScreenshotResult) {
            val buffer = screenshot.hardwareBuffer
            val bitmap = Bitmap.wrapHardwareBuffer(buffer, screenshot.colorSpace)
            buffer.close()
            if (bitmap != null) synchronized(shots) { shots.put(window.id, Pair(bounds, bitmap))?.second?.recycle() }
            latch.countDown()
          }

          override fun onFailure(errorCode: Int) {
            if (errorCode == ERROR_TAKE_SCREENSHOT_SECURE_WINDOW) secure = true
            latch.countDown()
          }
        })
        latch.await(2, TimeUnit.SECONDS)
      } catch (_: Exception) {}
    }
    val ids = wanted.map { it.id }
    val layers = synchronized(shots) {
      shots.keys.retainAll { id -> (id in ids).also { keep -> if (!keep) shots[id]?.second?.recycle() } }
      ids.mapNotNull { shots[it] }
    }
    return when {
      layers.isNotEmpty() -> Shot.Layers(layers)
      secure -> Shot.Secure
      else -> Shot.Failed
    }
  }

  // ── input from the viewer ─────────────────────────────────────────────────

  private fun screen(): Pair<Float, Float> {
    val bounds = getSystemService(WindowManager::class.java).maximumWindowMetrics.bounds
    return Pair(bounds.width().toFloat(), bounds.height().toFloat())
  }

  private class Stroke(val started: Long, val points: MutableList<Pair<Float, Float>>)
  private var stroke: Stroke? = null
  private val modifiers = HashSet<String>()
  private var wheelY = 0.0
  private var wheelAt: Pair<Float, Float>? = null

  fun input(e: JSONObject) {
    main.post { handle(e) }
  }

  private fun handle(e: JSONObject) {
    val (w, h) = screen()
    fun at() = Pair((e.optDouble("x", 0.5) * w).toFloat().coerceIn(0f, w - 1), (e.optDouble("y", 0.5) * h).toFloat().coerceIn(0f, h - 1))
    when (e.optString("t")) {
      "md" -> when (e.optInt("b")) {
        0 -> stroke = Stroke(SystemClock.uptimeMillis(), mutableListOf(at()))
        1 -> performGlobalAction(GLOBAL_ACTION_HOME)
        2 -> performGlobalAction(GLOBAL_ACTION_BACK) // right-click is Back, as in scrcpy
      }
      "mm" -> stroke?.let { s ->
        val p = at()
        val last = s.points.last()
        if (hypot(p.first - last.first, p.second - last.second) > 3) s.points.add(p)
      }
      "mu" -> if (e.optInt("b") == 0) stroke?.let { s ->
        stroke = null
        s.points.add(at())
        gesture(s.points, SystemClock.uptimeMillis() - s.started)
      }
      "wh" -> {
        wheelY += e.optDouble("dy", 0.0)
        wheelAt = at()
        main.removeCallbacks(flushWheel)
        main.postDelayed(flushWheel, 70)
      }
      "kd" -> key(e.optString("code"), e.optString("k"))
      "ku" -> modifiers.remove(e.optString("code"))
      "tx" -> insert(e.optString("s"))
      "nav" -> nav(e.optString("a"))
      "pin" -> pin(e.optString("d"))
      "forget" -> forgetPassword()
      "blackout" -> { blackoutWanted = e.optBoolean("on"); applyBlackout() }
    }
  }

  private fun gesture(points: List<Pair<Float, Float>>, heldMs: Long) {
    val first = points.first()
    val moved = points.any { hypot(it.first - first.first, it.second - first.second) > 12 }
    val path = Path().apply { moveTo(first.first, first.second) }
    val duration: Long
    if (!moved) {
      // A tap, or a long press if held.
      duration = if (heldMs < 350) 40 else min(heldMs, 3000)
    } else {
      for (p in points.drop(1)) path.lineTo(p.first, p.second)
      duration = heldMs.coerceIn(60, 5000)
    }
    val description = GestureDescription.Builder()
      .addStroke(GestureDescription.StrokeDescription(path, 0, duration))
      .build()
    dispatchGesture(description, null, null)
  }

  private val flushWheel = Runnable {
    val (x, y) = wheelAt ?: return@Runnable
    val (_, h) = screen()
    // Wheel down scrolls the page down: the finger moves up.
    val distance = (-wheelY * 2.5).toFloat().coerceIn(-h * 0.6f, h * 0.6f)
    wheelY = 0.0
    if (abs(distance) < 4) return@Runnable
    val startY = y.coerceIn(h * 0.15f, h * 0.85f)
    val endY = (startY + distance).coerceIn(2f, h - 2)
    val path = Path().apply { moveTo(x, startY); lineTo(x, endY) }
    dispatchGesture(GestureDescription.Builder().addStroke(GestureDescription.StrokeDescription(path, 0, 160)).build(), null, null)
  }

  private fun nav(action: String) {
    when (action) {
      "back" -> performGlobalAction(GLOBAL_ACTION_BACK)
      "home" -> performGlobalAction(GLOBAL_ACTION_HOME)
      "recents" -> performGlobalAction(GLOBAL_ACTION_RECENTS)
      "notifications" -> performGlobalAction(GLOBAL_ACTION_NOTIFICATIONS)
      "quick" -> performGlobalAction(GLOBAL_ACTION_QUICK_SETTINGS)
      "power" -> performGlobalAction(GLOBAL_ACTION_POWER_DIALOG)
      "lock" -> performGlobalAction(GLOBAL_ACTION_LOCK_SCREEN)
      "wake" -> { remoteWake = SystemClock.uptimeMillis(); WakeActivity.wake(this, unlock = false) }
      "unlock" -> { remoteWake = SystemClock.uptimeMillis(); WakeActivity.wake(this, unlock = true) }
    }
  }

  // ── typing ────────────────────────────────────────────────────────────────

  private fun key(code: String, key: String) {
    if (code.startsWith("Control") || code.startsWith("Alt") || code.startsWith("Meta") || code.startsWith("Shift")) {
      modifiers.add(code)
      return
    }
    val ctrl = modifiers.any { it.startsWith("Control") || it.startsWith("Meta") }
    val alt = modifiers.any { it.startsWith("Alt") }
    val node = focused()
    when {
      code == "Escape" || code == "BrowserBack" -> performGlobalAction(GLOBAL_ACTION_BACK)
      code == "BrowserHome" -> performGlobalAction(GLOBAL_ACTION_HOME)
      ctrl && code == "KeyC" -> node?.performAction(AccessibilityNodeInfo.ACTION_COPY)
      ctrl && code == "KeyX" -> node?.performAction(AccessibilityNodeInfo.ACTION_CUT)
      ctrl && code == "KeyV" -> node?.performAction(AccessibilityNodeInfo.ACTION_PASTE)
      ctrl && code == "KeyA" -> node?.let { select(it, 0, text(it).length) }
      code == "Backspace" -> node?.let { delete(it, before = true) }
      code == "Delete" -> node?.let { delete(it, before = false) }
      code == "Enter" || code == "NumpadEnter" -> node?.let {
        if (it.isMultiLine) insert("\n") else it.performAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.id)
      }
      code == "Tab" -> insert("\t")
      code == "ArrowLeft" -> node?.let { moveCursor(it, -1) }
      code == "ArrowRight" -> node?.let { moveCursor(it, 1) }
      !ctrl && !alt && key.length == 1 -> insert(key)
    }
  }

  private fun focused(): AccessibilityNodeInfo? =
    findFocus(AccessibilityNodeInfo.FOCUS_INPUT) ?: rootInActiveWindow?.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)

  // Android won't let a service read a password field or add one character
  // to it: the only way to type into one is to set its whole text. So what the
  // viewer has typed into the password field being edited is held here, in
  // memory only, for as long as that field is being typed in. It is wiped as
  // soon as typing moves to another field, when the session ends, and after
  // a minute without a key. It is never written anywhere or sent back.
  private var passwordField: Int? = null
  private val typedPassword = StringBuilder()
  private val forgetTyped = Runnable { forgetPassword() }

  fun forgetPassword() {
    for (i in typedPassword.indices) typedPassword.setCharAt(i, '\u0000')
    typedPassword.setLength(0)
    passwordField = null
  }

  private fun text(node: AccessibilityNodeInfo): String {
    main.removeCallbacks(forgetTyped)
    if (node.isPassword) {
      if (passwordField != node.hashCode()) { forgetPassword(); passwordField = node.hashCode() }
      main.postDelayed(forgetTyped, 60_000)
      return typedPassword.toString()
    }
    forgetPassword()
    if (node.isShowingHintText) return ""
    return node.text?.toString() ?: ""
  }

  private fun cursor(node: AccessibilityNodeInfo, text: String): Pair<Int, Int> {
    if (node.isPassword) return Pair(text.length, text.length)
    val a = node.textSelectionStart
    val b = node.textSelectionEnd
    if (a < 0 || b < 0) return Pair(text.length, text.length)
    return Pair(min(a, b).coerceIn(0, text.length), max(a, b).coerceIn(0, text.length))
  }

  private fun setText(node: AccessibilityNodeInfo, value: String, caret: Int) {
    if (node.isPassword) { typedPassword.setLength(0); typedPassword.append(value) }
    val args = Bundle().apply { putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, value) }
    node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
    select(node, caret, caret)
  }

  private fun select(node: AccessibilityNodeInfo, start: Int, end: Int) {
    val args = Bundle().apply {
      putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, start)
      putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, end)
    }
    node.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, args)
  }

  private fun insert(s: String) {
    if (s.isEmpty()) return
    val node = focused() ?: return
    val text = text(node)
    val (a, b) = cursor(node, text)
    setText(node, text.substring(0, a) + s + text.substring(b), a + s.length)
  }

  private fun delete(node: AccessibilityNodeInfo, before: Boolean) {
    val text = text(node)
    val (a, b) = cursor(node, text)
    when {
      a != b -> setText(node, text.substring(0, a) + text.substring(b), a)
      before && a > 0 -> setText(node, text.substring(0, a - 1) + text.substring(a), a - 1)
      !before && a < text.length -> setText(node, text.substring(0, a) + text.substring(a + 1), a)
    }
  }

  private fun moveCursor(node: AccessibilityNodeInfo, step: Int) {
    val text = text(node)
    val (a, _) = cursor(node, text)
    val to = (a + step).coerceIn(0, text.length)
    select(node, to, to)
  }

  // ── the lock screen's PIN pad ─────────────────────────────────────────────
  // Each key the viewer presses is pressed here at once, on the lock screen's
  // own keys. Nothing is kept: a PIN never stays in OwnDesk.

  private fun pin(d: String) {
    val names = when (d) {
      "ok" -> listOf("ok", "enter", "done", "confirm", "unlock")
      "del" -> listOf("delete", "backspace", "del", "erase")
      else -> listOf(d)
    }
    val key = findKey(names)
    if (key == null) {
      // Not showing the PIN entry yet: wake the phone and ask for it.
      remoteWake = SystemClock.uptimeMillis()
      WakeActivity.wake(this, unlock = true)
      Bridge.sendJson(JSONObject().put("t", "notice").put("s", "Opening the phone's PIN entry. Press the key again once the PIN pad shows."))
      return
    }
    var target: AccessibilityNodeInfo? = key
    while (target != null && !target.isClickable) target = target.parent
    (target ?: key).performAction(AccessibilityNodeInfo.ACTION_CLICK)
  }

  private fun findKey(names: List<String>): AccessibilityNodeInfo? {
    val roots = windows.mapNotNull { it.root } + listOfNotNull(rootInActiveWindow)
    for (root in roots) {
      val queue = ArrayDeque<AccessibilityNodeInfo>()
      queue.add(root)
      var seen = 0
      while (queue.isNotEmpty() && seen < 600) {
        val node = queue.removeFirst()
        seen++
        val label = (node.contentDescription ?: node.text)?.toString()?.trim()?.lowercase()
        if (label != null && names.any { label == it || (it.length == 1 && label.startsWith("$it ")) }) return node
        for (i in 0 until node.childCount) node.getChild(i)?.let { queue.add(it) }
      }
    }
    return null
  }
}
