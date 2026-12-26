package io.github.benmprojects.owndesk

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.util.Log
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.net.InetAddress
import java.net.Socket
import kotlin.concurrent.thread

// The link between the phone host's Rust code (phonehost/bridge.rs) and the
// Android side: one local connection (127.0.0.1 only, opened with a one-time
// token) carrying video out and commands and input in.
//
// Each message: 1 byte type, 4 bytes length (big-endian), then the payload.
//   0  hello     (to Rust)   the token
//   1  json      (both ways) commands in, state out
//   2  video     (to Rust)   8 bytes presentation time (µs), 1 byte keyframe
//                            flag, then one H.264 access unit (Annex B)
//   3  audio     (to Rust)   8 bytes presentation time (µs), then one Opus
//                            packet (20 ms)
object Bridge {
  private const val TAG = "OwnDeskBridge"
  private val lock = Any()
  @Volatile private var out: DataOutputStream? = null
  // Everything sent goes through this queue and one writer thread: Android
  // forbids network writes on the main thread, where the Accessibility
  // service and the screen on/off receiver report from.
  private val queue = java.util.concurrent.LinkedBlockingQueue<ByteArray>(240)
  @Volatile var droppedOut = 0L
  @Volatile private var wanted: Pair<Int, String>? = null
  @Volatile private var worker: Thread? = null
  lateinit var context: Context
    private set
  @Volatile var lastError: String? = null
  @Volatile var received = 0L
  @Volatile var lastOp = ""
  fun connected() = out != null

  private var listening = false

  fun connect(context: Context, port: Int, token: String) {
    this.context = context.applicationContext
    wanted = Pair(port, token)
    if (!listening) {
      listening = true
      // The screen turning on or off, or the phone being unlocked, changes
      // what the viewer shows.
      val filter = IntentFilter().apply {
        addAction(Intent.ACTION_SCREEN_ON)
        addAction(Intent.ACTION_SCREEN_OFF)
        addAction(Intent.ACTION_USER_PRESENT)
      }
      this.context.registerReceiver(object : BroadcastReceiver() {
        override fun onReceive(c: Context, intent: Intent) {
          when (intent.action) {
            Intent.ACTION_SCREEN_OFF -> OwnDeskAccessibility.instance?.screenChanged(false)
            Intent.ACTION_SCREEN_ON -> OwnDeskAccessibility.instance?.screenChanged(true)
          }
          sendState()
        }
      }, filter, Context.RECEIVER_NOT_EXPORTED)
    }
    if (worker?.isAlive == true) return
    worker = thread(name = "owndesk-bridge", isDaemon = true) { run() }
  }

  fun disconnect() {
    wanted = null
    synchronized(lock) { try { out?.close() } catch (_: Exception) {}; out = null }
  }

  private fun run() {
    while (true) {
      val (port, token) = wanted ?: return
      try {
        // 127.0.0.1 exactly: Java's loopback address is ::1 on Android, and the Rust side listens on IPv4.
        Socket(InetAddress.getByAddress(byteArrayOf(127, 0, 0, 1)), port).use { socket ->
          socket.tcpNoDelay = true
          val output = DataOutputStream(BufferedOutputStream(socket.getOutputStream(), 1 shl 16))
          queue.clear()
          val hello = token.toByteArray()
          output.writeByte(0)
          output.writeInt(hello.size)
          output.write(hello)
          output.flush()
          synchronized(lock) { out = output }
          lastError = null
          val writer = thread(name = "owndesk-bridge-out", isDaemon = true) {
            try {
              while (out === output) {
                val packet = queue.poll(500, java.util.concurrent.TimeUnit.MILLISECONDS) ?: continue
                output.write(packet)
                output.flush()
              }
            } catch (e: Exception) {
              lastError = "write: ${e.javaClass.simpleName}: ${e.message}"
              try { socket.close() } catch (_: Exception) {}
            }
          }
          sendState()
          val input = DataInputStream(BufferedInputStream(socket.getInputStream()))
          while (true) {
            val type = input.readUnsignedByte()
            val length = input.readInt()
            if (length < 0 || length > (1 shl 20)) break
            val payload = ByteArray(length)
            input.readFully(payload)
            if (type == 1) handle(JSONObject(String(payload)))
          }
        }
      } catch (e: Exception) {
        lastError = "${e.javaClass.simpleName}: ${e.message}"
        Log.i(TAG, "bridge closed: ${e.message}")
      }
      synchronized(lock) { out = null }
      // The link is gone, and any session with it: stop everything that
      // records the phone (picture and sound), and keep nothing of the session.
      Streamer.stop()
      AudioCapture.stop()
      OwnDeskAccessibility.instance?.sessionEnded()
      if (wanted == null) return
      Thread.sleep(1000)
    }
  }

