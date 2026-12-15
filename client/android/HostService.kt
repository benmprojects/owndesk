package io.github.benmprojects.owndesk

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder

// Keeps the app running while this phone's host is on, and says so: Android
// shows the notification for as long as the service runs, with a Stop button.
// The host itself (the HTTPS server, pairing and sign-in) is the app's Rust
// code (phonehost/); this service only keeps its process alive.
class HostService : Service() {
  companion object {
    private const val CHANNEL = "owndesk-host"
    private const val NOTIFICATION = 4710
    private const val STOP = "io.github.benmprojects.owndesk.STOP_HOST"
    private const val PROJECTION = "io.github.benmprojects.owndesk.PROJECTION"

    @Volatile var text = ""
    @Volatile var running = false
    // True once the service runs as a screen-sharing service too.
    @Volatile var projectionReady = false

    // Rust (phonehost/server.rs): turns the host off when Stop is tapped.
    @JvmStatic external fun nativeStop()

    fun start(context: Context, text: String) {
      this.text = text
      if (running) {
        // Already in the foreground: just update the text.
        val manager = context.getSystemService(NotificationManager::class.java)
        manager.notify(NOTIFICATION, build(context))
        return
      }
      context.startForegroundService(Intent(context, HostService::class.java))
    }

    // Screen sharing was allowed: Android needs the service to declare it
    // before handing over the permission.
    fun forProjection(context: Context, on: Boolean) {
      projectionReady = false
      context.startForegroundService(Intent(context, HostService::class.java).setAction(PROJECTION).putExtra("on", on))
    }

    fun stop(context: Context) {
      context.stopService(Intent(context, HostService::class.java))
    }

    private fun channel(context: Context) {
      val manager = context.getSystemService(NotificationManager::class.java)
      if (manager.getNotificationChannel(CHANNEL) != null) return
      // As quiet as Android allows for a foreground service: no status-bar
      // icon, no sound or peek, and it sits collapsed at the bottom of the
      // shade. Android will not let the host run without some notification.
      val channel = NotificationChannel(CHANNEL, "This phone can be controlled", NotificationManager.IMPORTANCE_MIN)
      channel.description = "Shown while other paired devices can connect to this phone. Android requires it; turn it down further here."
      channel.setShowBadge(false)
      channel.enableLights(false)
      channel.enableVibration(false)
      manager.createNotificationChannel(channel)
    }

    private fun build(context: Context): Notification {
      channel(context)
      val open = PendingIntent.getActivity(
        context, 0,
        Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP).putExtra("page", "phone"),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
      )
      val stop = PendingIntent.getService(
        context, 1,
        Intent(context, HostService::class.java).setAction(STOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
      )
      val builder = Notification.Builder(context, CHANNEL)
      if (Build.VERSION.SDK_INT >= 31) builder.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_DEFERRED)
      val locked = OwnDeskAdmin.locked(context)
      // Locked by IT (the company lock): the host stays on, so no Stop button,
      // and the notification is pared back to one short line with no detail.
      // Unlocked: a Stop button and the paired-device count. Either way it is
      // a single collapsed line (no BigTextStyle), so it stays small; Android
      // still won't let the host run with no notification at all.
      if (locked) {
        builder.setContentTitle("OwnDesk")
      } else {
        builder.setContentTitle("OwnDesk").setContentText(text)
        builder.addAction(Notification.Action.Builder(null, "Stop", stop).build())
      }
      return builder
        .setSmallIcon(R.drawable.ic_stat_owndesk)
        .setContentIntent(open)
        .setOngoing(true)
        .setShowWhen(false)
        .setCategory(Notification.CATEGORY_SERVICE)
        .setVisibility(Notification.VISIBILITY_SECRET) // not on the lock screen
        .build()
    }
  }

  override fun onBind(intent: Intent?): IBinder? = null

  // Devices searching the Wi-Fi for hosts ask with a broadcast, which Android
  // drops to save power unless an app holds this lock. Held only while the
  // phone can be controlled.
  private var searchLock: WifiManager.MulticastLock? = null

  private fun hearSearches(on: Boolean) {
    try {
      if (on && searchLock == null) {
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        searchLock = wifi.createMulticastLock("owndesk-search").apply {
          setReferenceCounted(false)
          acquire()
        }
      } else if (!on) {
        searchLock?.let { if (it.isHeld) it.release() }
        searchLock = null
      }
    } catch (_: Throwable) {}
  }

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    if (intent?.action == STOP && OwnDeskAdmin.locked(this)) return START_NOT_STICKY
    if (intent?.action == STOP) {
      try { nativeStop() } catch (_: Throwable) {}
      running = false
      hearSearches(false)
      stopForeground(STOP_FOREGROUND_REMOVE)
      stopSelf()
      return START_NOT_STICKY
    }
    val notification = build(this)
    val sharing = intent?.action == PROJECTION && intent.getBooleanExtra("on", false)
    if (Build.VERSION.SDK_INT >= 34) {
      var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
      if (sharing) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
      // Sound from the phone is recorded through the screen sharing.
      if (sharing && AudioCapture.allowed(this)) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
      startForeground(NOTIFICATION, notification, types)
    } else {
      startForeground(NOTIFICATION, notification)
    }
    running = true
    hearSearches(true)
    if (intent?.action == PROJECTION) projectionReady = true
    // If Android ends the app, the host ends with it: don't restart the
    // service alone (it would claim the phone can be controlled when it can't).
    return START_NOT_STICKY
  }

  override fun onDestroy() {
    running = false
    hearSearches(false)
    super.onDestroy()
  }
}
