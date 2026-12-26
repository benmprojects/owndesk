package io.github.benmprojects.owndesk

import android.content.ClipData
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.os.PersistableBundle
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import org.json.JSONObject
import java.io.File

// Clipboard and files from a viewer to the phone. (The other way round
// Android doesn't allow: a background app can't read the clipboard, and
// OwnDesk doesn't browse the phone's files.)
object Files {
  private val main = Handler(Looper.getMainLooper())

  // Android's own mark for passwords (ClipDescription.EXTRA_IS_SENSITIVE,
  // named there since Android 13): the preview shows dots instead of the text.
  private const val SENSITIVE = "android.content.extra.IS_SENSITIVE"

  fun clipboardIsPrivate(context: Context): Boolean =
    context.getSystemService(ClipboardManager::class.java).primaryClipDescription?.extras?.getBoolean(SENSITIVE) == true

  fun putOnClipboard(context: Context, text: String, private: Boolean) {
    val clip = ClipData.newPlainText("OwnDesk", text)
    if (private) clip.description.extras = PersistableBundle().apply { putBoolean(SENSITIVE, true) }
    context.getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
  }

  fun setClipboard(context: Context, text: String, private: Boolean) {
    main.post {
      // Android can refuse (very long text, for one): say so, rather than
      // let it end the app or pass unnoticed.
      try {
        putOnClipboard(context, text, private)
      } catch (e: Exception) {
        Bridge.sendJson(JSONObject().put("t", "notice").put("s", "The phone couldn't take that on its clipboard: ${e.javaClass.simpleName}"))
      }
    }
  }

  // The one kind of file that may be moved out of the app: a received file,
  // "<id>.part" in the app's own uploads folder (phonehost/transfer.rs), with
  // links resolved first. Anything else in the app's folders (the device key
  // among them) or outside them is refused.
  private fun received(context: Context, path: String): File {
    val source = File(path).canonicalFile
    val home = File(context.applicationInfo.dataDir).canonicalPath
    val ok = source.path.startsWith(home + File.separator) &&
      source.parentFile?.name == "uploads" &&
      source.name.endsWith(".part") &&
      source.isFile
    if (!ok) throw SecurityException("not a file received by OwnDesk")
    return source
  }

  // Moves a received file (in the app's own folder) into Downloads, where the
  // Files app and other apps can see it.
  fun saveToDownloads(context: Context, path: String, name: String, id: String) {
    val reply = JSONObject().put("t", "saved").put("id", id)
    try {
      val source = received(context, path)
      val type = MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substringAfterLast('.', "").lowercase())
        ?: "application/octet-stream"
      val values = ContentValues().apply {
        put(MediaStore.Downloads.DISPLAY_NAME, name)
        put(MediaStore.Downloads.MIME_TYPE, type)
        put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
        put(MediaStore.Downloads.IS_PENDING, 1)
      }
      val resolver = context.contentResolver
      val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
        ?: throw IllegalStateException("Android wouldn't create the file in Downloads")
      resolver.openOutputStream(uri)!!.use { out -> source.inputStream().use { it.copyTo(out, 1 shl 16) } }
      values.clear()
      values.put(MediaStore.Downloads.IS_PENDING, 0)
      resolver.update(uri, values, null, null)
      // Android may have changed the name if one was taken.
      var saved = name
      resolver.query(uri, arrayOf(MediaStore.Downloads.DISPLAY_NAME), null, null, null)?.use { c ->
        if (c.moveToFirst()) saved = c.getString(0) ?: name
      }
      source.delete()
      reply.put("ok", true).put("name", saved)
    } catch (e: Exception) {
      reply.put("ok", false).put("why", e.message ?: "could not save the file")
    }
    Bridge.sendJson(reply)
  }
}
