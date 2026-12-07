package com.borg.nativeclient

import android.app.PendingIntent
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProvider
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.widget.RemoteViews

/**
 * Home-screen widget with the live session and the pending approval count. The JS client pushes
 * its store state through BorgNativeClientModule.updateStatusWidget; push wakes bump the approval
 * badge while the app is not running.
 */
class BorgStatusWidget : AppWidgetProvider() {

  data class Status(val sessionTitle: String, val turnState: Int, val activeSessions: Int, val pendingApprovals: Int)

  override fun onUpdate(context: Context, manager: AppWidgetManager, ids: IntArray) {
    render(context, manager, ids, load(context))
  }

  companion object {
    private const val PREFS = "borg_status_widget"

    fun update(context: Context, status: Status) {
      context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit()
        .putString("title", status.sessionTitle)
        .putInt("turn", status.turnState)
        .putInt("sessions", status.activeSessions)
        .putInt("approvals", status.pendingApprovals)
        .apply()
      refresh(context, status)
    }

    fun noteApprovalWake(context: Context) {
      val s = load(context)
      update(context, s.copy(pendingApprovals = s.pendingApprovals + 1, turnState = 3))
    }

    private fun load(context: Context): Status {
      val p = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
      return Status(p.getString("title", "") ?: "", p.getInt("turn", 0), p.getInt("sessions", 0), p.getInt("approvals", 0))
    }

    private fun refresh(context: Context, status: Status) {
      val manager = AppWidgetManager.getInstance(context)
      val ids = manager.getAppWidgetIds(ComponentName(context, BorgStatusWidget::class.java))
      if (ids.isNotEmpty()) render(context, manager, ids, status)
    }

    private fun turnLabel(state: Int) = when (state) {
      1 -> "Queued"
      2 -> "Running"
      3 -> "Needs approval"
      4 -> "Needs input"
      5 -> "Cancelling"
      6 -> "Done"
      7 -> "Failed"
      8 -> "Cancelled"
      else -> "Idle"
    }

    private fun render(context: Context, manager: AppWidgetManager, ids: IntArray, status: Status) {
      val intent = Intent(Intent.ACTION_VIEW, Uri.parse("borg://home")).setPackage(context.packageName)
      val pending = PendingIntent.getActivity(context, 0, intent,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
      for (id in ids) {
        val views = RemoteViews(context.packageName, R.layout.borg_status_widget)
        views.setTextViewText(R.id.borg_widget_title, status.sessionTitle.ifEmpty { "Borg" })
        views.setTextViewText(R.id.borg_widget_state,
          "${turnLabel(status.turnState)} · ${status.activeSessions} active")
        views.setTextViewText(R.id.borg_widget_approvals, status.pendingApprovals.toString())
        views.setViewVisibility(R.id.borg_widget_approvals,
          if (status.pendingApprovals > 0) android.view.View.VISIBLE else android.view.View.GONE)
        views.setOnClickPendingIntent(R.id.borg_widget_root, pending)
        manager.updateAppWidget(id, views)
      }
    }
  }
}