  // Queues one message for the writer thread (safe from any thread). If the
  // Rust side isn't keeping up, video is dropped rather than held.
  private fun send(type: Int, payload: ByteArray) {
    if (out == null) return
    val packet = ByteArray(5 + payload.size)
    packet[0] = type.toByte()
    for (i in 0 until 4) packet[1 + i] = (payload.size ushr (24 - 8 * i)).toByte()
    System.arraycopy(payload, 0, packet, 5, payload.size)
    if (!queue.offer(packet)) {
      droppedOut++
      if (type == 1) { queue.clear(); queue.offer(packet) }
    }
  }

  fun sendJson(message: JSONObject) = send(1, message.toString().toByteArray())

  fun sendVideo(ptsUs: Long, key: Boolean, data: ByteArray) {
    val payload = ByteArray(9 + data.size)
    for (i in 0 until 8) payload[i] = (ptsUs ushr (56 - 8 * i)).toByte()
    payload[8] = if (key) 1 else 0
    System.arraycopy(data, 0, payload, 9, data.size)
    send(2, payload)
  }

  fun sendAudio(ptsUs: Long, data: ByteArray) {
    val payload = ByteArray(8 + data.size)
    for (i in 0 until 8) payload[i] = (ptsUs ushr (56 - 8 * i)).toByte()
    System.arraycopy(data, 0, payload, 8, data.size)
    send(3, payload)
  }

  // What the viewer shows about the phone: how the picture is made, whether
  // the phone is locked or asleep, and what still needs turning on.
  fun sendState() {
    if (!this::context.isInitialized) return
    val state = PhoneState.read(context)
    state.put("t", "phone")
    sendJson(state)
  }

  // A command that fails is reported to the viewer, and the link stays up.
  private fun handle(message: JSONObject) {
    received++
    lastOp = message.optString("op")
    try {
      dispatch(message)
    } catch (e: Throwable) {
      Log.w(TAG, "${message.optString("op")} failed", e)
      lastError = "${message.optString("op")}: ${e.javaClass.simpleName}: ${e.message}"
      sendJson(JSONObject().put("t", "notice").put("s", "The phone couldn't ${message.optString("op")}: ${e.javaClass.simpleName}: ${e.message}"))
    }
  }

  private fun dispatch(message: JSONObject) {
    when (message.optString("op")) {
      "start" -> Streamer.start(context)
      "stop" -> {
        Streamer.stop()
        AudioCapture.stop()
        OwnDeskAccessibility.instance?.sessionEnded()
      }
      "blackout" -> OwnDeskAccessibility.instance?.setBlackout(message.optBoolean("on"))
      "lockend" -> OwnDeskAccessibility.instance?.setLockOnEnd(message.optBoolean("on"))
      "keyframe" -> Streamer.keyframe()
      "smooth" -> Projection.request(context)
      "input" -> OwnDeskAccessibility.instance?.input(message.getJSONObject("e"))
      "wake" -> {
        // The Accessibility service may refuse (just after the screen went
        // off under the black screen: see remoteWaking).
        val service = OwnDeskAccessibility.instance
        val unlock = message.optBoolean("unlock")
        if (service == null) WakeActivity.wake(context, unlock)
        else if (service.remoteWaking()) { if (unlock) service.openPinEntry() else WakeActivity.wake(context, unlock = false) }
      }
      "state" -> sendState()
      "sound" -> {
        if (message.optBoolean("on")) {
          val why = AudioCapture.start(context, Streamer.projectionNow())
          if (why != null) sendJson(JSONObject().put("t", "audio").put("on", false).put("why", why))
        } else {
          AudioCapture.stop()
        }
      }
      "clip" -> Files.setClipboard(context, message.optString("text"), message.optBoolean("private"))
      "save" -> thread(isDaemon = true) { Files.saveToDownloads(context, message.optString("path"), message.optString("name"), message.optString("id")) }
    }
  }
}
