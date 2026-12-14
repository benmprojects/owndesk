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

    // After the phone's screen goes off, how long the viewer can't turn it
    // back on while the black screen is wanted (see remoteWaking).
    private const val AT_PHONE_MS = 3000L

    // The packages that draw the lock screen and its PIN pad: Android's System
    // UI (Samsung's One UI included), and the separate keyguard of old versions.
    private val LOCK_SCREEN = setOf("com.android.systemui", "com.android.keyguard")

    // What lock screens call the PIN pad's delete key.
    private val DELETE_KEY = listOf("delete", "backspace", "del", "erase")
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
    reportedOn = getSystemService(android.os.PowerManager::class.java).isInteractive
    Bridge.sendState()
    // Android starts this service again after a restart (or if it ended the
    // app): bring the phone host back if it was on, without anyone opening
    // OwnDesk. The app opens in the background and goes straight back.
    main.postDelayed({
      // On, or locked by IT (which keeps it on).
      val on = java.io.File(dataDir, "host/enabled").exists() || OwnDeskAdmin.locked(this)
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
    shutDown()
    Bridge.sendState()
    return super.onUnbind(intent)
  }

  override fun onDestroy() {
    shutDown()
    super.onDestroy()
  }

  // The service is being turned off or ended: the black screen goes with it,
  // and nothing of a session is kept. (Android calls this on the main thread.)
  private fun shutDown() {
    instance = null
    main.removeCallbacks(forgetTyped)
    main.removeCallbacks(swipeForPin)
    forgetPassword()
    modifiers.clear()
    stroke = null
    lockOnEnd = false
    blackoutWanted = false
    try { applyBlackout() } catch (_: Throwable) {}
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
  // When the viewer last asked to wake a sleeping screen (Wake, Unlock). It
  // explains the next time the screen comes on, and only that one time; 0
  // when there is nothing to explain.
  @Volatile private var remoteWake = 0L
  // When the screen last went off.
  @Volatile private var wentOff = 0L
  // Whether Android last reported the screen on or off here. That report
  // follows the screen by a fraction of a second.
  @Volatile private var reportedOn = true
  // When a wake was first asked for with the screen off and that not yet
  // reported; 0 when there is no such wait.
  @Volatile private var unreported = 0L
  // The viewer asked for the phone to be locked when its session ends.
  @Volatile private var lockOnEnd = false

  fun blackoutShown() = blackShown

  fun setBlackout(on: Boolean) {
    main.post {
      blackoutWanted = on
      applyBlackout()
    }
  }

  // "Lock when I disconnect": the viewer asks for the phone to be locked when
  // its session ends, however it ends (a lost connection included).
  fun setLockOnEnd(on: Boolean) {
    lockOnEnd = on
  }

  // The viewer's session is over (Bridge): nothing of it stays behind. Keys
  // it still held (Ctrl, Shift) are let go, so they don't act on the next one.
  fun sessionEnded() {
    main.post {
      main.removeCallbacks(forgetTyped)
      main.removeCallbacks(swipeForPin)
      forgetPassword()
      modifiers.clear()
      stroke = null
      blackoutWanted = false
      applyBlackout()
      if (lockOnEnd) {
        lockOnEnd = false
        performGlobalAction(GLOBAL_ACTION_LOCK_SCREEN)
        Diag.log("locked: the viewer asked for that when its session ends")
      }
    }
  }

  // The viewer asks to wake the screen (Wake, Unlock, or a PIN key with no PIN
  // pad showing). False when it must not, which is just after the screen went
  // off while the black screen is wanted. With the viewer unable to turn the
  // screen on in those moments, a screen that comes straight back on was
  // turned on at the phone: pressing the power button twice always shows the
  // screen, however often the viewer asks to wake it.
  fun remoteWaking(): Boolean {
    val now = SystemClock.uptimeMillis()
    val off = !getSystemService(android.os.PowerManager::class.java).isInteractive
    // "Only just gone off" starts when the screen does, not when Android
    // reports it here a moment later: until that report comes (the screen is
    // off, and the last report said on), `wentOff` is still the time before.
    // Should the report never come, the wait for it ends by itself.
    if (off && reportedOn) {
      if (unreported == 0L) unreported = now
      if (now - unreported >= AT_PHONE_MS) {
        reportedOn = false
        wentOff = unreported
      }
    } else {
      unreported = 0L
    }
    if (blackoutWanted && (now - wentOff < AT_PHONE_MS || (off && reportedOn))) {
      Bridge.sendJson(JSONObject().put("t", "notice").put("s", "The phone's screen has only just gone off. Try again in a few seconds."))
      return false
    }
    // Only a wake that can turn the screen on counts: asking while the screen
    // is already on must not explain a later press of the power button.
    if (off) remoteWake = now
    return true
  }

  // The screen turned on or off (Bridge's receiver). Off: uncover. On: cover
  // again if the viewer woke it; if someone at the phone did, leave it shown.
  fun screenChanged(on: Boolean) {
    main.post {
      val now = SystemClock.uptimeMillis()
      reportedOn = on
      unreported = 0L
      if (!on) {
        wentOff = now
        // A wake asked for before the screen went off isn't why it next comes on.
        remoteWake = 0L
      } else {
        val byViewer = remoteWake != 0L && now - remoteWake <= 8000
        remoteWake = 0L
        if (blackoutWanted && !byViewer) blackoutWanted = false
      }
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
      "wake" -> if (remoteWaking()) WakeActivity.wake(this, unlock = false)
      "unlock" -> if (remoteWaking()) openPinEntry()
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
      ctrl && code == "KeyX" -> node?.let { it.performAction(AccessibilityNodeInfo.ACTION_CUT); changedUnseen(it) }
      ctrl && code == "KeyV" -> node?.let { it.performAction(AccessibilityNodeInfo.ACTION_PASTE); changedUnseen(it) }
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
  private val typedPassword = Typed()
  // True when the password field being edited holds text that didn't come
  // through here (something was pasted into it, or cut from it), so what was
  // typed no longer says what the field holds. That text is never read or
  // kept: only this mark is. See holdsUnseen.
  private var passwordUnseen = false
  private var unseenTold = 0L
  // After a minute without a key. (The field and the mark above are not
  // secrets, and stay until typing moves on.)
  private val forgetTyped = Runnable { typedPassword.wipe() }

  // What has been typed into a password field, in an array of characters that
  // is overwritten with zeros when it is wiped, shortened or outgrown. (A
  // String can't be overwritten, and a StringBuilder leaves its old contents
  // behind.) The field is given this object itself, not a copy of the text.
  private class Typed : CharSequence {
    private var held = CharArray(64)
    private var used = 0

    override val length: Int get() = used

    override fun get(index: Int): Char {
      if (index < 0 || index >= used) throw IndexOutOfBoundsException()
      return held[index]
    }

    override fun subSequence(startIndex: Int, endIndex: Int): CharSequence {
      if (startIndex < 0 || endIndex > used || startIndex > endIndex) throw IndexOutOfBoundsException()
      return String(held, startIndex, endIndex - startIndex)
    }

    // The one copy that can't be avoided: Android calls this when the text
    // is sent to the app that owns the field (see replace, below).
    override fun toString(): String = String(held, 0, used)

    // Puts `with` in place of the characters from `from` up to `to`.
    fun replace(from: Int, to: Int, with: String) {
      val a = from.coerceIn(0, used)
      val b = to.coerceIn(a, used)
      val size = a + with.length + (used - b)
      val next = if (size > held.size) CharArray(max(size, held.size * 2)) else held
      if (next !== held) System.arraycopy(held, 0, next, 0, a)
      System.arraycopy(held, b, next, a + with.length, used - b)
      for (i in with.indices) next[a + i] = with[i]
      if (next !== held) {
        held.fill('\u0000')
        held = next
      } else if (size < used) {
        held.fill('\u0000', size, used)
      }
      used = size
    }

    fun wipe() {
      held.fill('\u0000')
      used = 0
    }
  }

  fun forgetPassword() {
    typedPassword.wipe()
    passwordField = null
    passwordUnseen = false
  }

  // The text of the field being typed in. For a password field that is what
  // has been typed (the mirror itself, not a copy of it).
  private fun text(node: AccessibilityNodeInfo): CharSequence {
    main.removeCallbacks(forgetTyped)
    if (node.isPassword) {
      if (passwordField != node.hashCode()) { forgetPassword(); passwordField = node.hashCode() }
      main.postDelayed(forgetTyped, 60_000)
      return typedPassword
    }
    forgetPassword()
    if (node.isShowingHintText) return ""
    return node.text?.toString() ?: ""
  }

  // Paste and cut change a field without its text passing through here. For a
  // password field, what was typed is wiped and the field is marked as
  // holding text OwnDesk hasn't seen. (Marked even if Android reports that
  // nothing was pasted: the mark only costs clearing the field to type again.)
  private fun changedUnseen(node: AccessibilityNodeInfo) {
    if (!node.isPassword) return
    main.removeCallbacks(forgetTyped)
    forgetPassword()
    passwordField = node.hashCode()
    passwordUnseen = true
  }

  // True when typing into this field must not go ahead: it is a password
  // field holding text OwnDesk hasn't seen, and typing sets a field's whole
  // text, so a key would replace what was pasted. The viewer is told (at most
  // every few seconds). Call after text(), which says which field this is.
  private fun holdsUnseen(node: AccessibilityNodeInfo): Boolean {
    if (!node.isPassword || !passwordUnseen) return false
    val now = SystemClock.uptimeMillis()
    if (now - unseenTold > 4000) {
      unseenTold = now
      Bridge.sendJson(JSONObject().put("t", "notice").put("s", "This password field holds pasted text, which OwnDesk can't read, so typing would replace it. Press Backspace to clear the field, then type or paste again."))
    }
    return true
  }

  private fun cursor(node: AccessibilityNodeInfo, text: CharSequence): Pair<Int, Int> {
    if (node.isPassword) return Pair(text.length, text.length)
    val a = node.textSelectionStart
    val b = node.textSelectionEnd
    if (a < 0 || b < 0) return Pair(text.length, text.length)
    return Pair(min(a, b).coerceIn(0, text.length), max(a, b).coerceIn(0, text.length))
  }

  // Puts `with` in place of the field's characters from `from` up to `to`,
  // and the caret at `caret`. `text` is what text() gave for this field.
  private fun replace(node: AccessibilityNodeInfo, text: CharSequence, from: Int, to: Int, with: String, caret: Int) {
    val value: CharSequence = if (node.isPassword) {
      // Changed in place, and handed over as it is: no String of the password
      // is made here. Android makes one (toString) to send it to the field's
      // app; that copy is Android's, and can't be avoided or wiped from here.
      typedPassword.replace(from, to, with)
      typedPassword
    } else {
      val plain = text.toString()
      plain.substring(0, from) + with + plain.substring(to)
    }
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
    if (holdsUnseen(node)) return
    val (a, b) = cursor(node, text)
    replace(node, text, a, b, s, a + s.length)
  }

  private fun delete(node: AccessibilityNodeInfo, before: Boolean) {
    val text = text(node)
    if (node.isPassword && passwordUnseen) {
      // One character of text that can't be read can't be taken out: the
      // field is cleared whole (nothing typed is held for it), and can then
      // be typed in again.
      passwordUnseen = false
      replace(node, text, 0, text.length, "", 0)
      Bridge.sendJson(JSONObject().put("t", "notice").put("s", "The password field was cleared. Text pasted into it can't be edited from here, only removed whole."))
      return
    }
    val (a, b) = cursor(node, text)
    when {
      a != b -> replace(node, text, a, b, "", a)
      before && a > 0 -> replace(node, text, a - 1, a, "", a - 1)
      !before && a < text.length -> replace(node, text, a, a + 1, "", a)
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
      "del" -> DELETE_KEY
      else -> listOf(d)
    }
    val key = findKey(names)
    if (key == null) {
      // Not showing the PIN entry yet: wake the phone and ask for it.
      if (!remoteWaking()) return
      openPinEntry()
      Bridge.sendJson(JSONObject().put("t", "notice").put("s", "Opening the phone's PIN entry. Press the key again once the PIN pad shows."))
      return
    }
    var target: AccessibilityNodeInfo? = key
    while (target != null && !target.isClickable) target = target.parent
    (target ?: key).performAction(AccessibilityNodeInfo.ACTION_CLICK)
  }

  // Brings up the lock screen's PIN entry (Unlock, or a PIN key with no pad
  // showing). Android is asked first (WakeActivity), which does it from a
  // sleeping screen. With the screen already on at the lock screen that
  // request is ignored (seen on Samsung), so if no PIN pad has appeared a
  // moment later, the lock screen is swiped up as a finger would do it.
  fun openPinEntry() {
    WakeActivity.wake(this, unlock = true)
    main.removeCallbacks(swipeForPin)
    main.postDelayed(swipeForPin, 1500)
  }

  private val swipeForPin = Runnable {
    val awake = getSystemService(android.os.PowerManager::class.java).isInteractive
    val locked = getSystemService(android.app.KeyguardManager::class.java).isKeyguardLocked
    if (!awake || !locked || findKey(DELETE_KEY) != null) return@Runnable
    val (w, h) = screen()
    val path = Path().apply { moveTo(w / 2, h * 0.8f); lineTo(w / 2, h * 0.25f) }
    dispatchGesture(GestureDescription.Builder().addStroke(GestureDescription.StrokeDescription(path, 0, 220)).build(), null, null)
    Diag.log("PIN entry: swiped the lock screen up")
  }

  // Looks for a key in the lock screen's own windows only: those whose
  // content belongs to the package that draws the lock screen (Android checks
  // that name against the app that owns the window, so another app can't claim
  // it). A window any other app puts on top, with a "1" or an "OK" of its own
  // in it, is never searched, so a PIN key can't be pressed on it. With no
  // lock screen window there is no key, and nothing is pressed.
  private fun findKey(names: List<String>): AccessibilityNodeInfo? {
    val all = windows.mapNotNull { it.root } + listOfNotNull(rootInActiveWindow)
    val roots = all.filter { (it.packageName?.toString() ?: "") in LOCK_SCREEN }
    if (roots.isEmpty()) {
      Diag.log("PIN key: no lock screen window among ${all.map { it.packageName?.toString() }.distinct()}")
      return null
    }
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
