package io.github.benmprojects.owndesk

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.util.Log
import org.json.JSONObject
import kotlin.concurrent.thread

// The phone's sound for the viewer: what apps play (media, games and the like;
// apps can opt out, and calls are never included), captured through screen
// sharing, encoded as Opus, and sent to the Rust side through the Bridge.
// Only in smooth mode: Android ties sound capture to screen sharing.
object AudioCapture {
  private const val TAG = "OwnDeskAudio"
  private const val RATE = 48000
  @Volatile private var running = false

  fun allowed(context: Context) =
    context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

  fun start(context: Context, projection: MediaProjection?): String? {
    if (running) return null
    if (projection == null) return "Sound from the phone needs smooth video: choose Smooth first (Android only shares sound along with the screen)."
    if (!allowed(context)) return "Allow OwnDesk to capture sound on the phone first: OwnDesk > This phone > Phone sound."
    running = true
    thread(name = "owndesk-audio", isDaemon = true) { run(projection) }
    return null
  }

  fun stop() {
    running = false
  }

  @SuppressLint("MissingPermission")
  private fun run(projection: MediaProjection) {
    var record: AudioRecord? = null
    var codec: MediaCodec? = null
    try {
      val config = AudioPlaybackCaptureConfiguration.Builder(projection)
        .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
        .addMatchingUsage(AudioAttributes.USAGE_GAME)
        .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
        .build()
      val format = AudioFormat.Builder()
        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
        .setSampleRate(RATE)
        .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
        .build()
      val frame = RATE / 50 * 4 // 20 ms of 16-bit stereo
      record = AudioRecord.Builder()
        .setAudioFormat(format)
        .setBufferSizeInBytes(frame * 8)
        .setAudioPlaybackCaptureConfig(config)
        .build()
      val opus = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, RATE, 2).apply {
        setInteger(MediaFormat.KEY_BIT_RATE, 128_000)
      }
      codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
      codec.configure(opus, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
      codec.start()
      record.startRecording()
      Bridge.sendJson(JSONObject().put("t", "audio").put("on", true))
      val pcm = ByteArray(frame)
      val info = MediaCodec.BufferInfo()
      var samples = 0L
      while (running) {
        val read = record.read(pcm, 0, pcm.size)
        if (read <= 0) continue
        val input = codec.dequeueInputBuffer(20_000)
        if (input >= 0) {
          val buffer = codec.getInputBuffer(input)!!
          buffer.clear()
          buffer.put(pcm, 0, read)
          codec.queueInputBuffer(input, 0, read, samples * 1_000_000 / RATE, 0)
          samples += read / 4
        }
        while (true) {
          val output = codec.dequeueOutputBuffer(info, 0)
          if (output < 0) break
          if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0 && info.size > 0) {
            val data = ByteArray(info.size)
            val buffer = codec.getOutputBuffer(output)!!
            buffer.position(info.offset)
            buffer.get(data)
            Bridge.sendAudio(info.presentationTimeUs, data)
          }
          codec.releaseOutputBuffer(output, false)
        }
      }
    } catch (e: Exception) {
      Log.w(TAG, "sound stopped: ${e.message}")
      Bridge.sendJson(JSONObject().put("t", "notice").put("s", "Sound from the phone stopped: ${e.message}"))
    } finally {
      running = false
      try { record?.stop() } catch (_: Exception) {}
      record?.release()
      try { codec?.stop() } catch (_: Exception) {}
      codec?.release()
      Bridge.sendJson(JSONObject().put("t", "audio").put("on", false))
    }
  }
}
