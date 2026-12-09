package io.github.benmprojects.owndesk

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.Handler
import android.os.Looper

// Asks the person holding the phone whether a paired device (one without
// unattended access) may connect: a heads-up notification with Allow and
// Deny. No answer within the timeout counts as no.
object ConsentPrompt {
  private const val CHANNEL = "owndesk-consent"
  private const val NOTIFICATION = 4711
  private const val ANSWER = "io.github.benmprojects.owndesk.CONSENT"

  private val waiting = HashMap<Int, (String) -> Unit>()
  private var nextId = 1
  private var listening = false
  private val main = Handler(Looper.getMainLooper())

  private fun listen(context: Context) {
    if (listening) return
    listening = true
    val receiver = object : BroadcastReceiver() {
      override fun onReceive(c: Context, intent: Intent) {
        finish(c, intent.getIntExtra("id", 0), intent.getStringExtra("answer") ?: "deny")
      }
    }
    context.applicationContext.registerReceiver(receiver, IntentFilter(ANSWER), Context.RECEIVER_NOT_EXPORTED)
  }

  private fun finish(context: Context, id: Int, answer: String) {
    val done = synchronized(waiting) { waiting.remove(id) } ?: return
    context.getSystemService(NotificationManager::class.java).cancel(NOTIFICATION + id)
    done(answer)
  }

  fun ask(context: Context, device: String, control: Boolean, timeoutSecs: Int, done: (String) -> Unit) {
    listen(context)
    val manager = context.getSystemService(NotificationManager::class.java)
    if (manager.getNotificationChannel(CHANNEL) == null) {
      val channel = NotificationChannel(CHANNEL, "Requests to connect", NotificationManager.IMPORTANCE_HIGH)
      channel.description = "A paired device asks to see or control this phone."
      manager.createNotificationChannel(channel)
    }
    val id = synchronized(waiting) { nextId++.also { waiting[it] = done } }
    fun action(answer: String, request: Int) = PendingIntent.getBroadcast(
      context, request,
      Intent(ANSWER).setPackage(context.packageName).putExtra("id", id).putExtra("answer", answer),
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
    val what = if (control) "see and control this phone" else "see this phone's screen"
    val notification = Notification.Builder(context, CHANNEL)
      .setSmallIcon(R.drawable.ic_stat_owndesk)
      .setContentTitle("$device wants to connect")
      .setContentText("It wants to $what. Allow it?")
      .setCategory(Notification.CATEGORY_CALL)
      .setTimeoutAfter(timeoutSecs * 1000L)
      .setAutoCancel(true)
      .addAction(Notification.Action.Builder(null, "Deny", action("deny", id * 2)).build())
      .addAction(Notification.Action.Builder(null, "Allow", action("allow", id * 2 + 1)).build())
      .build()
    manager.notify(NOTIFICATION + id, notification)
    main.postDelayed({ finish(context, id, "timeout") }, timeoutSecs * 1000L)
  }
}
