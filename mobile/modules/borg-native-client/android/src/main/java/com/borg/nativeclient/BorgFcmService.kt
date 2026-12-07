package com.borg.nativeclient

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.net.Uri
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage

/**
 * FCM receiver for Borg push wakes. The relay sends a data-only, high-priority message whose
 * "w" field is the 118-char base64url borg_push envelope; FCM and the relay never see what
 * happened. The envelope is opened here through JNI (borg_push_open_wake) with the pairing PSK and
 * device id from BorgPushKeys, even when no React Native runtime is alive, and turned into a
 * high-priority notification for approval_needed / turn_done / agent_blocked.
 */
class BorgFcmService : FirebaseMessagingService() {

  override fun onMessageReceived(message: RemoteMessage) {
    val blob = message.data["w"] ?: return
    val keys = BorgPushKeys.load(this)
    val wake = keys?.let { (psk, device) ->
      try {
        BorgNative.nativeOpenPushWake(psk, device, blob)
      } finally {
        psk.fill(0)
      }
    }
    if (wake == null) {
      // Unauthenticated or undecryptable: never trust it, show nothing specific.
      notify(GENERIC_ID, "Borg", "New activity on your agent host", "", CHANNEL_UPDATES, false)
      return
    }
    when (wake.kind) {
      BorgWakePayload.APPROVAL_NEEDED -> {
        BorgStatusWidget.noteApprovalWake(this)
        notify(idFor(wake), "Approval needed", "An agent is waiting for your approval", wake.sessionIdHex,
          CHANNEL_URGENT, true)
      }
      BorgWakePayload.AGENT_BLOCKED ->
        notify(idFor(wake), "Agent blocked", "Your agent needs input to continue", wake.sessionIdHex,
          CHANNEL_URGENT, true)
      BorgWakePayload.TURN_DONE ->
        notify(idFor(wake), "Turn finished", "Your agent finished its turn", wake.sessionIdHex,
          CHANNEL_UPDATES, wake.priority == BorgWakePayload.PRIORITY_HIGH)
      else -> Unit // PING: wake only; the app syncs when opened.
    }
  }

  override fun onNewToken(token: String) {
    // Registered with borgd by the JS client (RegisterPushToken) on its next start.
    getSharedPreferences(TOKEN_PREFS, MODE_PRIVATE).edit().putString("fcm_token", token).apply()
  }

  private fun idFor(wake: BorgWakePayload) = (wake.sessionIdHex.hashCode() * 31) + wake.kind

  private fun notify(id: Int, title: String, body: String, sessionIdHex: String, channel: String, urgent: Boolean) {
    val nm = NotificationManagerCompat.from(this)
    if (!nm.areNotificationsEnabled()) return
    ensureChannels()
    val uri = if (sessionIdHex.isEmpty()) Uri.parse("borg://home") else Uri.parse("borg://session/$sessionIdHex")
    val intent = Intent(Intent.ACTION_VIEW, uri).setPackage(packageName)
      .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
    val pending = PendingIntent.getActivity(this, id, intent,
      PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
    val n = NotificationCompat.Builder(this, channel)
      .setSmallIcon(applicationInfo.icon)
      .setContentTitle(title)
      .setContentText(body)
      .setAutoCancel(true)
      .setContentIntent(pending)
      .setCategory(if (urgent) NotificationCompat.CATEGORY_REMINDER else NotificationCompat.CATEGORY_STATUS)
      .setPriority(if (urgent) NotificationCompat.PRIORITY_HIGH else NotificationCompat.PRIORITY_DEFAULT)
      .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
      .apply { if (sessionIdHex.isNotEmpty()) setGroup(sessionIdHex) }
      .build()
    try {
      nm.notify(id, n)
    } catch (_: SecurityException) {
      // POST_NOTIFICATIONS revoked between the check and the post.
    }
  }

  private fun ensureChannels() {
    val nm = getSystemService(NotificationManager::class.java) ?: return
    nm.createNotificationChannel(
      NotificationChannel(CHANNEL_URGENT, "Approvals and blocked agents", NotificationManager.IMPORTANCE_HIGH),
    )
    nm.createNotificationChannel(
      NotificationChannel(CHANNEL_UPDATES, "Agent updates", NotificationManager.IMPORTANCE_DEFAULT),
    )
  }

  companion object {
    const val CHANNEL_URGENT = "borg_urgent"
    const val CHANNEL_UPDATES = "borg_updates"
    const val TOKEN_PREFS = "borg_push"
    private const val GENERIC_ID = 0x0b026
  }
}
