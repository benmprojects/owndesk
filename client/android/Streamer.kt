package io.github.benmprojects.owndesk

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.text.LineBreaker
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.Layout
import android.text.StaticLayout
import android.text.TextPaint
import android.util.Log
import android.view.Surface
import android.view.WindowManager
import kotlin.concurrent.thread
import kotlin.math.max
import kotlin.math.min

// Makes the phone's picture: H.264 from the hardware encoder, fed either by
// Accessibility screenshots (about one a second; needs no prompt) or, after
// the person allows screen sharing, by a mirror of the screen (smooth, until
// the phone next locks). Frames go to the Rust side through the Bridge.
object Streamer {
  private const val TAG = "OwnDeskStreamer"
  private const val MAX_EDGE = 1920
  private const val BITRATE = 6_000_000
  private const val SNAPSHOT_EVERY_MS = 1000L

  @Volatile var width = 0
    private set
  @Volatile var height = 0
    private set
  @Volatile private var running = false
  @Volatile private var codec: MediaCodec? = null
  private var input: Surface? = null
  private var display: VirtualDisplay? = null
  @Volatile private var projection: MediaProjection? = null
  private val lock = Any()
  private lateinit var context: Context
  private val main = Handler(Looper.getMainLooper())

  // Black-screen mode (OwnDeskAccessibility): the phone's own screen is
  // covered, so the picture can't come from mirroring it.
  private fun blackout() = OwnDeskAccessibility.instance?.blackoutWanted == true
  @Volatile private var mirroring = false

  fun mode(): String = when {
    !running -> "idle"
    mirroring -> "smooth"
    else -> "snapshot"
  }

  fun running() = running

  // Black-screen mode was turned on or off: change where the picture comes from.
  fun sourceChanged() {
    synchronized(lock) {
      if (!running) return
      if ((projection != null && !blackout()) != mirroring) { close(); open() }
    }
  }

  fun smoothAvailable() = projection != null

  fun projectionNow(): MediaProjection? = projection

  fun start(ctx: Context) {
    synchronized(lock) {
      context = ctx.applicationContext
      if (running) { keyframe(); return }
      running = true
      try {
        open()
      } catch (e: Throwable) {
        running = false
        close()
        throw e
      }
    }
    watchRotation()
  }

  fun stop() {
    synchronized(lock) {
      if (!running) return
      running = false
      close()
      // Keep the screen mirror (Android allows only one per permission): the
      // next viewer gets smooth video again without another prompt.
      display?.surface = null
      // Nobody is watching: stop following the screen's rotation.
      rotation?.let { context.getSystemService(DisplayManager::class.java).unregisterDisplayListener(it) }
      rotation = null
    }
    Bridge.sendState()
  }

  fun keyframe() {
    try {
      codec?.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
    } catch (_: Exception) {}
  }

  // Screen sharing was allowed (Projection): switch to smooth video.
  fun useProjection(ctx: Context, granted: MediaProjection) {
    granted.registerCallback(object : MediaProjection.Callback() {
      override fun onStop() {
        // Android ends screen sharing when the phone locks: back to snapshots.
        synchronized(lock) {
          if (projection !== granted) return
          projection = null
          AudioCapture.stop()
          display?.release()
          display = null
          if (running) { close(); open() }
        }
        Bridge.sendState()
      }
    }, main)
    synchronized(lock) {
      context = ctx.applicationContext
      projection?.stop()
      projection = granted
      display = null
      if (running) { close(); open() }
    }
    Bridge.sendState()
  }

  private fun screenSize(): Pair<Int, Int> {
    val bounds = context.getSystemService(WindowManager::class.java).maximumWindowMetrics.bounds
    return Pair(bounds.width(), bounds.height())
  }

  private fun encodedSize(w: Int, h: Int): Pair<Int, Int> {
    val scale = min(1.0, MAX_EDGE.toDouble() / max(w, h))
    // Encoders want sizes in whole 16-pixel blocks.
    return Pair(max(16, (w * scale).toInt() / 16 * 16), max(16, (h * scale).toInt() / 16 * 16))
  }

  private fun open() {
    val (sw, sh) = screenSize()
    val (w, h) = encodedSize(sw, sh)
    width = w
    height = h
    val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
      setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
      setInteger(MediaFormat.KEY_BIT_RATE, BITRATE)
      setInteger(MediaFormat.KEY_FRAME_RATE, 30)
      setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
      // Keep sending (the last picture again) while nothing changes, so a
      // viewer that joins or loses a packet recovers quickly.
      setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 250_000)
      setInteger(MediaFormat.KEY_PROFILE, MediaCodecInfo.CodecProfileLevel.AVCProfileBaseline)
      setInteger(MediaFormat.KEY_PRIORITY, 0)
    }
    val granted = if (blackout()) null else projection
    mirroring = granted != null
    Diag.log("encoder ${w}x$h for screen ${sw}x$sh, ${if (granted != null) "smooth" else "snapshots"}")
    val encoder = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
    encoder.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
    val surface = encoder.createInputSurface()
    encoder.start()
    codec = encoder
    input = surface
    thread(name = "owndesk-encoder", isDaemon = true) { drain(encoder) }
    if (granted != null) {
      val dpi = context.resources.displayMetrics.densityDpi
      val mirror = display
      if (mirror == null) {
        display = granted.createVirtualDisplay(
          "OwnDesk", w, h, dpi, DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, surface, null, null,
        )
      } else {
        mirror.resize(w, h, dpi)
        mirror.surface = surface
      }
    } else {
      thread(name = "owndesk-snapshots", isDaemon = true) { snapshots(encoder, surface) }
    }
    Bridge.sendState()
  }

  private fun close() {
    val encoder = codec
    codec = null
    display?.surface = null
    try { encoder?.stop() } catch (_: Exception) {}
    try { encoder?.release() } catch (_: Exception) {}
    input?.release()
    input = null
  }

  // Encoded frames out to the viewer (through Rust).
  private fun drain(encoder: MediaCodec) {
    val info = MediaCodec.BufferInfo()
    var config: ByteArray? = null
    while (codec === encoder) {
      val index = try { encoder.dequeueOutputBuffer(info, 100_000) } catch (_: Exception) { break }
      if (index < 0) continue
      try {
        val buffer = encoder.getOutputBuffer(index)
        if (buffer != null && info.size > 0) {
          val data = ByteArray(info.size)
          buffer.position(info.offset)
          buffer.get(data)
          if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
            config = data
          } else {
            val key = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
            Diag.framesOut++
            if (Diag.framesOut == 1L || key) Diag.log("frame ${Diag.framesOut} out (${data.size} bytes${if (key) ", key" else ""})")
            Bridge.sendVideo(info.presentationTimeUs, key, if (key && config != null) config + data else data)
          }
        }
        encoder.releaseOutputBuffer(index, false)
      } catch (e: Exception) {
        Diag.log("encoder output stopped: ${e.message}")
        break
      }
    }
  }

  // Snapshot mode: an Accessibility screenshot about once a second.
  private fun snapshots(encoder: MediaCodec, surface: Surface) {
    var size = screenSize()
    while (codec === encoder) {
      val started = SystemClock.uptimeMillis()
      val service = OwnDeskAccessibility.instance
      // The viewer sees the state (and this log) once a second.
      Bridge.sendState()
      if (service == null) {
        message(surface, "Turn on OwnDesk's Accessibility service on the phone to see its screen.\n\nOn the phone: OwnDesk > This phone > Screen and touch.")
      } else if (PhoneState.read(context).optBoolean("locked")) {
        // The lock screen is hidden from screenshots (or comes out black).
        message(surface, "The phone is locked.\n\nAndroid hides the lock screen. Choose Unlock and type the phone's PIN on the pad.")
      } else if (service.blackoutShown()) {
        // The screen is covered: take the windows underneath, one by one.
        when (val shot = service.screenshotWindows()) {
          is OwnDeskAccessibility.Shot.Layers -> layers(surface, shot.layers, size)
          is OwnDeskAccessibility.Shot.Secure -> message(surface, "This app hides its screen (Android's secure window), so it can't be shown.")
          else -> Diag.log("window screenshot failed")
        }
      } else {
        when (val shot = service.screenshot()) {
          is OwnDeskAccessibility.Shot.Picture -> picture(surface, shot.bitmap)
          is OwnDeskAccessibility.Shot.Secure -> message(surface, if (PhoneState.read(context).optBoolean("locked"))
            "The phone is locked.\n\nAndroid hides the lock screen from screenshots. Use the PIN pad to unlock it." else
            "This app hides its screen (Android's secure window), so it can't be shown.")
          else -> Diag.log("screenshot failed")
        }
      }
      // A rotated phone needs a new encoder of the other shape.
      val now = screenSize()
      if (now != size) {
        size = now
        main.post { synchronized(lock) { if (running && codec === encoder) { close(); open() } } }
        return
      }
      val wait = SNAPSHOT_EVERY_MS - (SystemClock.uptimeMillis() - started)
      if (wait > 0) SystemClock.sleep(wait)
    }
  }

  private fun picture(surface: Surface, bitmap: Bitmap) {
    draw(surface) { canvas ->
      Diag.drawn++
      canvas.drawColor(Color.BLACK)
      val paint = Paint(Paint.FILTER_BITMAP_FLAG)
      canvas.drawBitmap(bitmap, null, Rect(0, 0, width, height), paint)
    }
    bitmap.recycle()
  }

  // The windows under the black overlay, each drawn where it sits on screen.
  private fun layers(surface: Surface, layers: List<Pair<Rect, Bitmap>>, screen: Pair<Int, Int>) {
    val sx = width.toFloat() / screen.first
    val sy = height.toFloat() / screen.second
    draw(surface) { canvas ->
      Diag.drawn++
      canvas.drawColor(Color.BLACK)
      val paint = Paint(Paint.FILTER_BITMAP_FLAG)
      for ((bounds, bitmap) in layers) {
        if (bitmap.isRecycled) continue
        val to = Rect((bounds.left * sx).toInt(), (bounds.top * sy).toInt(), (bounds.right * sx).toInt(), (bounds.bottom * sy).toInt())
        canvas.drawBitmap(bitmap, null, to, paint)
      }
    }
  }

  private fun message(surface: Surface, text: String) {
    draw(surface) { canvas ->
      Diag.drawn++
      canvas.drawColor(Color.rgb(14, 17, 22))
      val paint = TextPaint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.rgb(231, 236, 241); textSize = width / 22f }
      val margin = width / 10
      val layout = StaticLayout.Builder.obtain(text, 0, text.length, paint, width - 2 * margin)
        .setAlignment(Layout.Alignment.ALIGN_CENTER)
        .setBreakStrategy(LineBreaker.BREAK_STRATEGY_HIGH_QUALITY)
        .build()
      canvas.translate(margin.toFloat(), (height - layout.height) / 2f)
      layout.draw(canvas)
    }
  }

  private fun draw(surface: Surface, paint: (Canvas) -> Unit) {
    try {
      val canvas = surface.lockHardwareCanvas()
      try { paint(canvas) } finally { surface.unlockCanvasAndPost(canvas) }
    } catch (e: Exception) {
      Diag.log("could not draw a frame: ${e.javaClass.simpleName}: ${e.message}")
    }
  }

  // In smooth mode the mirror follows the screen; rotate the encoder with it.
  // The listener is there while a viewer is watching (start to stop).
  private var rotation: DisplayManager.DisplayListener? = null
  private fun watchRotation() {
    synchronized(lock) {
      if (!running || rotation != null) return
      val manager = context.getSystemService(DisplayManager::class.java)
      var size = screenSize()
      val listener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(id: Int) {}
        override fun onDisplayRemoved(id: Int) {}
        override fun onDisplayChanged(id: Int) {
          val now = screenSize()
          if (now == size) return
          size = now
          synchronized(lock) { if (running && projection != null) { close(); open() } }
        }
      }
      manager.registerDisplayListener(listener, main)
      rotation = listener
    }
  }
}
